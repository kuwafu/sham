use crate::db::repo::{PendingDeleteRecord, StateDb};
use crate::error::{Result, SyncError};
use crate::state::lock::PathLockManager;
use crate::state::machine::FileState;
use crate::{FileMeta, RemoteStorage};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use uuid::Uuid;

const MTIME_TOLERANCE_SEC: i64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritebackOutcome {
    Synced {
        norm_path: String,
        confirmed_meta: FileMeta,
    },
    Conflicted {
        norm_path: String,
        conflict_path: String,
    },
    SkippedNotDirty,
}

/// 同じ親ディレクトリ配下に `.tmp_sync_<token>` パスを生成する
pub fn make_tmp_sync_path(norm_path: &str, token: &str) -> PathBuf {
    let p = Path::new(norm_path);
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(format!(".tmp_sync_{token}")),
        _ => PathBuf::from(format!(".tmp_sync_{token}")),
    }
}

/// 競合退避パスを生成: `lectures/note.md` -> `lectures/note (conflict_<stamp>).md`
pub fn make_conflict_path(norm_path: &str, stamp: &str) -> String {
    let (dir, file) = match norm_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, norm_path),
    };

    let conflict_file = match file.rsplit_once('.') {
        // 先頭ドットの隠しファイル (例: .env) は拡張子分割しない
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} (conflict_{stamp}).{ext}"),
        _ => format!("{file} (conflict_{stamp})"),
    };

    match dir {
        Some(d) => format!("{d}/{conflict_file}"),
        None => conflict_file,
    }
}

/// ADD-02: 2段階 stat 検証によるアトミック書戻し
/// 1. Dirty レコードのローカルキャッシュを fsync (ADD-03)
/// 2. 事前 stat で現在のリモート状態をベースラインと照合
/// 3. `.tmp_sync_<uuid>` へストリーミングアップロード
/// 4. rename 直前に再 stat (TOCTOU 潰し)
///    - ベースラインまたは事前 stat と不一致なら即 `.conflict` へ無条件退避
/// 5. 一致なら `rename_atomic` で確定置換し、サーバー確定 `mtime+size` で SQLite 更新
///
/// `before_rename_hook` はテスト時に TOCTOU (転送中のサーバー直接上書き) を注入するためのフック。
pub fn writeback_file_with_hook<R, H>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    norm_path: &str,
    conflict_stamp: &str,
    mut before_rename_hook: H,
) -> Result<WritebackOutcome>
where
    R: RemoteStorage,
    H: FnMut(),
{
    let mut rec = db
        .get(norm_path)?
        .ok_or_else(|| SyncError::Config(format!("unknown record for writeback: {norm_path}")))?;

    if rec.state != FileState::Dirty {
        return Ok(WritebackOutcome::SkippedNotDirty);
    }

    let uuid = rec
        .cache_uuid
        .clone()
        .ok_or_else(|| SyncError::Config(format!("dirty record missing cache_uuid: {norm_path}")))?;
    let local_cache_path = cache_dir.join(&uuid);
    if !local_cache_path.is_file() {
        return Err(SyncError::Config(format!(
            "local cache missing for dirty file: {}",
            local_cache_path.display()
        )));
    }

    // ADD-03: 書戻し前にローカル実体を fsync
    if let Ok(f) = OpenOptions::new().read(true).open(&local_cache_path) {
        let _ = f.sync_all();
    }

    // 状態遷移: Dirty -> Syncing
    db.set_state(norm_path, FileState::Syncing)?;
    if let Some(mut rt) = locks.get(norm_path) {
        rt.state = FileState::Syncing;
        locks.upsert(norm_path.to_string(), rt);
    }

    let baseline = if rec.remote_mtime > 0 || rec.remote_size > 0 {
        Some(FileMeta {
            size: rec.remote_size,
            mtime_sec: rec.remote_mtime,
            is_dir: false,
        })
    } else {
        None
    };

    // ① 事前 stat
    let pre_stat = match remote.stat(Path::new(norm_path)) {
        Ok(m) => m,
        Err(e) => {
            rollback_to_dirty(db, locks, norm_path);
            return Err(e);
        }
    };

    let tmp_token = Uuid::new_v4().simple().to_string();
    let tmp_rel = make_tmp_sync_path(norm_path, &tmp_token);

    // ② `.tmp_sync_` へ転送
    if let Err(e) = remote.upload_tmp(&local_cache_path, &tmp_rel) {
        rollback_to_dirty(db, locks, norm_path);
        return Err(e);
    }

    // テスト用 TOCTOU 注入フック（本番は no-op）
    before_rename_hook();

    // ③ ADD-02 ①: rename 直前の再 stat (TOCTOU 潰し)
    let post_stat = match remote.stat(Path::new(norm_path)) {
        Ok(m) => m,
        Err(e) => {
            let _ = remote.delete(&tmp_rel);
            rollback_to_dirty(db, locks, norm_path);
            return Err(e);
        }
    };

    let conflict_detected = is_remote_mutated(&baseline, &pre_stat, &post_stat);

    if conflict_detected {
        let conflict_path = make_conflict_path(norm_path, conflict_stamp);
        warn!(
            path = %norm_path,
            conflict_path = %conflict_path,
            "remote changed before/during writeback; saving unconditionally as conflict"
        );
        match remote.rename_atomic(&tmp_rel, Path::new(&conflict_path)) {
            Ok(_) => {
                // 元ファイルはサーバー正本を尊重するため Placeholder へ戻す（退避済みなのでロストなし）
                let _ = std::fs::remove_file(&local_cache_path);
                if let Some(latest) = post_stat {
                    rec.remote_size = latest.size;
                    rec.remote_mtime = latest.mtime_sec;
                }
                rec.cache_uuid = None;
                rec.state = FileState::Placeholder;
                db.upsert(&rec)?;
                if let Some(mut rt) = locks.get(norm_path) {
                    rt.state = FileState::Placeholder;
                    locks.upsert(norm_path.to_string(), rt);
                }
                return Ok(WritebackOutcome::Conflicted {
                    norm_path: norm_path.to_string(),
                    conflict_path,
                });
            }
            Err(e) => {
                let _ = remote.delete(&tmp_rel);
                rollback_to_dirty(db, locks, norm_path);
                return Err(e);
            }
        }
    }

    // ④ アトミック置換 & ADD-02 ②: サーバー確定 mtime+size 再取得
    match remote.rename_atomic(&tmp_rel, Path::new(norm_path)) {
        Ok(confirmed) => {
            rec.state = FileState::Clean;
            rec.remote_size = confirmed.size;
            rec.remote_mtime = confirmed.mtime_sec;
            db.upsert(&rec)?;
            if let Some(mut rt) = locks.get(norm_path) {
                rt.state = FileState::Clean;
                locks.upsert(norm_path.to_string(), rt);
            }
            info!(path = %norm_path, size = confirmed.size, "atomic writeback succeeded");
            Ok(WritebackOutcome::Synced {
                norm_path: norm_path.to_string(),
                confirmed_meta: confirmed,
            })
        }
        Err(e) => {
            let _ = remote.delete(&tmp_rel);
            rollback_to_dirty(db, locks, norm_path);
            Err(e)
        }
    }
}

pub fn writeback_file<R: RemoteStorage>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    cache_dir: &Path,
    norm_path: &str,
    conflict_stamp: &str,
) -> Result<WritebackOutcome> {
    writeback_file_with_hook(remote, db, locks, cache_dir, norm_path, conflict_stamp, || {})
}

fn rollback_to_dirty(db: &StateDb, locks: &PathLockManager, norm_path: &str) {
    let _ = db.set_state(norm_path, FileState::Dirty);
    if let Some(mut rt) = locks.get(norm_path) {
        rt.state = FileState::Dirty;
        locks.upsert(norm_path.to_string(), rt);
    }
}

fn is_remote_mutated(
    baseline: &Option<FileMeta>,
    pre_stat: &Option<FileMeta>,
    post_stat: &Option<FileMeta>,
) -> bool {
    // 1. 事前 stat と直前 stat が食い違えば転送中にサーバーが直接書き換わった (TOCTOU)
    match (pre_stat, post_stat) {
        (Some(a), Some(b)) => {
            if !a.matches_within(b, MTIME_TOLERANCE_SEC) {
                return true;
            }
        }
        (None, Some(_)) | (Some(_), None) => return true,
        (None, None) => {}
    }

    // 2. ベースラインと直前 stat の比較
    //    ※Dirty中にリモートから削除された(None)ケースは設計上「ゾンビ復活(ローカル正本優先)」なので競合扱いしない
    match (baseline, post_stat) {
        (Some(base), Some(cur)) => !base.matches_within(cur, MTIME_TOLERANCE_SEC),
        // ローカル新規作成のつもりが、サーバー側に既に同名ファイルが存在していた場合は競合
        (None, Some(_)) => true,
        (_, None) => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingDeleteOutcome {
    Deleted,
    AlreadyDeleted,
    AbortedRemoteModified,
}

/// Route B Step 4: リモート最新 stat とベースラインの一致を確認したうえで安全に削除実行。
/// リモート側が新しく書き換わっていた場合は削除を中止し、Reconcile で雲マーク復元させる。
pub fn execute_pending_delete<R: RemoteStorage>(
    remote: &R,
    db: &StateDb,
    entry: &PendingDeleteRecord,
) -> Result<PendingDeleteOutcome> {
    let rel = Path::new(&entry.norm_path);
    match remote.stat(rel)? {
        None => {
            db.remove_pending_delete(&entry.norm_path)?;
            info!(path = %entry.norm_path, "pending delete already absent on remote");
            Ok(PendingDeleteOutcome::AlreadyDeleted)
        }
        Some(cur) => {
            let baseline = FileMeta {
                size: entry.base_size,
                mtime_sec: entry.base_mtime,
                is_dir: entry.is_dir,
            };
            let matches = if entry.is_dir && cur.is_dir {
                true
            } else if entry.base_mtime == 0 && entry.base_size == 0 {
                true
            } else {
                baseline.matches_within(&cur, MTIME_TOLERANCE_SEC)
            };

            if !matches {
                warn!(
                    path = %entry.norm_path,
                    base_size = entry.base_size,
                    base_mtime = entry.base_mtime,
                    cur_size = cur.size,
                    cur_mtime = cur.mtime_sec,
                    "aborted remote delete because remote file was modified; will restore placeholder"
                );
                db.remove_pending_delete(&entry.norm_path)?;
                return Ok(PendingDeleteOutcome::AbortedRemoteModified);
            }

            remote.delete(rel)?;
            db.remove_pending_delete(&entry.norm_path)?;
            info!(path = %entry.norm_path, "propagated local deletion to remote");
            Ok(PendingDeleteOutcome::Deleted)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_conflict_paths_cleanly() {
        assert_eq!(
            make_conflict_path("lectures/note.md", "20261125"),
            "lectures/note (conflict_20261125).md"
        );
        assert_eq!(
            make_conflict_path("Makefile", "20261125"),
            "Makefile (conflict_20261125)"
        );
        assert_eq!(
            make_conflict_path("dir/.env", "20261125"),
            "dir/.env (conflict_20261125)"
        );
    }
}
