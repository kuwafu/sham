use crate::callbacks::{
    cb_cancel_fetch_data, cb_close_completion, cb_fetch_data, cb_notify_delete, cb_notify_rename,
    CallbackContext,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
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
    CfConnectSyncRoot, CfCreatePlaceholders, CfDehydratePlaceholder, CfDisconnectSyncRoot,
    CfRegisterSyncRoot, CfSetInSyncState, CfSetPinState, CF_CALLBACK_REGISTRATION,
    CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA, CF_CALLBACK_TYPE_NONE,
    CF_CALLBACK_TYPE_NOTIFY_DELETE, CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION,
    CF_CALLBACK_TYPE_NOTIFY_RENAME, CF_CONNECTION_KEY,
    CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION, CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH,
    CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO, CF_CREATE_FLAG_NONE, CF_DEHYDRATE_FLAG_NONE,
    CF_FS_METADATA, CF_HARDLINK_POLICY_NONE, CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_FULL,
    CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED,
    CF_HYDRATION_POLICY_MODIFIER_STREAMING_ALLOWED, CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
    CF_IN_SYNC_STATE_IN_SYNC, CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_PIN_STATE_PINNED,
    CF_PIN_STATE_UNPINNED, CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
    CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_FLAG_SUPERSEDE,
    CF_PLACEHOLDER_CREATE_INFO, CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT, CF_POPULATION_POLICY,
    CF_POPULATION_POLICY_FULL, CF_POPULATION_POLICY_MODIFIER_NONE, CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT, CF_REGISTER_FLAG_UPDATE,
    CF_SET_IN_SYNC_FLAG_NONE, CF_SET_PIN_FLAG_NONE, CF_SYNC_POLICIES, CF_SYNC_REGISTRATION,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
};

/// SHAM 固定 Provider GUID
const SHAM_PROVIDER_GUID: GUID = GUID::from_u128(0x5348_414D_5359_4E43_524F_4F54_0000_0001);
/// Windows FILETIME (1601-01-01) と Unix Epoch (1970-01-01) の秒差
const WINDOWS_EPOCH_DIFF_SEC: i64 = 11_644_473_600;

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
}

unsafe impl Send for CfapiSession {}
unsafe impl Sync for CfapiSession {}

impl Drop for CfapiSession {
    fn drop(&mut self) {
        self.stop_watcher.store(true, Ordering::Relaxed);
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

/// Hydration Storm 防御①: SyncRoot へ FILE_ATTRIBUTE_NOT_CONTENT_INDEXED を付与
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

/// Windows Cloud Filter API SyncRoot 登録・接続・プレースホルダー同期・変更監視を一括起動
#[allow(clippy::too_many_arguments)]
pub fn mount_cfapi<R: RemoteStorage + 'static>(
    sync_root: &Path,
    remote: Arc<R>,
    db: Arc<StateDb>,
    locks: Arc<PathLockManager>,
    cache_dir: PathBuf,
    min_free_bytes: u64,
    writeback_tx: UnboundedSender<String>,
    hydrated_tx: UnboundedSender<String>,
) -> Result<CfapiSession> {
    fs::create_dir_all(sync_root)?;
    fs::create_dir_all(&cache_dir)?;

    mark_not_content_indexed(sync_root);

    let root_wide = path_to_wide_null(sync_root);
    let provider_name = to_wide_null("SHAM");
    let provider_ver = to_wide_null("0.1.0");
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
            Primary: CF_POPULATION_POLICY_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
        HardLink: CF_HARDLINK_POLICY_NONE,
        PlaceholderManagement: CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT,
    };

    unsafe {
        CfRegisterSyncRoot(
            PCWSTR(root_wide.as_ptr()),
            &sync_reg as *const CF_SYNC_REGISTRATION,
            &policies as *const CF_SYNC_POLICIES,
            CF_REGISTER_FLAG_UPDATE | CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT,
        )
        .map_err(|e| SyncError::Io(std::io::Error::other(format!("CfRegisterSyncRoot: {e}"))))?;
    }

    let ctx = Box::new(CallbackContext {
        sync_root: sync_root.to_path_buf(),
        remote,
        db: Arc::clone(&db),
        locks: Arc::clone(&locks),
        cache_dir: cache_dir.clone(),
        min_free_bytes,
        writeback_tx: writeback_tx.clone(),
        hydrated_tx,
    });
    let ctx_raw = Box::into_raw(ctx) as *mut c_void;

    let cb_table = [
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
    spawn_local_change_watcher(
        sync_root.to_path_buf(),
        cache_dir,
        db,
        locks,
        writeback_tx,
        Arc::clone(&stop_watcher),
    );

    Ok(CfapiSession {
        conn_key,
        ctx_raw,
        drop_ctx: drop_typed_ctx::<R>,
        stop_watcher,
    })
}

/// StateDb の一覧を SyncRoot 配下の 0バイト cfapi プレースホルダーへ反映する
pub fn sync_placeholders_from_db(sync_root: &Path, db: &StateDb) -> Result<usize> {
    let entries = db.list_all()?;
    let mut created = 0usize;

    // 1. 先にディレクトリ階層をルート側から順にプレースホルダーとして作成
    let mut dirs: Vec<_> = entries.iter().filter(|e| e.is_dir).collect();
    dirs.sort_by_key(|e| e.norm_path.len());
    for d in dirs {
        if ensure_placeholder_dirs(sync_root, &d.norm_path, d.remote_mtime)? {
            created += 1;
        }
    }

    // 2. ファイルのプレースホルダー作成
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

/// ルートから指定の相対ディレクトリまでの全階層を cfapi プレースホルダーディレクトリとして保証する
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

/// Explorer の緑チェック (Pinned) / 通常 (Unpinned) 状態を反映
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

/// プレースホルダーを雲マーク (0バイト) へ Dehydrate する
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

/// 書戻し完了後などに InSync 状態を更新する
pub fn mark_in_sync(sync_root: &Path, norm_path: &str, in_sync: bool) -> Result<()> {
    let full = sync_root.join(norm_path.replace('/', "\\"));
    if !full.exists() {
        return Ok(());
    }
    let handle = open_cf_handle(&full)?;
    let state = if in_sync {
        CF_IN_SYNC_STATE_IN_SYNC
    } else {
        CF_IN_SYNC_STATE_NOT_IN_SYNC
    };
    let res = unsafe { CfSetInSyncState(handle, state, CF_SET_IN_SYNC_FLAG_NONE, None) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| SyncError::Io(std::io::Error::other(format!("CfSetInSyncState: {e}"))))
}

/// ローカル新規作成や Office 7段階変態保存 (一時ファイル→リネーム置換) を検知して
/// キャッシュ退避 + Dirty 登録 + writeback_tx 投入を行うバックグラウンドウォッチャー
fn spawn_local_change_watcher(
    sync_root: PathBuf,
    cache_dir: PathBuf,
    db: Arc<StateDb>,
    locks: Arc<PathLockManager>,
    writeback_tx: UnboundedSender<String>,
    stop: Arc<AtomicBool>,
) {
    let _ = thread::Builder::new()
        .name("sham-win-watcher".into())
        .spawn(move || {
            let ignore = IgnoreMatcher::default();
            let mut seen: HashMap<String, (u64, i64)> = HashMap::new();

            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(800));
                scan_dir_for_edits(
                    &sync_root,
                    &sync_root,
                    &cache_dir,
                    &db,
                    &locks,
                    &ignore,
                    &writeback_tx,
                    &mut seen,
                );
            }
        });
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
    seen: &mut HashMap<String, (u64, i64)>,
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
        if meta.is_dir() {
            scan_dir_for_edits(root, &path, cache_dir, db, locks, ignore, writeback_tx, seen);
            continue;
        }
        // オフラインプレースホルダーは読まずにスキップし、Hydration Storm を誘発させない
        use std::os::windows::fs::MetadataExt;
        let attrs = meta.file_attributes();
        const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        if (attrs & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)) != 0 {
            continue;
        }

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

        let size = meta.len();
        let mtime_sec = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if seen.get(&norm) == Some(&(size, mtime_sec)) {
            continue;
        }

        let needs_upload = match db.get(&norm) {
            Ok(Some(rec)) => {
                rec.state != FileState::Syncing
                    && (rec.remote_size != size || rec.remote_mtime != mtime_sec)
            }
            Ok(None) => true,
            Err(_) => false,
        };

        if needs_upload {
            if let Err(e) = stage_local_file_dirty(
                &path,
                &norm,
                size,
                mtime_sec,
                cache_dir,
                db,
                locks,
                writeback_tx,
            ) {
                debug!(path = %norm, error = %e, "deferred staging local edit (file may still be open)");
                continue;
            }
        }
        seen.insert(norm, (size, mtime_sec));
    }
}

/// SyncRoot 上の編集済み実体を cache_dir/<uuid> へ退避し Dirty 登録 → 書戻しキューへ投入
#[allow(clippy::too_many_arguments)]
pub fn stage_local_file_dirty(
    full_path: &Path,
    norm_path: &str,
    size: u64,
    mtime_sec: i64,
    cache_dir: &Path,
    db: &StateDb,
    locks: &PathLockManager,
    writeback_tx: &UnboundedSender<String>,
) -> Result<()> {
    let existing = db.get(norm_path)?;
    let cache_uuid = existing
        .as_ref()
        .and_then(|r| r.cache_uuid.clone())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let cache_path = cache_dir.join(&cache_uuid);
    fs::copy(full_path, &cache_path)?;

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
        remote_size: size,
        remote_mtime: mtime_sec,
        last_accessed_at: now,
    });
    rec.cache_uuid = Some(cache_uuid);
    rec.state = FileState::Dirty;
    rec.remote_size = size;
    rec.remote_mtime = mtime_sec;
    rec.last_accessed_at = now;
    db.upsert(&rec)?;

    let mut rt = locks.get(norm_path).unwrap_or_default();
    rt.state = FileState::Dirty;
    locks.upsert(norm_path.to_string(), rt);

    let _ = writeback_tx.send(norm_path.to_string());
    Ok(())
}
