use crate::db::repo::StateDb;
use crate::error::{Result, SyncError};
use crate::pipeline::purge::evict_lru_until;
use crate::state::lock::{EntryRuntimeState, PathLockManager};
use crate::state::machine::FileState;
use crate::{FetchContext, RemoteStorage};
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use uuid::Uuid;

const MTIME_TOLERANCE_SEC: i64 = 2;

/// ローカルストレージの空き容量を取得（Unix実機用）
#[cfg(unix)]
pub fn available_disk_bytes(path: &Path) -> Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let target = if path.exists() {
        path
    } else {
        path.parent().unwrap_or_else(|| Path::new("/"))
    };
    let c_path = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| SyncError::Config("invalid path with NUL".into()))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(SyncError::Io(std::io::Error::last_os_error()));
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
pub fn available_disk_bytes(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut target = path.to_path_buf();
    while !target.exists() {
        if !target.pop() {
            break;
        }
    }
    let wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_avail), None, None)
            .map_err(|e| SyncError::Io(std::io::Error::other(format!("GetDiskFreeSpaceExW: {e}"))))?;
    }
    Ok(free_avail)
}

#[cfg(not(any(unix, windows)))]
pub fn available_disk_bytes(_path: &Path) -> Result<u64> {
    Ok(u64::MAX)
}


#[derive(Debug, Clone)]
pub struct HydrateResult {
    pub norm_path: String,
    pub cache_path: PathBuf,
    pub size: u64,
    pub already_hydrated: bool,
}

/// ファイルをリモートからローカルキャッシュへ実体化する。
/// - 背景先読み(BackgroundPrefetch)は Hydration Storm 防止のため拒否
/// - 空き容量が min_free_bytes 未満なら非Pin LRUパージを発動、それでも不足なら DiskFull
/// - 転送前後 stat 一致確認で書込途中掴みを遮断
pub fn hydrate_file<R, F>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    norm_path: &str,
    ctx: FetchContext,
    min_free_bytes: u64,
    now_sec: i64,
    mut get_free_bytes: F,
) -> Result<HydrateResult>
where
    R: RemoteStorage,
    F: FnMut(&Path) -> Result<u64>,
{
    if ctx == FetchContext::BackgroundPrefetch {
        return Err(SyncError::Busy(format!(
            "background prefetch hydration rejected for {norm_path}"
        )));
    }

    let mut rec = db
        .get(norm_path)?
        .ok_or_else(|| SyncError::Config(format!("unknown vfs entry: {norm_path}")))?;

    if rec.is_dir {
        return Err(SyncError::Config(format!("cannot hydrate directory: {norm_path}")));
    }

    // すでに実体があり Clean または Dirty ならそのまま返す
    if matches!(rec.state, FileState::Clean | FileState::Dirty) {
        if let Some(ref uuid) = rec.cache_uuid {
            let p = cache_dir.join(uuid);
            if p.is_file() {
                db.touch_access(norm_path, now_sec)?;
                return Ok(HydrateResult {
                    norm_path: norm_path.to_string(),
                    cache_path: p,
                    size: rec.remote_size,
                    already_hydrated: true,
                });
            }
        }
    }

    // 転送前 stat
    let before_meta = remote
        .stat(Path::new(norm_path))?
        .ok_or_else(|| SyncError::Offline(format!("remote file vanished: {norm_path}")))?;

    // ADD-05: 空き容量ガード + 不足時は非Pin LRUパージ強制発動
    std::fs::create_dir_all(cache_dir)?;
    let free_now = get_free_bytes(cache_dir)?;
    let required_free = min_free_bytes.saturating_add(before_meta.size);
    if free_now < required_free {
        let shortfall = required_free - free_now;
        warn!(
            path = %norm_path,
            free_now,
            required_free,
            shortfall,
            "low disk space before hydrate; triggering LRU purge"
        );
        let purge = evict_lru_until(db, locks, cache_dir, shortfall)?;
        let free_after = get_free_bytes(cache_dir)?.saturating_add(purge.freed_bytes);
        // 実機では get_free_bytes 自体が削除後を反映するため、再計測との最小値ではなく再計測を優先
        let effective_free = get_free_bytes(cache_dir)?.max(free_now.saturating_add(purge.freed_bytes));
        let _ = free_after;
        if effective_free < required_free {
            return Err(SyncError::DiskFull);
        }
    }

    let cache_uuid = Uuid::new_v4().to_string();
    let staging = cache_dir.join(format!(".dl_{cache_uuid}"));
    let final_path = cache_dir.join(&cache_uuid);

    let dl_result = remote.download_to(Path::new(norm_path), &staging);
    if let Err(e) = dl_result {
        let _ = std::fs::remove_file(&staging);
        return Err(e);
    }

    // 転送後 stat 一致検証（ダウンロード中にサーバー側が上書きされたケースを弾く）
    let after_meta = match remote.stat(Path::new(norm_path))? {
        Some(m) => m,
        None => {
            let _ = std::fs::remove_file(&staging);
            return Err(SyncError::Conflict(format!(
                "remote file disappeared mid-hydrate: {norm_path}"
            )));
        }
    };

    if !before_meta.matches_within(&after_meta, MTIME_TOLERANCE_SEC) {
        let _ = std::fs::remove_file(&staging);
        return Err(SyncError::Conflict(format!(
            "remote file mutated mid-hydrate: {norm_path}"
        )));
    }

    std::fs::rename(&staging, &final_path)?;

    // 古いキャッシュファイルが残っていれば掃除
    if let Some(old_uuid) = rec.cache_uuid.as_deref() {
        if old_uuid != cache_uuid {
            let _ = std::fs::remove_file(cache_dir.join(old_uuid));
        }
    }

    rec.cache_uuid = Some(cache_uuid);
    rec.state = FileState::Clean;
    rec.remote_size = after_meta.size;
    rec.remote_mtime = after_meta.mtime_sec;
    rec.last_accessed_at = now_sec;
    db.upsert(&rec)?;

    let mut rt = locks.get(norm_path).unwrap_or_default();
    rt.state = FileState::Clean;
    rt.is_pinned = rec.is_pinned;
    locks.upsert(norm_path.to_string(), rt);

    info!(path = %norm_path, size = after_meta.size, "hydrated file");
    Ok(HydrateResult {
        norm_path: norm_path.to_string(),
        cache_path: final_path,
        size: after_meta.size,
        already_hydrated: false,
    })
}

/// テストや外部起動用に EntryRuntimeState の初期化ヘルパーも公開
pub fn ensure_runtime_entry(locks: &PathLockManager, norm_path: &str, state: FileState, is_pinned: bool) {
    let mut rt = locks.get(norm_path).unwrap_or_else(EntryRuntimeState::default);
    rt.state = state;
    rt.is_pinned = is_pinned;
    locks.upsert(norm_path.to_string(), rt);
}
