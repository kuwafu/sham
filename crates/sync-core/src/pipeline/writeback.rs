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

    if rec.is_dir || rec.state != FileState::Dirty {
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
    locks.set_state(norm_path, FileState::Syncing);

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

    // ② `.tmp_sync_` へ転送（失敗時はリモートの残骸をベストエフォート削除）
    if let Err(e) = remote.upload_tmp(&local_cache_path, &tmp_rel) {
        let _ = remote.delete(&tmp_rel);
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
        // 同一秒内の複数競合による上書きを防ぐため短いランダム識別子を付与
        let unique_stamp = format!("{conflict_stamp}_{}", &tmp_token[..6]);
        let conflict_path = make_conflict_path(norm_path, &unique_stamp);
        warn!(
            path = %norm_path,
            conflict_path = %conflict_path,
            "remote changed before/during writeback; saving unconditionally as conflict"
        );
        match remote.rename_atomic(&tmp_rel, Path::new(&conflict_path)) {
            Ok(_) => {
                // 元ファイルはサーバー正本を尊重するため Placeholder へ戻す（DB更新成功後にキャッシュ削除）
                if let Some(latest) = post_stat {
                    rec.remote_size = latest.size;
                    rec.remote_mtime = latest.mtime_sec;
                }
                rec.cache_uuid = None;
                rec.state = FileState::Placeholder;
                db.upsert(&rec)?;
                locks.update_state_if_present(norm_path, FileState::Placeholder);
                let _ = std::fs::remove_file(&local_cache_path);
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
            locks.set_state(norm_path, FileState::Clean);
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
    locks.set_state(norm_path, FileState::Dirty);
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
    AbortedLocalRecreated,
    AbortedLocalHeld,
    AbortedUnknownBaseline,
}

/// Route B Step 4: ローカル再作成・Hold・ベースライン・型一致 (`is_dir`) とリモート最新 stat を
/// 検証したうえで安全に削除実行。不整合やベースライン不明時は削除を中止する。
pub fn execute_pending_delete<R: RemoteStorage>(
    remote: &R,
    db: &StateDb,
    locks: &PathLockManager,
    entry: &PendingDeleteRecord,
) -> Result<PendingDeleteOutcome> {
    // 1. ローカル側で同名エントリ（またはディレクトリ配下）が再作成されていれば中止
    if db.get(&entry.norm_path)?.is_some()
        || (entry.is_dir && !db.list_direct_children(&entry.norm_path)?.is_empty())
    {
        warn!(
            path = %entry.norm_path,
            "aborted remote delete because path was recreated locally"
        );
        db.remove_pending_delete(&entry.norm_path)?;
        return Ok(PendingDeleteOutcome::AbortedLocalRecreated);
    }

    // 2. Hold 中・オープン中・Dirty/Syncing 等の変更ブロックがあれば中止
    if locks.check_mutation_allowed(&entry.norm_path).is_err()
        || locks.has_active_readers_or_holds(&entry.norm_path)
    {
        warn!(
            path = %entry.norm_path,
            "aborted remote delete because path is held or busy locally"
        );
        db.remove_pending_delete(&entry.norm_path)?;
        return Ok(PendingDeleteOutcome::AbortedLocalHeld);
    }

    // 3. ベースライン不明 (base_mtime == 0 && base_size == 0) のままリモート削除しない
    if entry.base_mtime == 0 && entry.base_size == 0 {
        warn!(
            path = %entry.norm_path,
            "aborted remote delete because baseline metadata is unknown (size=0, mtime=0)"
        );
        db.remove_pending_delete(&entry.norm_path)?;
        return Ok(PendingDeleteOutcome::AbortedUnknownBaseline);
    }

    let rel = Path::new(&entry.norm_path);
    match remote.stat(rel)? {
        None => {
            db.remove_pending_delete(&entry.norm_path)?;
            info!(path = %entry.norm_path, "pending delete already absent on remote");
            Ok(PendingDeleteOutcome::AlreadyDeleted)
        }
        Some(cur) => {
            // 4. 型一致 (is_dir) とベースライン一致を検証
            if entry.is_dir != cur.is_dir {
                warn!(
                    path = %entry.norm_path,
                    expected_dir = entry.is_dir,
                    remote_dir = cur.is_dir,
                    "aborted remote delete due to file/directory type mismatch"
                );
                db.remove_pending_delete(&entry.norm_path)?;
                return Ok(PendingDeleteOutcome::AbortedRemoteModified);
            }

            let baseline = FileMeta {
                size: entry.base_size,
                mtime_sec: entry.base_mtime,
                is_dir: entry.is_dir,
            };
            let matches = if entry.is_dir {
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
    use crate::db::repo::FileRecord;
    use crate::RemoteEntry;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeRemote {
        entries: Mutex<HashMap<String, FileMeta>>,
        deleted: Mutex<Vec<String>>,
        fail_upload: bool,
    }

    impl FakeRemote {
        fn new(items: Vec<(&str, FileMeta)>) -> Self {
            let map = items
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            Self {
                entries: Mutex::new(map),
                deleted: Mutex::new(Vec::new()),
                fail_upload: false,
            }
        }
    }

    impl RemoteStorage for FakeRemote {
        fn check_sentinel(&self, _sentinel: &str) -> Result<bool> {
            Ok(true)
        }
        fn stat(&self, rel_path: &Path) -> Result<Option<FileMeta>> {
            let key = rel_path.to_string_lossy().replace('\\', "/");
            Ok(self.entries.lock().unwrap().get(&key).cloned())
        }
        fn list_recursive(&self) -> Result<Vec<RemoteEntry>> {
            Ok(Vec::new())
        }
        fn download_to(&self, _rel_path: &Path, _dest: &Path) -> Result<FileMeta> {
            unimplemented!()
        }
        fn upload_tmp(&self, _src: &Path, tmp_rel_path: &Path) -> Result<()> {
            let key = tmp_rel_path.to_string_lossy().replace('\\', "/");
            self.entries.lock().unwrap().insert(
                key,
                FileMeta {
                    size: 1,
                    mtime_sec: 100,
                    is_dir: false,
                },
            );
            if self.fail_upload {
                return Err(SyncError::Offline("simulated upload failure".into()));
            }
            Ok(())
        }
        fn rename_atomic(&self, from_rel: &Path, to_rel: &Path) -> Result<FileMeta> {
            let from = from_rel.to_string_lossy().replace('\\', "/");
            let to = to_rel.to_string_lossy().replace('\\', "/");
            let mut m = self.entries.lock().unwrap();
            let meta = m.remove(&from).unwrap_or(FileMeta {
                size: 1,
                mtime_sec: 100,
                is_dir: false,
            });
            m.insert(to, meta.clone());
            Ok(meta)
        }
        fn delete(&self, rel_path: &Path) -> Result<()> {
            let key = rel_path.to_string_lossy().replace('\\', "/");
            self.entries.lock().unwrap().remove(&key);
            self.deleted.lock().unwrap().push(key);
            Ok(())
        }
    }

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

    #[test]
    fn pending_delete_aborts_on_recreation_hold_type_mismatch_and_unknown_baseline() {
        let db = StateDb::open_in_memory().unwrap();
        let locks = PathLockManager::new();
        let meta_file = FileMeta {
            size: 128,
            mtime_sec: 1_700_000_000,
            is_dir: false,
        };
        let meta_dir = FileMeta {
            size: 0,
            mtime_sec: 1_700_000_000,
            is_dir: true,
        };
        let remote = FakeRemote::new(vec![
            ("recreated.txt", meta_file.clone()),
            ("held.txt", meta_file.clone()),
            ("type_mismatch", meta_dir.clone()),
            ("unknown_base.txt", meta_file.clone()),
            ("valid.txt", meta_file.clone()),
        ]);

        // 1) ローカル側で再作成済み -> 削除中止
        db.upsert(&FileRecord {
            norm_path: "recreated.txt".into(),
            is_dir: false,
            cache_uuid: None,
            state: FileState::Dirty,
            is_pinned: false,
            remote_size: 128,
            remote_mtime: 1_700_000_000,
            last_accessed_at: 1_700_000_000,
        })
        .unwrap();
        let pd1 = PendingDeleteRecord {
            norm_path: "recreated.txt".into(),
            is_dir: false,
            base_size: 128,
            base_mtime: 1_700_000_000,
            queued_at: 1_700_000_001,
        };
        db.enqueue_pending_delete(&pd1).unwrap();
        assert_eq!(
            execute_pending_delete(&remote, &db, &locks, &pd1).unwrap(),
            PendingDeleteOutcome::AbortedLocalRecreated
        );
        assert!(remote.stat(Path::new("recreated.txt")).unwrap().is_some());

        // 2) Hold 中 -> 削除中止
        locks.acquire_hold("held.txt");
        let pd2 = PendingDeleteRecord {
            norm_path: "held.txt".into(),
            is_dir: false,
            base_size: 128,
            base_mtime: 1_700_000_000,
            queued_at: 1_700_000_001,
        };
        db.enqueue_pending_delete(&pd2).unwrap();
        assert_eq!(
            execute_pending_delete(&remote, &db, &locks, &pd2).unwrap(),
            PendingDeleteOutcome::AbortedLocalHeld
        );
        assert!(remote.stat(Path::new("held.txt")).unwrap().is_some());

        // 3) 型不一致 (file vs dir) -> 削除中止
        let pd3 = PendingDeleteRecord {
            norm_path: "type_mismatch".into(),
            is_dir: false,
            base_size: 128,
            base_mtime: 1_700_000_000,
            queued_at: 1_700_000_001,
        };
        db.enqueue_pending_delete(&pd3).unwrap();
        assert_eq!(
            execute_pending_delete(&remote, &db, &locks, &pd3).unwrap(),
            PendingDeleteOutcome::AbortedRemoteModified
        );
        assert!(remote.stat(Path::new("type_mismatch")).unwrap().is_some());

        // 4) ベースライン不明 (base_size == 0 && base_mtime == 0) -> 削除中止
        let pd4 = PendingDeleteRecord {
            norm_path: "unknown_base.txt".into(),
            is_dir: false,
            base_size: 0,
            base_mtime: 0,
            queued_at: 1_700_000_001,
        };
        db.enqueue_pending_delete(&pd4).unwrap();
        assert_eq!(
            execute_pending_delete(&remote, &db, &locks, &pd4).unwrap(),
            PendingDeleteOutcome::AbortedUnknownBaseline
        );
        assert!(remote.stat(Path::new("unknown_base.txt")).unwrap().is_some());

        // 5) 条件一致時のみ正常削除
        let pd5 = PendingDeleteRecord {
            norm_path: "valid.txt".into(),
            is_dir: false,
            base_size: 128,
            base_mtime: 1_700_000_000,
            queued_at: 1_700_000_001,
        };
        db.enqueue_pending_delete(&pd5).unwrap();
        assert_eq!(
            execute_pending_delete(&remote, &db, &locks, &pd5).unwrap(),
            PendingDeleteOutcome::Deleted
        );
        assert!(remote.stat(Path::new("valid.txt")).unwrap().is_none());
    }

    #[test]
    fn writeback_skips_dir_cleans_up_failed_tmp_and_avoids_same_second_conflict_collision() {
        let base = std::env::temp_dir().join(format!("sham_wb_unit_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let db = StateDb::open_in_memory().unwrap();
        let locks = PathLockManager::new();

        // 1) is_dir はスキップ
        db.upsert(&FileRecord {
            norm_path: "folder".into(),
            is_dir: true,
            cache_uuid: None,
            state: FileState::Dirty,
            is_pinned: false,
            remote_size: 0,
            remote_mtime: 100,
            last_accessed_at: 100,
        })
        .unwrap();
        let remote_ok = FakeRemote::new(vec![]);
        assert_eq!(
            writeback_file(&remote_ok, &db, &locks, &base, "folder", "1700000000").unwrap(),
            WritebackOutcome::SkippedNotDirty
        );

        // 2) upload_tmp 失敗時に .tmp_sync_* 削除が試行される
        let cache_id = "u-fail";
        std::fs::write(base.join(cache_id), b"payload").unwrap();
        db.upsert(&FileRecord {
            norm_path: "doc.txt".into(),
            is_dir: false,
            cache_uuid: Some(cache_id.into()),
            state: FileState::Dirty,
            is_pinned: false,
            remote_size: 0,
            remote_mtime: 0,
            last_accessed_at: 100,
        })
        .unwrap();
        let mut remote_fail = FakeRemote::new(vec![]);
        remote_fail.fail_upload = true;
        assert!(writeback_file(&remote_fail, &db, &locks, &base, "doc.txt", "1700000000").is_err());
        let deleted_tmps = remote_fail.deleted.lock().unwrap().clone();
        assert_eq!(deleted_tmps.len(), 1);
        assert!(deleted_tmps[0].starts_with(".tmp_sync_"));

        // 3) 同一秒スタンプで2回競合しても別ファイル名へ退避される
        let remote_conflict = FakeRemote::new(vec![(
            "note.md",
            FileMeta {
                size: 999,
                mtime_sec: 1_700_000_500,
                is_dir: false,
            },
        )]);
        let mut paths = Vec::new();
        for i in 0..2 {
            let cid = format!("u-conf-{i}");
            std::fs::write(base.join(&cid), format!("local edit {i}")).unwrap();
            db.upsert(&FileRecord {
                norm_path: "note.md".into(),
                is_dir: false,
                cache_uuid: Some(cid),
                state: FileState::Dirty,
                is_pinned: false,
                remote_size: 10,
                remote_mtime: 1_700_000_000,
                last_accessed_at: 100,
            })
            .unwrap();
            match writeback_file(&remote_conflict, &db, &locks, &base, "note.md", "1700000999").unwrap() {
                WritebackOutcome::Conflicted { conflict_path, .. } => paths.push(conflict_path),
                other => panic!("expected Conflicted, got {other:?}"),
            }
        }
        assert_ne!(paths[0], paths[1]);
        assert!(paths[0].starts_with("note (conflict_1700000999_"));
        assert!(paths[1].starts_with("note (conflict_1700000999_"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
