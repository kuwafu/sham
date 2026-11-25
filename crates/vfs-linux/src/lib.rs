#[cfg(target_os = "linux")]
pub mod fuse_ops;
#[cfg(target_os = "linux")]
pub mod inode_table;

#[cfg(target_os = "linux")]
use crate::fuse_ops::ShamFuseFs;
#[cfg(target_os = "linux")]
use fuser::{BackgroundSession, MountOption};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use sync_core::db::repo::StateDb;
#[cfg(target_os = "linux")]
use sync_core::error::Result;
#[cfg(target_os = "linux")]
use sync_core::state::lock::PathLockManager;
#[cfg(target_os = "linux")]
use sync_core::RemoteStorage;
#[cfg(target_os = "linux")]
use tokio::sync::mpsc::UnboundedSender;

#[cfg(target_os = "linux")]
pub fn mount_background<R: RemoteStorage + 'static>(
    mount_point: &Path,
    remote: Arc<R>,
    db: Arc<StateDb>,
    locks: Arc<PathLockManager>,
    cache_dir: PathBuf,
    min_free_bytes: u64,
    writeback_tx: UnboundedSender<String>,
    hydrated_tx: UnboundedSender<String>,
) -> Result<BackgroundSession> {
    std::fs::create_dir_all(mount_point)?;
    let fs = ShamFuseFs::new(remote, db, locks, cache_dir, min_free_bytes, writeback_tx, hydrated_tx);
    let opts = vec![
        MountOption::FSName("sham".into()),
        MountOption::RW,
    ];
    let session = fuser::spawn_mount2(fs, mount_point, &opts)?;
    Ok(session)
}
