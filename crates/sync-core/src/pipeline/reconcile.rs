use crate::db::repo::{FileRecord, StateDb};
use crate::error::{Result, SyncError};
use crate::guard::filename::{detect_case_collisions, sanitize_and_validate};
use crate::guard::ignore::IgnoreMatcher;
use crate::pipeline::trash::archive_to_trash;
use crate::state::lock::PathLockManager;
use crate::state::machine::FileState;
use crate::{FileMeta, RemoteStorage};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

const MTIME_TOLERANCE_SEC: i64 = 2;

#[derive(Debug, Clone)]
pub struct ReconcileOptions {
    pub sentinel_file: String,
    pub quiet_period_sec: u64,
    pub delete_breaker_min_count: usize,
    pub delete_breaker_ratio: f64,
    pub dry_run: bool,
    pub approve_delete: bool,
}

#[derive(Debug, Default, Clone)]
pub struct ReconcileReport {
    pub added: Vec<String>,
    pub updated_dehydrated: Vec<String>,
    pub updated_pending_dehydrate: Vec<String>,
    pub pinned_needs_rehydrate: Vec<String>,
    pub deleted: Vec<String>,
    pub skipped_quiet: Vec<String>,
    pub quarantined_invalid: Vec<String>,
    pub quarantined_case_collision: Vec<String>,
    pub preserved_dirty_zombies: Vec<String>,
}

/// 既存テスト互換エントリーポイント
pub fn reconcile<R: RemoteStorage>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    ignore: &IgnoreMatcher,
    opts: &ReconcileOptions,
    now_sec: i64,
) -> Result<ReconcileReport> {
    reconcile_with_trash(remote, db, locks, cache_dir, None, ignore, opts, false, now_sec)
}

/// v1.0 本番用 Reconcile:
/// - `trash_dir` 指定時は Route A (リモート削除時キャッシュ実体の SHAM_trash 退避) を実行
/// - `exclude_uncached_from_breaker` 有効時は未キャッシュ (0バイトプレースホルダー) の消失をCBカウントから除外
/// - `pending_deletes` キュー処理中のパスは再追加をスキップ
#[allow(clippy::too_many_arguments)]
pub fn reconcile_with_trash<R: RemoteStorage>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    trash_dir: Option<&Path>,
    ignore: &IgnoreMatcher,
    opts: &ReconcileOptions,
    exclude_uncached_from_breaker: bool,
    now_sec: i64,
) -> Result<ReconcileReport> {
    if !remote.check_sentinel(&opts.sentinel_file)? {
        warn!(sentinel = %opts.sentinel_file, "sentinel missing; aborting reconcile");
        return Err(SyncError::SentinelMissing);
    }

    let raw_entries = remote.list_recursive()?;
    let mut report = ReconcileReport::default();

    let mut valid_remote: HashMap<String, FileMeta> = HashMap::new();
    for entry in raw_entries {
        let raw_str = entry.rel_path.to_string_lossy();
        if !entry.kind.is_syncable() {
            report.quarantined_invalid.push(raw_str.into_owned());
            continue;
        }
        let norm = match sanitize_and_validate(&raw_str) {
            Ok(n) => n,
            Err(_) => {
                if raw_str != opts.sentinel_file {
                    report.quarantined_invalid.push(raw_str.into_owned());
                }
                continue;
            }
        };
        if ignore.is_ignored(&norm) {
            continue;
        }
        valid_remote.insert(norm, entry.meta);
    }

    let collisions: HashSet<String> =
        detect_case_collisions(valid_remote.keys().map(|s| s.as_str()));
    for col in &collisions {
        valid_remote.remove(col);
        report.quarantined_case_collision.push(col.clone());
    }

    let pending_del_set: HashSet<String> = db
        .list_pending_deletes()?
        .into_iter()
        .map(|p| p.norm_path)
        .collect();

    let local_records = db.list_all()?;
    let local_map: HashMap<String, FileRecord> = local_records
        .into_iter()
        .map(|r| (r.norm_path.clone(), r))
        .collect();
    let total_local_count = local_map.len();
    let total_cached_count = local_map.values().filter(|r| r.cache_uuid.is_some()).count();

    let mut delete_candidates = Vec::new();
    for (path, rec) in &local_map {
        if valid_remote.contains_key(path) {
            continue;
        }
        if matches!(rec.state, FileState::Dirty | FileState::Syncing) {
            report.preserved_dirty_zombies.push(path.clone());
            continue;
        }
        delete_candidates.push(path.clone());
    }

    // 大量削除サーキットブレーカー検査
    if !delete_candidates.is_empty() && !opts.approve_delete {
        let (count, denom) = if exclude_uncached_from_breaker {
            let cached_dels = delete_candidates
                .iter()
                .filter(|p| local_map.get(*p).and_then(|r| r.cache_uuid.as_ref()).is_some())
                .count();
            (cached_dels, total_cached_count)
        } else {
            (delete_candidates.len(), total_local_count)
        };

        if count > 0 {
            let ratio = if denom > 0 {
                count as f64 / denom as f64
            } else {
                0.0
            };
            let count_tripped = count >= opts.delete_breaker_min_count;
            let ratio_tripped = denom >= 5 && ratio >= opts.delete_breaker_ratio;
            if count_tripped || ratio_tripped {
                warn!(count, ratio, "mass-delete circuit breaker tripped");
                return Err(SyncError::CircuitBreakerTripped { count, ratio });
            }
        }
    }

    let quiet_sec = opts.quiet_period_sec as i64;
    for (norm_path, rmeta) in &valid_remote {
        if pending_del_set.contains(norm_path) {
            continue;
        }
        if !rmeta.is_dir && now_sec.saturating_sub(rmeta.mtime_sec) < quiet_sec {
            report.skipped_quiet.push(norm_path.clone());
            continue;
        }

        match local_map.get(norm_path) {
            None => {
                report.added.push(norm_path.clone());
                if !opts.dry_run {
                    db.upsert(&FileRecord {
                        norm_path: norm_path.clone(),
                        is_dir: rmeta.is_dir,
                        cache_uuid: None,
                        state: FileState::Placeholder,
                        is_pinned: false,
                        remote_size: rmeta.size,
                        remote_mtime: rmeta.mtime_sec,
                        last_accessed_at: now_sec,
                    })?;
                    locks.set_state_and_pin(norm_path, FileState::Placeholder, false);
                }
            }
            Some(local) => {
                let local_meta = FileMeta {
                    size: local.remote_size,
                    mtime_sec: local.remote_mtime,
                    is_dir: local.is_dir,
                };
                if local_meta.matches_within(rmeta, MTIME_TOLERANCE_SEC) {
                    if local.is_pinned && !local.is_dir && local.state == FileState::Placeholder {
                        report.pinned_needs_rehydrate.push(norm_path.clone());
                    }
                    continue;
                }

                if local.is_dir || rmeta.is_dir {
                    if !opts.dry_run {
                        let mut updated = local.clone();
                        updated.remote_mtime = rmeta.mtime_sec;
                        db.upsert(&updated)?;
                    }
                    continue;
                }
                if matches!(local.state, FileState::Dirty | FileState::Syncing) {
                    continue;
                }

                let is_open_or_held = locks
                    .get(norm_path)
                    .map(|rt| rt.open_readers > 0 || rt.hold_count > 0)
                    .unwrap_or(false);

                if local.is_pinned && !local.is_dir {
                    report.pinned_needs_rehydrate.push(norm_path.clone());
                    if !opts.dry_run {
                        let mut updated = local.clone();
                        updated.remote_size = rmeta.size;
                        updated.remote_mtime = rmeta.mtime_sec;
                        db.upsert(&updated)?;
                    }
                } else if local.state == FileState::Clean && is_open_or_held {
                    report.updated_pending_dehydrate.push(norm_path.clone());
                    if !opts.dry_run {
                        let mut updated = local.clone();
                        updated.state = FileState::PendingDehydrate;
                        updated.remote_size = rmeta.size;
                        updated.remote_mtime = rmeta.mtime_sec;
                        db.upsert(&updated)?;
                        locks.set_state(norm_path, FileState::PendingDehydrate);
                    }
                } else {
                    report.updated_dehydrated.push(norm_path.clone());
                    if !opts.dry_run {
                        let mut updated = local.clone();
                        updated.cache_uuid = None;
                        updated.state = FileState::Placeholder;
                        updated.remote_size = rmeta.size;
                        updated.remote_mtime = rmeta.mtime_sec;
                        db.upsert(&updated)?;
                        locks.update_state_if_present(norm_path, FileState::Placeholder);
                        // キャッシュ実体は DB 更新成功後にのみ削除する
                        if let Some(ref uuid) = local.cache_uuid {
                            let _ = std::fs::remove_file(cache_dir.join(uuid));
                        }
                    }
                }
            }
        }
    }

    // 5. Route A: リモート削除の確定反映 (参照 -> SHAM_trash 退避 -> DB削除 -> キャッシュ削除)
    for del_path in delete_candidates {
        if opts.dry_run {
            report.deleted.push(del_path);
            continue;
        }
        let mut cache_to_remove: Option<PathBuf> = None;
        if let Some(rec) = local_map.get(&del_path) {
            if let Some(ref uuid) = rec.cache_uuid {
                let cache_path = cache_dir.join(uuid);
                if let Some(td) = trash_dir {
                    if cache_path.is_file() {
                        if let Err(e) = archive_to_trash(td, &del_path, &cache_path, now_sec) {
                            warn!(
                                path = %del_path,
                                error = %e,
                                "failed to archive remote-deleted file to SHAM_trash; aborting delete for next retry"
                            );
                            continue;
                        }
                    }
                }
                cache_to_remove = Some(cache_path);
            } else if !rec.is_dir {
                info!(
                    path = %del_path,
                    "remote-deleted uncached placeholder; skipping download (recovery via server vfs_recycle)"
                );
            }
        }
        db.delete(&del_path)?;
        locks.remove_prefix(&del_path);
        if let Some(cache_path) = cache_to_remove {
            let _ = std::fs::remove_file(&cache_path);
        }
        report.deleted.push(del_path);
    }

    info!(
        added = report.added.len(),
        updated = report.updated_dehydrated.len(),
        pending = report.updated_pending_dehydrate.len(),
        pinned_rehydrate = report.pinned_needs_rehydrate.len(),
        deleted = report.deleted.len(),
        dry_run = opts.dry_run,
        "reconcile finished"
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RemoteEntry;
    use uuid::Uuid;

    struct EmptyRemote;
    impl RemoteStorage for EmptyRemote {
        fn check_sentinel(&self, _sentinel: &str) -> Result<bool> {
            Ok(true)
        }
        fn stat(&self, _rel_path: &Path) -> Result<Option<FileMeta>> {
            Ok(None)
        }
        fn list_recursive(&self) -> Result<Vec<RemoteEntry>> {
            Ok(Vec::new())
        }
        fn download_to(&self, _rel_path: &Path, _dest: &Path) -> Result<FileMeta> {
            unimplemented!()
        }
        fn upload_tmp(&self, _src: &Path, _tmp_rel_path: &Path) -> Result<()> {
            unimplemented!()
        }
        fn rename_atomic(&self, _from_rel: &Path, _to_rel: &Path) -> Result<FileMeta> {
            unimplemented!()
        }
        fn delete(&self, _rel_path: &Path) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn trash_archive_failure_aborts_delete_and_preserves_db_and_cache() {
        let base = std::env::temp_dir().join(format!("sham_rec_trash_fail_{}", Uuid::new_v4()));
        let cache_dir = base.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        // trash_dir の場所に通常ファイルを置き、archive_to_trash() を確実に失敗させる
        let broken_trash = base.join("broken_trash_file");
        std::fs::write(&broken_trash, b"not a directory").unwrap();

        let cache_uuid = "cached-file-uuid";
        let cache_file = cache_dir.join(cache_uuid);
        std::fs::write(&cache_file, b"precious cached data").unwrap();

        let db = StateDb::open_in_memory().unwrap();
        let locks = PathLockManager::new();
        db.upsert(&FileRecord {
            norm_path: "docs/keep.txt".into(),
            is_dir: false,
            cache_uuid: Some(cache_uuid.into()),
            state: FileState::Clean,
            is_pinned: false,
            remote_size: 20,
            remote_mtime: 1_700_000_000,
            last_accessed_at: 1_700_000_000,
        })
        .unwrap();

        let opts = ReconcileOptions {
            sentinel_file: ".vfs_root_marker".into(),
            quiet_period_sec: 0,
            delete_breaker_min_count: 10,
            delete_breaker_ratio: 0.5,
            dry_run: false,
            approve_delete: true,
        };

        let report = reconcile_with_trash(
            &EmptyRemote,
            &db,
            &locks,
            &cache_dir,
            Some(&broken_trash),
            &IgnoreMatcher::default(),
            &opts,
            true,
            1_700_000_100,
        )
        .unwrap();

        // 退避失敗により削除は中止され、DB・キャッシュともに残存すること
        assert!(report.deleted.is_empty());
        assert!(db.get("docs/keep.txt").unwrap().is_some());
        assert!(cache_file.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
