use crate::callbacks::{
    cb_cancel_fetch_data, cb_close_completion, cb_fetch_data, cb_fetch_placeholders,
    cb_notify_delete, cb_notify_rename, CallbackContext, CandidateEdit,
};
use dashmap::DashMap;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sync_core::db::repo::{FileRecord, StateDb};
use sync_core::error::{Result, SyncError};
use sync_core::guard::filename::sanitize_and_validate;
use sync_core::guard::ignore::IgnoreMatcher;
use sync_core::state::lock::PathLockManager;
use sync_core::state::machine::FileState;
use sync_core::RemoteStorage;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};
use uuid::Uuid;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::CloudFilters::{
    CfConnectSyncRoot, CfConvertToPlaceholder, CfCreatePlaceholders, CfDehydratePlaceholder,
    CfDisconnectSyncRoot, CfGetSyncRootInfoByPath, CfRegisterSyncRoot, CfSetInSyncState,
    CfSetPinState, CfUnregisterSyncRoot, CfUpdatePlaceholder, CF_CALLBACK_REGISTRATION,
    CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA,
    CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS, CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_DELETE,
    CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION, CF_CALLBACK_TYPE_NOTIFY_RENAME,
    CF_CONNECTION_KEY, CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION,
    CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH, CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO,
    CF_CONVERT_FLAG_MARK_IN_SYNC, CF_CREATE_FLAG_NONE, CF_DEHYDRATE_FLAG_NONE, CF_FS_METADATA,
    CF_HARDLINK_POLICY_NONE, CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_FULL,
    CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED,
    CF_HYDRATION_POLICY_MODIFIER_STREAMING_ALLOWED, CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
    CF_IN_SYNC_STATE_IN_SYNC, CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_PIN_STATE_PINNED,
    CF_PIN_STATE_UNPINNED, CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
    CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO,
    CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT, CF_POPULATION_POLICY,
    CF_POPULATION_POLICY_ALWAYS_FULL, CF_POPULATION_POLICY_MODIFIER_NONE,
    CF_POPULATION_POLICY_PRIMARY, CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT,
    CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT, CF_REGISTER_FLAG_UPDATE, CF_SET_IN_SYNC_FLAG_NONE,
    CF_SET_PIN_FLAG_NONE, CF_SYNC_POLICIES, CF_SYNC_REGISTRATION, CF_SYNC_ROOT_INFO_STANDARD,
    CF_SYNC_ROOT_STANDARD_INFO, CF_UPDATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
};

const SHAM_PROVIDER_GUID: GUID = GUID::from_u128(0x5348_414D_5359_4E43_524F_4F54_0000_0001);
const WINDOWS_EPOCH_DIFF_SEC: i64 = 11_644_473_600;
const MTIME_TOLERANCE_SEC: i64 = 2;

static INTERNAL_DELETES: OnceLock<DashMap<String, Instant>> = OnceLock::new();

fn internal_deletes() -> &'static DashMap<String, Instant> {
    INTERNAL_DELETES.get_or_init(DashMap::new)
}

pub fn mark_internal_delete(norm_path: &str) {
    let map = internal_deletes();
    map.retain(|_, ts| ts.elapsed() < Duration::from_secs(30));
    map.insert(norm_path.to_string(), Instant::now());
}

pub fn take_internal_delete(norm_path: &str) -> bool {
    let map = internal_deletes();
    if let Some((_, ts)) = map.remove(norm_path) {
        if ts.elapsed() < Duration::from_secs(10) {
            return true;
        }
    }
    // 親ディレクトリの remove_dir_all による子エントリ削除も内部削除として識別する
    let mut cur = norm_path;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if let Some(ts) = map.get(parent) {
            if ts.elapsed() < Duration::from_secs(10) {
                return true;
            }
        }
        cur = parent;
    }
    false
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn path_to_wide_null(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn unix_sec_to_filetime(sec: i64) -> i64 {
    sec.saturating_add(WINDOWS_EPOCH_DIFF_SEC)
        .saturating_mul(10_000_000)
}

/// Drop 時に自動で CfDisconnectSyncRoot ＋ コンテキスト解放 ＋ 変更監視停止を行うガード
pub struct CfapiSession {
    conn_key: CF_CONNECTION_KEY,
    ctx_raw: *mut c_void,
    drop_ctx: fn(*mut c_void),
    stop_watcher: Arc<AtomicBool>,
    watcher_handle: Option<JoinHandle<()>>,
}

unsafe impl Send for CfapiSession {}
unsafe impl Sync for CfapiSession {}

impl Drop for CfapiSession {
    fn drop(&mut self) {
        self.stop_watcher.store(true, Ordering::Relaxed);
        if let Some(handle) = self.watcher_handle.take() {
            let _ = handle.join();
        }
        unsafe {
            if let Err(e) = CfDisconnectSyncRoot(self.conn_key) {
                warn!(error = %e, "CfDisconnectSyncRoot failed");
            }
            (self.drop_ctx)(self.ctx_raw);
        }
        info!("disconnected Windows cfapi SyncRoot");
    }
}

fn drop_typed_ctx<R: RemoteStorage + 'static>(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe {
            let _ = Box::from_raw(ptr as *mut CallbackContext<R>);
        }
    }
}

fn mark_not_content_indexed(dir: &Path) {
    let wide = path_to_wide_null(dir);
    unsafe {
        let attrs = GetFileAttributesW(PCWSTR(wide.as_ptr()));
        if attrs != INVALID_FILE_ATTRIBUTES {
            let new_attrs = attrs | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0;
            if let Err(e) = SetFileAttributesW(
                PCWSTR(wide.as_ptr()),
                windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(new_attrs),
            ) {
                warn!(error = %e, "failed to set FILE_ATTRIBUTE_NOT_CONTENT_INDEXED on SyncRoot");
            }
        }
    }
}

fn existing_sync_root_population_policy(root_wide: &[u16]) -> Option<CF_POPULATION_POLICY_PRIMARY> {
    let buf_words = (std::mem::size_of::<CF_SYNC_ROOT_STANDARD_INFO>() + 1024).div_ceil(8);
    let mut buf = vec![0u64; buf_words];
    let mut returned: u32 = 0;
    let res = unsafe {
        CfGetSyncRootInfoByPath(
            PCWSTR(root_wide.as_ptr()),
            CF_SYNC_ROOT_INFO_STANDARD,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * std::mem::size_of::<u64>()) as u32,
            Some(&mut returned),
        )
    };
    if res.is_ok() && (returned as usize) >= std::mem::size_of::<CF_SYNC_ROOT_STANDARD_INFO>() {
        let info = unsafe { &*(buf.as_ptr() as *const CF_SYNC_ROOT_STANDARD_INFO) };
        Some(info.PopulationPolicy.Primary)
    } else {
        None
    }
}

fn disable_on_demand_population_on_dir(dir: &Path) {
    let Ok(handle) = open_cf_handle(dir) else {
        return;
    };
    let res = unsafe {
        CfUpdatePlaceholder(
            handle,
            None,
            None,
            0,
            None,
            CF_UPDATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
            None,
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if let Err(e) = res {
        debug!(
            path = %dir.display(),
            error = %e,
            "CfUpdatePlaceholder(DISABLE_ON_DEMAND_POPULATION) on SyncRoot skipped"
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn mount_cfapi<R: RemoteStorage + 'static>(
    sync_root: &Path,
    remote: Arc<R>,
    db: Arc<StateDb>,
    locks: Arc<PathLockManager>,
    cache_dir: PathBuf,
    trash_dir: PathBuf,
    min_free_bytes: u64,
    writeback_debounce_ms: u64,
    writeback_tx: UnboundedSender<String>,
    delete_tx: UnboundedSender<String>,
    hydrated_tx: UnboundedSender<String>,
) -> Result<CfapiSession> {
    fs::create_dir_all(sync_root)?;
    fs::create_dir_all(&cache_dir)?;
    fs::create_dir_all(&trash_dir)?;

    mark_not_content_indexed(sync_root);

    let root_wide = path_to_wide_null(sync_root);
    let provider_name = to_wide_null("SHAM");
    let provider_ver = to_wide_null("1.0.0");
    let root_id = b"SHAM_SYNC_ROOT_V1";

    let sync_reg = CF_SYNC_REGISTRATION {
        StructSize: std::mem::size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: PCWSTR(provider_name.as_ptr()),
        ProviderVersion: PCWSTR(provider_ver.as_ptr()),
        SyncRootIdentity: root_id.as_ptr() as *const c_void,
        SyncRootIdentityLength: root_id.len() as u32,
        FileIdentity: std::ptr::null(),
        FileIdentityLength: 0,
        ProviderId: SHAM_PROVIDER_GUID,
    };

    let policies = CF_SYNC_POLICIES {
        StructSize: std::mem::size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            Primary: CF_HYDRATION_POLICY_FULL,
            Modifier: CF_HYDRATION_POLICY_MODIFIER_STREAMING_ALLOWED
                | CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED,
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
        HardLink: CF_HARDLINK_POLICY_NONE,
        PlaceholderManagement: CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT,
    };

    // 既存 SyncRoot が旧ポリシー (CF_POPULATION_POLICY_FULL 等) で登録されている場合は
    // OnDemandPopulation 状態を含めてクリーンに再登録する
    if let Some(old_policy) = existing_sync_root_population_policy(&root_wide) {
        if old_policy != CF_POPULATION_POLICY_ALWAYS_FULL {
            info!(
                sync_root = %sync_root.display(),
                old_policy = ?old_policy,
                "existing SyncRoot uses legacy population policy; unregistering for clean re-registration"
            );
            unsafe {
                if let Err(e) = CfUnregisterSyncRoot(PCWSTR(root_wide.as_ptr())) {
                    warn!(error = %e, "CfUnregisterSyncRoot failed before policy upgrade");
                }
            }
        }
    }

    let register_flags = CF_REGISTER_FLAG_UPDATE
        | CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT
        | CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT;

    let reg_res = unsafe {
        CfRegisterSyncRoot(
            PCWSTR(root_wide.as_ptr()),
            &sync_reg as *const CF_SYNC_REGISTRATION,
            &policies as *const CF_SYNC_POLICIES,
            register_flags,
        )
    };
    if let Err(first_err) = reg_res {
        warn!(
            error = %first_err,
            "CfRegisterSyncRoot update failed; retrying after CfUnregisterSyncRoot"
        );
        unsafe {
            let _ = CfUnregisterSyncRoot(PCWSTR(root_wide.as_ptr()));
            CfRegisterSyncRoot(
                PCWSTR(root_wide.as_ptr()),
                &sync_reg as *const CF_SYNC_REGISTRATION,
                &policies as *const CF_SYNC_POLICIES,
                CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT
                    | CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT,
            )
            .map_err(|e| {
                SyncError::Io(std::io::Error::other(format!(
                    "CfRegisterSyncRoot: {e} (initial: {first_err})"
                )))
            })?;
        }
    }

    // ルート自身にも DISABLE_ON_DEMAND_POPULATION を明示適用して旧状態の残留を防ぐ
    disable_on_demand_population_on_dir(sync_root);

    let candidate_edits: Arc<DashMap<String, CandidateEdit>> = Arc::new(DashMap::new());
    let active_fetches: Arc<DashMap<i64, Arc<AtomicBool>>> = Arc::new(DashMap::new());

    let ctx = Box::new(CallbackContext {
        sync_root: sync_root.to_path_buf(),
        remote,
        db: Arc::clone(&db),
        locks: Arc::clone(&locks),
        cache_dir: cache_dir.clone(),
        trash_dir,
        min_free_bytes,
        writeback_tx: writeback_tx.clone(),
        delete_tx,
        hydrated_tx,
        active_fetches,
        candidate_edits: Arc::clone(&candidate_edits),
        ignore: IgnoreMatcher::default(),
    });
    let ctx_raw = Box::into_raw(ctx) as *mut c_void;

    let cb_table = [
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS,
            Callback: Some(cb_fetch_placeholders),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_FETCH_DATA,
            Callback: Some(cb_fetch_data::<R>),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
            Callback: Some(cb_cancel_fetch_data::<R>),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NOTIFY_DELETE,
            Callback: Some(cb_notify_delete::<R>),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NOTIFY_RENAME,
            Callback: Some(cb_notify_rename::<R>),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION,
            Callback: Some(cb_close_completion::<R>),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NONE,
            Callback: None,
        },
    ];

    let connect_flags = CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO
        | CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH
        | CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION;

    let conn_key = unsafe {
        match CfConnectSyncRoot(
            PCWSTR(root_wide.as_ptr()),
            cb_table.as_ptr(),
            Some(ctx_raw as *const c_void),
            connect_flags,
        ) {
            Ok(k) => k,
            Err(e) => {
                drop_typed_ctx::<R>(ctx_raw);
                return Err(SyncError::Io(std::io::Error::other(format!(
                    "CfConnectSyncRoot: {e}"
                ))));
            }
        }
    };

    info!(sync_root = %sync_root.display(), "connected Windows cfapi SyncRoot");

    if let Err(e) = sync_placeholders_from_db(sync_root, &db) {
        warn!(error = %e, "initial placeholder sync had errors");
    }

    let stop_watcher = Arc::new(AtomicBool::new(false));
    let watcher_handle = spawn_local_change_watcher(
        sync_root.to_path_buf(),
        cache_dir,
        db,
        locks,
        writeback_tx,
        candidate_edits,
        Duration::from_millis(writeback_debounce_ms.max(400)),
        Arc::clone(&stop_watcher),
    );

    Ok(CfapiSession {
        conn_key,
        ctx_raw,
        drop_ctx: drop_typed_ctx::<R>,
        stop_watcher,
        watcher_handle,
    })
}

/// リモート削除確定時にメイン SyncRoot 上のプレースホルダー / キャッシュ実体を削除する
pub fn remove_local_entry(sync_root: &Path, norm_path: &str) -> Result<()> {
    let full = sync_root.join(norm_path.replace('/', "\\"));
    if !full.exists() {
        return Ok(());
    }
    mark_internal_delete(norm_path);
    if let Ok(meta) = fs::symlink_metadata(&full) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(&full, perms);
        }
        if meta.is_dir() {
            let _ = fs::remove_dir_all(&full);
        } else {
            let _ = fs::remove_file(&full);
        }
    }
    Ok(())
}

/// StateDb の一覧を SyncRoot 配下の 0バイト cfapi プレースホルダーへ反映する
pub fn sync_placeholders_from_db(sync_root: &Path, db: &StateDb) -> Result<usize> {
    let entries = db.list_all()?;
    let mut created = 0usize;

    let mut dirs: Vec<_> = entries.iter().filter(|e| e.is_dir).collect();
    dirs.sort_by_key(|e| e.norm_path.len());
    for d in dirs {
        if ensure_placeholder_dirs(sync_root, &d.norm_path, d.remote_mtime)? {
            created += 1;
        }
    }

    for f in entries.iter().filter(|e| !e.is_dir) {
        if matches!(f.state, FileState::Dirty | FileState::Syncing) {
            continue;
        }
        let (parent_dir, file_name) = match f.norm_path.rsplit_once('/') {
            Some((parent_norm, name)) => {
                let _ = ensure_placeholder_dirs(sync_root, parent_norm, f.remote_mtime);
                (sync_root.join(parent_norm.replace('/', "\\")), name)
            }
            None => (sync_root.to_path_buf(), f.norm_path.as_str()),
        };
        let full = parent_dir.join(file_name);
        if !full.exists() {
            if let Err(e) = create_single_placeholder(
                &parent_dir,
                file_name,
                &f.norm_path,
                f.remote_size,
                f.remote_mtime,
                false,
            ) {
                warn!(path = %f.norm_path, error = %e, "CfCreatePlaceholders failed");
            } else {
                created += 1;
            }
        }
    }

    debug!(created, "synced placeholders from StateDb to SyncRoot");
    Ok(created)
}

fn ensure_placeholder_dirs(sync_root: &Path, dir_norm_path: &str, mtime_sec: i64) -> Result<bool> {
    let mut any_created = false;
    let mut cur_dir = sync_root.to_path_buf();
    let mut cur_norm = String::new();
    for seg in dir_norm_path.split('/').filter(|s| !s.is_empty()) {
        if !cur_norm.is_empty() {
            cur_norm.push('/');
        }
        cur_norm.push_str(seg);
        let next_dir = cur_dir.join(seg);
        if !next_dir.exists() {
            create_single_placeholder(&cur_dir, seg, &cur_norm, 0, mtime_sec, true)?;
            any_created = true;
        }
        cur_dir = next_dir;
    }
    Ok(any_created)
}

fn create_single_placeholder(
    base_dir: &Path,
    entry_name: &str,
    norm_path: &str,
    size: u64,
    mtime_sec: i64,
    is_dir: bool,
) -> Result<()> {
    let base_wide = path_to_wide_null(base_dir);
    let name_wide = to_wide_null(entry_name);
    let id_bytes = norm_path.as_bytes();
    let ft = unix_sec_to_filetime(mtime_sec);

    let attrs = if is_dir {
        FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0
    } else {
        FILE_ATTRIBUTE_NORMAL.0
    };

    let flags = if is_dir {
        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
            | CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION
    } else {
        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
    };

    let mut info = [CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: PCWSTR(name_wide.as_ptr()),
        FsMetadata: CF_FS_METADATA {
            BasicInfo: FILE_BASIC_INFO {
                CreationTime: ft,
                LastAccessTime: ft,
                LastWriteTime: ft,
                ChangeTime: ft,
                FileAttributes: attrs,
            },
            FileSize: if is_dir { 0 } else { size as i64 },
        },
        FileIdentity: id_bytes.as_ptr() as *const c_void,
        FileIdentityLength: id_bytes.len() as u32,
        Flags: flags,
        Result: windows::core::HRESULT(0),
        CreateUsn: 0,
    }];

    let mut processed: u32 = 0;
    unsafe {
        CfCreatePlaceholders(
            PCWSTR(base_wide.as_ptr()),
            &mut info,
            CF_CREATE_FLAG_NONE,
            Some(&mut processed),
        )
        .map_err(|e| {
            SyncError::Io(std::io::Error::other(format!(
                "CfCreatePlaceholders({norm_path}): {e} (entry_hr={:?})",
                info[0].Result
            )))
        })?;
    }
    Ok(())
}

fn convert_dir_to_placeholder(full_path: &Path, norm_path: &str) -> Result<()> {
    let handle = open_cf_handle(full_path)?;
    let id_bytes = norm_path.as_bytes();
    let res = unsafe {
        CfConvertToPlaceholder(
            handle,
            Some(id_bytes.as_ptr() as *const c_void),
            id_bytes.len() as u32,
            CF_CONVERT_FLAG_MARK_IN_SYNC,
            None,
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| {
        SyncError::Io(std::io::Error::other(format!(
            "CfConvertToPlaceholder({norm_path}): {e}"
        )))
    })
}

fn open_cf_handle(full_path: &Path) -> Result<HANDLE> {
    let wide = path_to_wide_null(full_path);
    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .map_err(|e| SyncError::Io(std::io::Error::other(format!("CreateFileW: {e}"))))
    }
}

pub fn set_pin_state(sync_root: &Path, norm_path: &str, pinned: bool) -> Result<()> {
    let full = sync_root.join(norm_path.replace('/', "\\"));
    if !full.exists() {
        return Ok(());
    }
    let handle = open_cf_handle(&full)?;
    let state = if pinned {
        CF_PIN_STATE_PINNED
    } else {
        CF_PIN_STATE_UNPINNED
    };
    let res = unsafe { CfSetPinState(handle, state, CF_SET_PIN_FLAG_NONE, None) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| SyncError::Io(std::io::Error::other(format!("CfSetPinState: {e}"))))
}

pub fn dehydrate_placeholder(sync_root: &Path, norm_path: &str) -> Result<()> {
    let full = sync_root.join(norm_path.replace('/', "\\"));
    if !full.exists() {
        return Ok(());
    }
    let handle = open_cf_handle(&full)?;
    let res = unsafe {
        let _ = CfSetInSyncState(
            handle,
            CF_IN_SYNC_STATE_IN_SYNC,
            CF_SET_IN_SYNC_FLAG_NONE,
            None,
        );
        CfDehydratePlaceholder(handle, 0, -1, CF_DEHYDRATE_FLAG_NONE, None)
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| SyncError::Io(std::io::Error::other(format!("CfDehydratePlaceholder: {e}"))))
}

pub fn mark_in_sync(sync_root: &Path, norm_path: &str, in_sync: bool) -> Result<()> {
    mark_in_sync_with_mtime(sync_root, norm_path, in_sync, None)
}

/// 書戻し完了後にローカル実体の mtime をサーバー確定値へ同期してから InSync 化する (無限ループ防止)
/// 新規作成ファイルでまだプレースホルダー化されていない場合は CfConvertToPlaceholder で変換する。
pub fn mark_in_sync_with_mtime(
    sync_root: &Path,
    norm_path: &str,
    in_sync: bool,
    confirmed_mtime_sec: Option<i64>,
) -> Result<()> {
    let full = sync_root.join(norm_path.replace('/', "\\"));
    if !full.exists() {
        return Ok(());
    }
    if let Some(sec) = confirmed_mtime_sec {
        if sec > 0 {
            if let Ok(f) = OpenOptions::new().write(true).open(&full) {
                let target_time = UNIX_EPOCH + Duration::from_secs(sec as u64);
                let _ = f.set_modified(target_time);
            }
        }
    }
    let wide = path_to_wide_null(&full);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    let is_placeholder =
        attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;

    let handle = open_cf_handle(&full)?;
    let res = if !is_placeholder && in_sync {
        let id_bytes = norm_path.as_bytes();
        unsafe {
            CfConvertToPlaceholder(
                handle,
                Some(id_bytes.as_ptr() as *const c_void),
                id_bytes.len() as u32,
                CF_CONVERT_FLAG_MARK_IN_SYNC,
                None,
                None,
            )
        }
    } else {
        let state = if in_sync {
            CF_IN_SYNC_STATE_IN_SYNC
        } else {
            CF_IN_SYNC_STATE_NOT_IN_SYNC
        };
        unsafe { CfSetInSyncState(handle, state, CF_SET_IN_SYNC_FLAG_NONE, None) }
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| SyncError::Io(std::io::Error::other(format!("CfSetInSyncState: {e}"))))
}

/// 800ms 周期スキャンと CLOSE_COMPLETION を一本化したローカル変更ウォッチャー。
/// - 共有ロックなし読み取りオープン (FILE_SHARE_READ のみ) 成功
/// - サイズ / mtime の安定化 (デバウンス経過)
/// を満たしたファイルのみ Dirty ステージングする。
#[allow(clippy::too_many_arguments)]
fn spawn_local_change_watcher(
    sync_root: PathBuf,
    cache_dir: PathBuf,
    db: Arc<StateDb>,
    locks: Arc<PathLockManager>,
    writeback_tx: UnboundedSender<String>,
    candidate_edits: Arc<DashMap<String, CandidateEdit>>,
    stabilize_dur: Duration,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("sham-win-watcher".into())
        .spawn(move || {
            let ignore = IgnoreMatcher::default();
            let mut staged_sig: HashMap<String, (u64, i64)> = HashMap::new();

            while !stop.load(Ordering::Relaxed) {
                // 停止応答性を高めるため 100ms 刻みで 800ms 待機
                for _ in 0..8 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                let mut seen = HashSet::new();
                scan_dir_for_edits(
                    &sync_root,
                    &sync_root,
                    &cache_dir,
                    &db,
                    &locks,
                    &ignore,
                    &writeback_tx,
                    &candidate_edits,
                    stabilize_dur,
                    &mut staged_sig,
                    &mut seen,
                );
                staged_sig.retain(|k, _| seen.contains(k));
            }
        })
        .ok()
}

#[allow(clippy::too_many_arguments)]
fn scan_dir_for_edits(
    root: &Path,
    dir: &Path,
    cache_dir: &Path,
    db: &StateDb,
    locks: &PathLockManager,
    ignore: &IgnoreMatcher,
    writeback_tx: &UnboundedSender<String>,
    candidate_edits: &DashMap<String, CandidateEdit>,
    stabilize_dur: Duration,
    staged_sig: &mut HashMap<String, (u64, i64)>,
    seen: &mut HashSet<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let attrs = meta.file_attributes();

        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let Ok(norm) = sanitize_and_validate(&rel_str) else {
            continue;
        };
        if ignore.is_ignored(&norm) {
            continue;
        }

        if meta.is_dir() {
            // ローカル作成フォルダを CfConvertToPlaceholder でプレースホルダーディレクトリ化
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                if let Err(e) = convert_dir_to_placeholder(&path, &norm) {
                    debug!(path = %norm, error = %e, "CfConvertToPlaceholder on local dir skipped");
                } else {
                    let mtime_sec = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let _ = db.upsert(&FileRecord {
                        norm_path: norm.clone(),
                        is_dir: true,
                        cache_uuid: None,
                        state: FileState::Placeholder,
                        is_pinned: false,
                        remote_size: 0,
                        remote_mtime: mtime_sec,
                        last_accessed_at: mtime_sec,
                    });
                    locks.set_state(&norm, FileState::Placeholder);
                }
            }
            scan_dir_for_edits(
                root,
                &path,
                cache_dir,
                db,
                locks,
                ignore,
                writeback_tx,
                candidate_edits,
                stabilize_dur,
                staged_sig,
                seen,
            );
            continue;
        }

        // オフラインプレースホルダーは読まずにスキップ (Hydration Storm 防止)
        const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        if (attrs & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)) != 0 {
            continue;
        }

        seen.insert(norm.clone());

        let size = meta.len();
        let mtime_sec = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let needs_upload = match db.get(&norm) {
            Ok(Some(rec)) => {
                if matches!(rec.state, FileState::Syncing | FileState::Dirty) {
                    false
                } else {
                    rec.remote_size != size
                        || (rec.remote_mtime - mtime_sec).abs() > MTIME_TOLERANCE_SEC
                }
            }
            Ok(None) => true,
            Err(_) => false,
        };

        if !needs_upload {
            candidate_edits.remove(&norm);
            staged_sig.insert(norm, (size, mtime_sec));
            continue;
        }

        if staged_sig.get(&norm) == Some(&(size, mtime_sec)) {
            continue;
        }

        // サイズ・mtime 安定化チェック (デバウンス経過確認)
        let now = Instant::now();
        let stable = match candidate_edits.get(&norm) {
            Some(c) if c.size == size && c.mtime_sec == mtime_sec => {
                now.duration_since(c.observed_at) >= stabilize_dur
            }
            _ => {
                candidate_edits.insert(
                    norm.clone(),
                    CandidateEdit {
                        size,
                        mtime_sec,
                        observed_at: now,
                    },
                );
                false
            }
        };
        if !stable {
            continue;
        }

        // 書き込み共有なしの読み取りオープン (FILE_SHARE_READ のみ) で他アプリの書込完了を確認
        let read_probe = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path);
        if read_probe.is_err() {
            debug!(path = %norm, "file still open for writing; deferring dirty staging");
            continue;
        }
        drop(read_probe);

        if let Err(e) = stage_local_file_dirty(
            &path,
            &norm,
            mtime_sec,
            cache_dir,
            db,
            locks,
            writeback_tx,
        ) {
            debug!(path = %norm, error = %e, "deferred staging local edit");
            continue;
        }
        candidate_edits.remove(&norm);
        staged_sig.insert(norm, (size, mtime_sec));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn stage_local_file_dirty(
    full_path: &Path,
    norm_path: &str,
    mtime_sec: i64,
    cache_dir: &Path,
    db: &StateDb,
    locks: &PathLockManager,
    writeback_tx: &UnboundedSender<String>,
) -> Result<()> {
    fs::create_dir_all(cache_dir)?;
    let existing = db.get(norm_path)?;
    let old_uuid = existing.as_ref().and_then(|r| r.cache_uuid.clone());
    let cache_uuid = Uuid::new_v4().to_string();
    let staging = cache_dir.join(format!(".st_{cache_uuid}"));
    let cache_path = cache_dir.join(&cache_uuid);

    if let Err(e) = fs::copy(full_path, &staging) {
        let _ = fs::remove_file(&staging);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&staging, &cache_path) {
        let _ = fs::remove_file(&staging);
        return Err(e.into());
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(mtime_sec);

    let mut rec = existing.unwrap_or(FileRecord {
        norm_path: norm_path.to_string(),
        is_dir: false,
        cache_uuid: None,
        state: FileState::Dirty,
        is_pinned: false,
        remote_size: 0,
        remote_mtime: 0,
        last_accessed_at: now,
    });
    rec.cache_uuid = Some(cache_uuid.clone());
    rec.state = FileState::Dirty;
    rec.last_accessed_at = now;
    if let Err(e) = db.upsert(&rec) {
        let _ = fs::remove_file(&cache_path);
        return Err(e);
    }

    locks.set_state(norm_path, FileState::Dirty);

    // 古いキャッシュ実体は DB 更新成功後に削除
    if let Some(old) = old_uuid.as_deref() {
        if old != cache_uuid {
            let _ = fs::remove_file(cache_dir.join(old));
        }
    }

    let _ = writeback_tx.send(norm_path.to_string());
    Ok(())
}
