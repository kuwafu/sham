use crate::db::repo::StateDb;
use crate::error::Result;
use crate::state::lock::PathLockManager;
use crate::state::machine::FileState;
use crate::RemoteStorage;
use std::path::Path;
use tracing::{info, warn};

#[derive(Debug, Default, Clone)]
pub struct PurgeReport {
    pub evicted_paths: Vec<String>,
    pub freed_bytes: u64,
}

/// v2.2 非Pin LRUパージ:
/// `target_free_bytes` 分を解放するまで Clean かつ 非Pin の実体を古い順に破棄する。
/// オープン中・Hold中・Pinned は絶対に破棄しない。
pub fn evict_lru_until(
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    target_free_bytes: u64,
) -> Result<PurgeReport> {
    let mut report = PurgeReport::default();
    if target_free_bytes == 0 {
        return Ok(report);
    }

    let candidates = db.list_lru_evictable()?;
    for rec in candidates {
        if report.freed_bytes >= target_free_bytes {
            break;
        }
        if rec.is_pinned {
            continue;
        }
        if let Some(rt) = locks.get(&rec.norm_path) {
            if rt.open_readers > 0 || rt.hold_count > 0 || rt.state != FileState::Clean {
                continue;
            }
        }
        if let Some(ref uuid) = rec.cache_uuid {
            let p = cache_dir.join(uuid);
            let actual_len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(rec.remote_size);
            if p.exists() {
                if let Err(e) = std::fs::remove_file(&p) {
                    warn!(path = %rec.norm_path, error = %e, "failed to remove cache file during LRU");
                    continue;
                }
            }
            db.clear_cache_to_placeholder(&rec.norm_path)?;
            if let Some(mut rt) = locks.get(&rec.norm_path) {
                rt.state = FileState::Placeholder;
                locks.upsert(rec.norm_path.clone(), rt);
            }
            report.freed_bytes = report.freed_bytes.saturating_add(actual_len);
            report.evicted_paths.push(rec.norm_path);
        }
    }

    if !report.evicted_paths.is_empty() {
        info!(
            count = report.evicted_paths.len(),
            freed_bytes = report.freed_bytes,
            "LRU purge completed"
        );
    }
    Ok(report)
}

/// サーバー側孤児 `.tmp_sync_*` GC:
/// `mtime` が `orphan_tmp_gc_sec` 以上経過した一時ファイルを自動削除する。
pub fn gc_orphan_remote_tmps<R: RemoteStorage>(
    remote: &R,
    now_sec: i64,
    orphan_tmp_gc_sec: u64,
) -> Result<Vec<String>> {
    let entries = remote.list_recursive()?;
    let mut deleted = Vec::new();
    let threshold = orphan_tmp_gc_sec as i64;

    for entry in entries {
        if entry.meta.is_dir {
            continue;
        }
        let Some(fname) = entry.rel_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with(".tmp_sync_") {
            continue;
        }
        if now_sec.saturating_sub(entry.meta.mtime_sec) >= threshold {
            remote.delete(&entry.rel_path)?;
            let disp = entry.rel_path.to_string_lossy().replace('\\', "/");
            info!(path = %disp, "GC removed orphan remote tmp file");
            deleted.push(disp);
        }
    }
    Ok(deleted)
}
