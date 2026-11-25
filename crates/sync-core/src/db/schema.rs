use crate::error::Result;
use rusqlite::Connection;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS entries (
    norm_path        TEXT PRIMARY KEY,
    is_dir           INTEGER NOT NULL,
    cache_uuid       TEXT,
    state            TEXT NOT NULL,
    is_pinned        INTEGER NOT NULL DEFAULT 0,
    remote_size      INTEGER NOT NULL DEFAULT 0,
    remote_mtime     INTEGER NOT NULL DEFAULT 0,
    last_accessed_at INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_entries_state
    ON entries(state);

CREATE INDEX IF NOT EXISTS idx_entries_lru
    ON entries(state, is_pinned, is_dir, last_accessed_at);
"#;

pub fn init_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    conn.execute_batch(SCHEMA_SQL)?;
    Ok(())
}
