use crate::db::repo::StateDb;
use crate::error::Result;
use crate::state::machine::FileState;
use std::path::{Path, PathBuf};

/// ADD-03 ①: 起動時に電源断等で残留した Syncing レコードを無条件で Dirty へ戻す
pub fn rollback_syncing_on_startup(db: &StateDb) -> Result<Vec<String>> {
    let stuck = db.list_by_state(FileState::Syncing)?;
    let mut rolled_back = Vec::with_capacity(stuck.len());
    for rec in stuck {
        db.set_state(&rec.norm_path, FileState::Dirty)?;
        rolled_back.push(rec.norm_path);
    }
    Ok(rolled_back)
}

#[derive(Debug)]
pub struct NukeReport {
    pub salvaged_files: Vec<PathBuf>,
    pub db_was_corrupted: bool,
}

/// ADD-03 ②: DB全損・非常脱出モード (Nuke & Rebuild)
/// - DBが読める場合: Dirty / Syncing のローカル実体を salvage_dir へ退避
/// - DBが破損している場合: cache_dir 内の全キャッシュ実体を salvage_dir へ丸ごと退避
/// - その後 SQLite (+ WAL/SHM) を初期化してクリーンな StateDb を返す
pub fn nuke_and_rebuild(
    db_path: &Path,
    cache_dir: &Path,
    salvage_dir: &Path,
) -> Result<(StateDb, NukeReport)> {
    std::fs::create_dir_all(salvage_dir)?;
    let mut salvaged_files = Vec::new();
    let mut db_was_corrupted = false;

    let dirty_uuids: Option<Vec<(String, String)>> = match StateDb::open(db_path) {
        Ok(existing) => match existing.list_all() {
            Ok(records) => Some(
                records
                    .into_iter()
                    .filter(|r| matches!(r.state, FileState::Dirty | FileState::Syncing))
                    .filter_map(|r| r.cache_uuid.map(|u| (r.norm_path, u)))
                    .collect(),
            ),
            Err(_) => {
                db_was_corrupted = true;
                None
            }
        },
        Err(_) => {
            db_was_corrupted = true;
            None
        }
    };

    match dirty_uuids {
        Some(targets) => {
            for (norm_path, uuid) in targets {
                let src = cache_dir.join(&uuid);
                if src.is_file() {
                    let safe_name = norm_path.replace('/', "__");
                    let dst = salvage_dir.join(format!("{uuid}_{safe_name}"));
                    std::fs::copy(&src, &dst)?;
                    salvaged_files.push(dst);
                }
            }
        }
        None => {
            // DB破損時はロストゼロ最優先でキャッシュ実体を全退避
            if cache_dir.is_dir() {
                for entry in std::fs::read_dir(cache_dir)? {
                    let entry = entry?;
                    let p = entry.path();
                    if !p.is_file() {
                        continue;
                    }
                    let fname = entry.file_name();
                    let fname_str = fname.to_string_lossy();
                    if fname_str.ends_with(".db")
                        || fname_str.ends_with(".db-wal")
                        || fname_str.ends_with(".db-shm")
                    {
                        continue;
                    }
                    let dst = salvage_dir.join(&fname);
                    std::fs::copy(&p, &dst)?;
                    salvaged_files.push(dst);
                }
            }
        }
    }

    // DB本体およびWAL/SHMサイドカーを除去してまっさら再生成
    for suffix in ["", "-wal", "-shm"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        let candidate = PathBuf::from(os);
        if candidate.exists() {
            let _ = std::fs::remove_file(candidate);
        }
    }

    let fresh_db = StateDb::open(db_path)?;
    Ok((
        fresh_db,
        NukeReport {
            salvaged_files,
            db_was_corrupted,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repo::FileRecord;
    use uuid::Uuid;

    #[test]
    fn rolls_back_stuck_syncing_entries() {
        let db = StateDb::open_in_memory().unwrap();
        db.upsert(&FileRecord {
            norm_path: "lectures/stuck.md".into(),
            is_dir: false,
            cache_uuid: Some("u1".into()),
            state: FileState::Syncing,
            is_pinned: false,
            remote_size: 10,
            remote_mtime: 20,
            last_accessed_at: 30,
        })
        .unwrap();

        let rolled = rollback_syncing_on_startup(&db).unwrap();
        assert_eq!(rolled, vec!["lectures/stuck.md"]);
        assert_eq!(
            db.get("lectures/stuck.md").unwrap().unwrap().state,
            FileState::Dirty
        );
    }

    #[test]
    fn nuke_and_rebuild_salvages_dirty_files_even_on_corrupt_db() {
        let base = std::env::temp_dir().join(format!("sham_nuke_{}", Uuid::new_v4()));
        let cache_dir = base.join("cache");
        let salvage_dir = base.join("salvage");
        let db_path = cache_dir.join("state.db");
        std::fs::create_dir_all(&cache_dir).unwrap();

        // 壊れたDBファイルとキャッシュ実体を配置
        std::fs::write(&db_path, b"NOT A VALID SQLITE DATABASE!!!").unwrap();
        std::fs::write(cache_dir.join("orphan-uuid-1"), b"precious user note").unwrap();

        let (fresh_db, report) = nuke_and_rebuild(&db_path, &cache_dir, &salvage_dir).unwrap();
        assert!(report.db_was_corrupted);
        assert_eq!(report.salvaged_files.len(), 1);
        assert_eq!(
            std::fs::read(&report.salvaged_files[0]).unwrap(),
            b"precious user note"
        );
        assert!(fresh_db.list_all().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
