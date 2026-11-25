pub mod mock_local;
pub mod probe;
pub mod smb_client;

use crate::mock_local::LocalMockRemote;
use crate::smb_client::SmbRemote;
use std::path::Path;
use sync_core::error::Result;
pub use sync_core::{FileMeta, RemoteEntry, RemoteStorage};

/// shamd 用バックエンド抽象化: 設定に応じて LocalMockRemote と本番 SmbRemote を切替
pub enum RemoteBackend {
    Mock(LocalMockRemote),
    Smb(SmbRemote),
}

impl RemoteStorage for RemoteBackend {
    fn check_sentinel(&self, sentinel: &str) -> Result<bool> {
        match self {
            Self::Mock(m) => m.check_sentinel(sentinel),
            Self::Smb(s) => s.check_sentinel(sentinel),
        }
    }
    fn stat(&self, rel_path: &Path) -> Result<Option<FileMeta>> {
        match self {
            Self::Mock(m) => m.stat(rel_path),
            Self::Smb(s) => s.stat(rel_path),
        }
    }
    fn list_recursive(&self) -> Result<Vec<RemoteEntry>> {
        match self {
            Self::Mock(m) => m.list_recursive(),
            Self::Smb(s) => s.list_recursive(),
        }
    }
    fn download_to(&self, rel_path: &Path, dest: &Path) -> Result<FileMeta> {
        match self {
            Self::Mock(m) => m.download_to(rel_path, dest),
            Self::Smb(s) => s.download_to(rel_path, dest),
        }
    }
    fn upload_tmp(&self, src: &Path, tmp_rel_path: &Path) -> Result<()> {
        match self {
            Self::Mock(m) => m.upload_tmp(src, tmp_rel_path),
            Self::Smb(s) => s.upload_tmp(src, tmp_rel_path),
        }
    }
    fn rename_atomic(&self, from_rel: &Path, to_rel: &Path) -> Result<FileMeta> {
        match self {
            Self::Mock(m) => m.rename_atomic(from_rel, to_rel),
            Self::Smb(s) => s.rename_atomic(from_rel, to_rel),
        }
    }
    fn delete(&self, rel_path: &Path) -> Result<()> {
        match self {
            Self::Mock(m) => m.delete(rel_path),
            Self::Smb(s) => s.delete(rel_path),
        }
    }
}
