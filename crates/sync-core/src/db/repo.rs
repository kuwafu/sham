use crate::db::schema::init_connection;
use crate::error::Result;
use crate::state::machine::FileState;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;
use std::sync::Mutex;

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub norm_path: String,
    pub is_dir: bool,
    pub cache_uuid: Option<String>,
    pub state: FileState,
    pub is_pinned: bool,
    pub remote_size: u64,
    pub remote_mtime: i64,
    pub last_accessed_at: i64,
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDeleteRecord {
    pub norm_path: String,
    pub is_dir: bool,
    pub base_size: u64,
    pub base_mtime: i64,
    pub queued_at: i64,
}

pub struct StateDb {
    conn: Mutex<Connection>,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        init_connection(&conn)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS pending_deletes (
                norm_path TEXT PRIMARY KEY,
                is_dir INTEGER NOT NULL DEFAULT 0,
                base_size INTEGER NOT NULL DEFAULT 0,
                base_mtime INTEGER NOT NULL DEFAULT 0,
                queued_at INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        init_connection(&conn)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS pending_deletes (
                norm_path TEXT PRIMARY KEY,
                is_dir INTEGER NOT NULL DEFAULT 0,
                base_size INTEGER NOT NULL DEFAULT 0,
                base_mtime INTEGER NOT NULL DEFAULT 0,
                queued_at INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
        let state_str: String = row.get(3)?;
        let state = FileState::parse_str(&state_str).unwrap_or(FileState::Placeholder);
        let size_i64: i64 = row.get(5)?;
        Ok(FileRecord {
            norm_path: row.get(0)?,
            is_dir: row.get::<_, i64>(1)? != 0,
            cache_uuid: row.get(2)?,
            state,
            is_pinned: row.get::<_, i64>(4)? != 0,
            remote_size: size_i64.max(0) as u64,
            remote_mtime: row.get(6)?,
            last_accessed_at: row.get(7)?,
        })
    }

    pub fn upsert(&self, rec: &FileRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO entries (
                norm_path, is_dir, cache_uuid, state, is_pinned,
                remote_size, remote_mtime, last_accessed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(norm_path) DO UPDATE SET
                is_dir = excluded.is_dir,
                cache_uuid = excluded.cache_uuid,
                state = excluded.state,
                is_pinned = excluded.is_pinned,
                remote_size = excluded.remote_size,
                remote_mtime = excluded.remote_mtime,
                last_accessed_at = excluded.last_accessed_at",
            params![
                rec.norm_path,
                rec.is_dir as i64,
                rec.cache_uuid,
                rec.state.as_str(),
                rec.is_pinned as i64,
                rec.remote_size as i64,
                rec.remote_mtime,
                rec.last_accessed_at,
            ],
        )?;
        Ok(())
    }

    pub fn get(&self, norm_path: &str) -> Result<Option<FileRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT norm_path, is_dir, cache_uuid, state, is_pinned,
                    remote_size, remote_mtime, last_accessed_at
             FROM entries WHERE norm_path = ?1",
        )?;
        let res = stmt.query_row(params![norm_path], Self::map_row).optional()?;
        Ok(res)
    }

    pub fn delete(&self, norm_path: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn.execute("DELETE FROM entries WHERE norm_path = ?1", params![norm_path])?;
        Ok(affected > 0)
    }

    pub fn set_state(&self, norm_path: &str, state: FileState) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn.execute(
            "UPDATE entries SET state = ?1 WHERE norm_path = ?2",
            params![state.as_str(), norm_path],
        )?;
        Ok(affected > 0)
    }


    pub fn clear_cache_to_placeholder(&self, norm_path: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn.execute(
            "UPDATE entries SET cache_uuid = NULL, state = 'Placeholder' WHERE norm_path = ?1",
            params![norm_path],
        )?;
        Ok(affected > 0)
    }

    pub fn touch_access(&self, norm_path: &str, now_sec: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn.execute(
            "UPDATE entries SET last_accessed_at = ?1 WHERE norm_path = ?2",
            params![now_sec, norm_path],
        )?;
        Ok(affected > 0)
    }

    pub fn set_pin(&self, norm_path: &str, pinned: bool) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn.execute(
            "UPDATE entries SET is_pinned = ?1 WHERE norm_path = ?2",
            params![pinned as i64, norm_path],
        )?;
        Ok(affected > 0)
    }

    pub fn list_all(&self) -> Result<Vec<FileRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT norm_path, is_dir, cache_uuid, state, is_pinned,
                    remote_size, remote_mtime, last_accessed_at
             FROM entries ORDER BY norm_path ASC",
        )?;
        let rows = stmt
            .query_map([], Self::map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_by_state(&self, state: FileState) -> Result<Vec<FileRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT norm_path, is_dir, cache_uuid, state, is_pinned,
                    remote_size, remote_mtime, last_accessed_at
             FROM entries WHERE state = ?1 ORDER BY norm_path ASC",
        )?;
        let rows = stmt
            .query_map(params![state.as_str()], Self::map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// v2.2 LRUパージ候補: Clean かつ 非Pin の実体ファイルのみをアクセス古い順に返す

    /// 指定ディレクトリ直下のエントリのみ返す (parent == "" ならルート直下)
    pub fn list_direct_children(&self, parent: &str) -> Result<Vec<FileRecord>> {
        let all = self.list_all()?;
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            format!("{}/", parent.trim_end_matches('/'))
        };
        Ok(all
            .into_iter()
            .filter(|rec| {
                if prefix.is_empty() {
                    !rec.norm_path.contains('/')
                } else if let Some(rest) = rec.norm_path.strip_prefix(&prefix) {
                    !rest.is_empty() && !rest.contains('/')
                } else {
                    false
                }
            })
            .collect())
    }

    /// 単体またはディレクトリ配下の norm_path をまとめてリネームする (トランザクション保護 + LIKEエスケープ)
    pub fn rename_prefix(&self, old_path: &str, new_path: &str) -> Result<()> {
        if old_path == new_path {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", new_path.trim_end_matches('/'));
        let like_pat = format!("{}%", escape_like(&old_prefix));

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let targets: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT norm_path FROM entries WHERE norm_path = ?1 OR norm_path LIKE ?2 ESCAPE '\\'",
            )?;
            let rows = stmt
                .query_map(params![old_path, like_pat], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };

        for t in targets {
            let updated = if t == old_path {
                new_path.to_string()
            } else if let Some(rest) = t.strip_prefix(&old_prefix) {
                format!("{new_prefix}{rest}")
            } else {
                continue;
            };
            tx.execute(
                "UPDATE OR REPLACE entries SET norm_path = ?1 WHERE norm_path = ?2",
                params![updated, t],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_lru_evictable(&self) -> Result<Vec<FileRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT norm_path, is_dir, cache_uuid, state, is_pinned,
                    remote_size, remote_mtime, last_accessed_at
             FROM entries
             WHERE state = 'Clean' AND is_pinned = 0 AND is_dir = 0 AND cache_uuid IS NOT NULL
             ORDER BY last_accessed_at ASC",
        )?;
        let rows = stmt
            .query_map([], Self::map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_prefix(&self, norm_path: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let prefix = format!("{}/", norm_path.trim_end_matches('/'));
        let like_pat = format!("{}%", escape_like(&prefix));
        let affected = conn.execute(
            "DELETE FROM entries WHERE norm_path = ?1 OR norm_path LIKE ?2 ESCAPE '\\'",
            params![norm_path, like_pat],
        )?;
        Ok(affected)
    }

    pub fn enqueue_pending_delete(&self, rec: &PendingDeleteRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO pending_deletes (norm_path, is_dir, base_size, base_mtime, queued_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(norm_path) DO UPDATE SET
                is_dir = excluded.is_dir,
                base_size = excluded.base_size,
                base_mtime = excluded.base_mtime,
                queued_at = excluded.queued_at",
            params![
                rec.norm_path,
                rec.is_dir as i64,
                rec.base_size as i64,
                rec.base_mtime,
                rec.queued_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_pending_delete(&self, norm_path: &str) -> Result<Option<PendingDeleteRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT norm_path, is_dir, base_size, base_mtime, queued_at
             FROM pending_deletes WHERE norm_path = ?1",
        )?;
        let res = stmt
            .query_row(params![norm_path], |row| {
                let sz: i64 = row.get(2)?;
                Ok(PendingDeleteRecord {
                    norm_path: row.get(0)?,
                    is_dir: row.get::<_, i64>(1)? != 0,
                    base_size: sz.max(0) as u64,
                    base_mtime: row.get(3)?,
                    queued_at: row.get(4)?,
                })
            })
            .optional()?;
        Ok(res)
    }

    pub fn remove_pending_delete(&self, norm_path: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn.execute(
            "DELETE FROM pending_deletes WHERE norm_path = ?1",
            params![norm_path],
        )?;
        Ok(affected > 0)
    }

    pub fn list_pending_deletes(&self) -> Result<Vec<PendingDeleteRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT norm_path, is_dir, base_size, base_mtime, queued_at
             FROM pending_deletes ORDER BY queued_at ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let sz: i64 = row.get(2)?;
                Ok(PendingDeleteRecord {
                    norm_path: row.get(0)?,
                    is_dir: row.get::<_, i64>(1)? != 0,
                    base_size: sz.max(0) as u64,
                    base_mtime: row.get(3)?,
                    queued_at: row.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn wal_checkpoint(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_and_lru_respects_pinning() {
        let db = StateDb::open_in_memory().unwrap();
        db.upsert(&FileRecord {
            norm_path: "lectures/pinned.pdf".into(),
            is_dir: false,
            cache_uuid: Some("uuid-pin".into()),
            state: FileState::Clean,
            is_pinned: true,
            remote_size: 1024,
            remote_mtime: 100,
            last_accessed_at: 1,
        })
        .unwrap();
        db.upsert(&FileRecord {
            norm_path: "tmp/old.pdf".into(),
            is_dir: false,
            cache_uuid: Some("uuid-old".into()),
            state: FileState::Clean,
            is_pinned: false,
            remote_size: 2048,
            remote_mtime: 100,
            last_accessed_at: 10,
        })
        .unwrap();
        db.upsert(&FileRecord {
            norm_path: "tmp/new.pdf".into(),
            is_dir: false,
            cache_uuid: Some("uuid-new".into()),
            state: FileState::Clean,
            is_pinned: false,
            remote_size: 2048,
            remote_mtime: 100,
            last_accessed_at: 50,
        })
        .unwrap();

        let evictable = db.list_lru_evictable().unwrap();
        let paths: Vec<&str> = evictable.iter().map(|r| r.norm_path.as_str()).collect();
        assert_eq!(paths, vec!["tmp/old.pdf", "tmp/new.pdf"]);
    }

    #[test]
    fn rename_and_delete_prefix_escape_like_wildcards() {
        let db = StateDb::open_in_memory().unwrap();
        let make_rec = |path: &str, is_dir: bool| FileRecord {
            norm_path: path.into(),
            is_dir,
            cache_uuid: None,
            state: FileState::Placeholder,
            is_pinned: false,
            remote_size: 10,
            remote_mtime: 100,
            last_accessed_at: 100,
        };

        // `_` や `%` を含むディレクトリと、ワイルドカード誤爆しやすい別ディレクトリ
        for (p, is_dir) in [
            ("proj_1", true),
            ("proj_1/a.txt", false),
            ("projX1", true),
            ("projX1/keep.txt", false),
            ("100%", true),
            ("100%/report.pdf", false),
            ("1000/keep_pct.pdf", false),
        ] {
            db.upsert(&make_rec(p, is_dir)).unwrap();
        }

        // `proj_1` のリネームで `projX1` が誤爆しないこと
        db.rename_prefix("proj_1", "proj_renamed").unwrap();
        assert!(db.get("proj_1").unwrap().is_none());
        assert!(db.get("proj_1/a.txt").unwrap().is_none());
        assert!(db.get("proj_renamed").unwrap().is_some());
        assert!(db.get("proj_renamed/a.txt").unwrap().is_some());
        assert!(db.get("projX1").unwrap().is_some());
        assert!(db.get("projX1/keep.txt").unwrap().is_some());

        // `100%` の削除で `1000/keep_pct.pdf` が誤爆しないこと
        let deleted = db.delete_prefix("100%").unwrap();
        assert_eq!(deleted, 2);
        assert!(db.get("100%").unwrap().is_none());
        assert!(db.get("100%/report.pdf").unwrap().is_none());
        assert!(db.get("1000/keep_pct.pdf").unwrap().is_some());
    }
}
