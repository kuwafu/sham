pub mod config;
pub mod db;
pub mod error;
pub mod guard;
pub mod pipeline;
pub mod state;

use crate::error::Result;
use crate::guard::ignore::EntryKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub size: u64,
    pub mtime_sec: i64,
    pub is_dir: bool,
}

impl FileMeta {
    /// SMB/ZFS間のタイムスタンプ誤差(±2秒)を許容した一致判定
    pub fn matches_within(&self, other: &FileMeta, tolerance_sec: i64) -> bool {
        self.is_dir == other.is_dir
            && self.size == other.size
            && (self.mtime_sec - other.mtime_sec).abs() <= tolerance_sec
    }
}

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub rel_path: PathBuf,
    pub kind: EntryKind,
    pub meta: FileMeta,
}

/// リモートストレージ抽象化 (本番: ユーザー空間SMB2/3 / テスト: ローカルモック)
pub trait RemoteStorage: Send + Sync {
    fn check_sentinel(&self, sentinel: &str) -> Result<bool>;
    fn stat(&self, rel_path: &Path) -> Result<Option<FileMeta>>;
    fn list_recursive(&self) -> Result<Vec<RemoteEntry>>;
    fn download_to(&self, rel_path: &Path, dest: &Path) -> Result<FileMeta>;
    fn upload_tmp(&self, src: &Path, tmp_rel_path: &Path) -> Result<()>;
    fn rename_atomic(&self, from_rel: &Path, to_rel: &Path) -> Result<FileMeta>;
    fn delete(&self, rel_path: &Path) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchContext {
    UserExplicit,
    BackgroundPrefetch,
}

/// OS抽象化インターフェース境界 (v2.2)
/// ロジック本体は sync-core に閉じ込め、OS固有アダプタはこのトレイトのみ実装する。
pub trait VfsBackend: Send + Sync {
    fn create_placeholder(&self, rel_path: &Path, meta: &FileMeta) -> Result<()>;
    fn dehydrate_file(&self, rel_path: &Path) -> Result<()>;
    fn set_pin_state(&self, rel_path: &Path, pinned: bool) -> Result<()>;
    fn set_in_sync_state(&self, rel_path: &Path, in_sync: bool) -> Result<()>;
    fn on_fetch_data(&self, rel_path: &Path, ctx: FetchContext) -> Result<()>;
    fn on_close_handle(&self, rel_path: &Path, modified: bool) -> Result<()>;
    fn on_delete_or_rename(&self, rel_path: &Path) -> Result<()>;
}
