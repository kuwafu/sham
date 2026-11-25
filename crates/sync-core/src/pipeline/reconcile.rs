use crate::db::repo::{FileRecord, StateDb};
use crate::error::{Result, SyncError};
use crate::guard::filename::{detect_case_collisions, sanitize_and_validate};
use crate::guard::ignore::IgnoreMatcher;
use crate::state::lock::{EntryRuntimeState, PathLockManager};
use crate::state::machine::FileState;
use crate::{FileMeta, RemoteStorage};
use std::collections::{HashMap, HashSet};
use std::path::Path;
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

/// サーバー正本とローカル SQLite 状態を突合する Reconcile 本体
pub fn reconcile<R: RemoteStorage>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    ignore: &IgnoreMatcher,
    opts: &ReconcileOptions,
    now_sec: i64,
) -> Result<ReconcileReport> {
    // ADD-01 ①: 共有ルートセンチネル確認
    if !remote.check_sentinel(&opts.sentinel_file)? {
        warn!(sentinel = %opts.sentinel_file, "sentinel missing; aborting reconcile");
        return Err(SyncError::SentinelMissing);
    }

    let raw_entries = remote.list_recursive()?;
    let mut report = ReconcileReport::default();

    // 1. 特殊ファイル・禁止文字・.syncignore をフィルタ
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
                // `.vfs_root_marker` / `.tmp_sync_*` / 禁止文字 等は隔離・除外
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

    // 2. Linux ケース違い重複 (a.txt vs A.txt) を一括検出して同期対象から隔離
    let collisions: HashSet<String> =
        detect_case_collisions(valid_remote.keys().map(|s| s.as_str()));
    for col in &collisions {
        valid_remote.remove(col);
        report.quarantined_case_collision.push(col.clone());
    }

    let local_records = db.list_all()?;
    let local_map: HashMap<String, FileRecord> = local_records
        .into_iter()
        .map(|r| (r.norm_path.clone(), r))
        .collect();
    let total_local_count = local_map.len();

    // 3. 削除候補の抽出（ローカルにありリモートから消えたもの）
    let mut delete_candidates = Vec::new();
    for (path, rec) in &local_map {
        if valid_remote.contains_key(path) {
            continue;
        }
        if matches!(rec.state, FileState::Dirty | FileState::Syncing) {
            // Dirty中のリモート削除は無視しローカル正本として再作成(ゾンビ復活)
            report.preserved_dirty_zombies.push(path.clone());
            continue;
        }
        delete_candidates.push(path.clone());
    }

    // ADD-01 ②: 大量削除サーキットブレーカー検査
    if !delete_candidates.is_empty() && !opts.approve_delete {
        let count = delete_candidates.len();
        let ratio = if total_local_count > 0 {
            count as f64 / total_local_count as f64
        } else {
            0.0
        };
        let count_tripped = count >= opts.delete_breaker_min_count;
        let ratio_tripped = total_local_count >= 5 && ratio >= opts.delete_breaker_ratio;
        if count_tripped || ratio_tripped {
            warn!(count, ratio, "mass-delete circuit breaker tripped");
            return Err(SyncError::CircuitBreakerTripped { count, ratio });
        }
    }

    // 4. 新規・更新の反映
    let quiet_sec = opts.quiet_period_sec as i64;
    for (norm_path, rmeta) in &valid_remote {
        // クワイエット期間: サーバー側 mtime が3秒以内の通常ファイルは書込途中とみなしてスキップ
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
                    locks.upsert(
                        norm_path.clone(),
                        EntryRuntimeState {
                            state: FileState::Placeholder,
                            ..Default::default()
                        },
                    );
                }
            }
            Some(local) => {
                let local_meta = FileMeta {
                    size: local.remote_size,
                    mtime_sec: local.remote_mtime,
                    is_dir: local.is_dir,
                };
                if local_meta.matches_within(rmeta, MTIME_TOLERANCE_SEC) {
                    // Pin済みなのにまだ Placeholder のままなら裏DLリストへ積む
                    if local.is_pinned && !local.is_dir && local.state == FileState::Placeholder {
                        report.pinned_needs_rehydrate.push(norm_path.clone());
                    }
                    continue;
                }

                // サーバー側更新を検知
                if local.is_dir || rmeta.is_dir {
                    if !opts.dry_run {
                        let mut updated = local.clone();
                        updated.remote_mtime = rmeta.mtime_sec;
                        db.upsert(&updated)?;
                    }
                    continue;
                }
                if matches!(local.state, FileState::Dirty | FileState::Syncing) {
                    // Dirty中はローカル優先（次回Writebackの2段階statで安全に .conflict 解決）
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
                        if let Some(mut rt) = locks.get(norm_path) {
                            rt.state = FileState::PendingDehydrate;
                            locks.upsert(norm_path.clone(), rt);
                        }
                    }
                } else {
                    report.updated_dehydrated.push(norm_path.clone());
                    if !opts.dry_run {
                        if let Some(ref uuid) = local.cache_uuid {
                            let _ = std::fs::remove_file(cache_dir.join(uuid));
                        }
                        let mut updated = local.clone();
                        updated.cache_uuid = None;
                        updated.state = FileState::Placeholder;
                        updated.remote_size = rmeta.size;
                        updated.remote_mtime = rmeta.mtime_sec;
                        db.upsert(&updated)?;
                        if let Some(mut rt) = locks.get(norm_path) {
                            rt.state = FileState::Placeholder;
                            locks.upsert(norm_path.clone(), rt);
                        }
                    }
                }
            }
        }
    }

    // 5. 削除の確定反映
    for del_path in delete_candidates {
        report.deleted.push(del_path.clone());
        if !opts.dry_run {
            if let Some(rec) = local_map.get(&del_path) {
                if let Some(ref uuid) = rec.cache_uuid {
                    let _ = std::fs::remove_file(cache_dir.join(uuid));
                }
            }
            db.delete(&del_path)?;
        }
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
