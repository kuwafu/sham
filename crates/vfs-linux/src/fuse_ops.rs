use crate::inode_table::{InodeTable, ROOT_INO};
use dashmap::DashMap;
use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow,
};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sync_core::db::repo::{FileRecord, StateDb};
use sync_core::guard::filename::sanitize_and_validate;
use sync_core::pipeline::hydrate::{available_disk_bytes, hydrate_file};
use sync_core::state::lock::PathLockManager;
use sync_core::state::machine::FileState;
use sync_core::{FetchContext, RemoteStorage};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(1);

struct OpenHandle {
    norm_path: String,
    cache_path: PathBuf,
    modified: bool,
}

pub struct ShamFuseFs<R: RemoteStorage + 'static> {
    remote: Arc<R>,
    db: Arc<StateDb>,
    locks: Arc<PathLockManager>,
    cache_dir: PathBuf,
    min_free_bytes: u64,
    inodes: InodeTable,
    next_fh: AtomicU64,
    handles: DashMap<u64, OpenHandle>,
    writeback_tx: UnboundedSender<String>,
    hydrated_tx: UnboundedSender<String>,
    uid: u32,
    gid: u32,
}

impl<R: RemoteStorage + 'static> ShamFuseFs<R> {
    pub fn new(
        remote: Arc<R>,
        db: Arc<StateDb>,
        locks: Arc<PathLockManager>,
        cache_dir: PathBuf,
        min_free_bytes: u64,
        writeback_tx: UnboundedSender<String>,
    hydrated_tx: UnboundedSender<String>,
    ) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        Self {
            remote,
            db,
            locks,
            cache_dir,
            min_free_bytes,
            inodes: InodeTable::new(),
            next_fh: AtomicU64::new(1),
            handles: DashMap::new(),
            writeback_tx,
            hydrated_tx,
            uid,
            gid,
        }
    }

    fn now_sec() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn root_attr(&self) -> FileAttr {
        let now = SystemTime::now();
        FileAttr {
            ino: ROOT_INO,
            size: 0,
            blocks: 0,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn attr_from_record(&self, ino: u64, rec: &FileRecord) -> FileAttr {
        let mtime = UNIX_EPOCH + Duration::from_secs(rec.remote_mtime.max(0) as u64);
        let size = if rec.is_dir {
            0
        } else if let Some(ref uuid) = rec.cache_uuid {
            std::fs::metadata(self.cache_dir.join(uuid))
                .map(|m| m.len())
                .unwrap_or(rec.remote_size)
        } else {
            rec.remote_size
        };
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: if rec.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if rec.is_dir { 0o755 } else { 0o644 },
            nlink: if rec.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn child_path(&self, parent_ino: u64, name: &OsStr) -> Option<String> {
        let parent = self.inodes.path_of(parent_ino)?;
        let name_str = name.to_str()?;
        let joined = if parent.is_empty() {
            name_str.to_string()
        } else {
            format!("{parent}/{name_str}")
        };
        sanitize_and_validate(&joined).ok()
    }

    fn ensure_hydrated(&self, norm_path: &str) -> Result<PathBuf, i32> {
        let res = hydrate_file(
            self.remote.as_ref(),
            self.db.as_ref(),
            self.locks.as_ref(),
            &self.cache_dir,
            norm_path,
            FetchContext::UserExplicit,
            self.min_free_bytes,
            Self::now_sec(),
            available_disk_bytes,
        );
        match res {
            Ok(h) => {
                if !h.already_hydrated {
                    let _ = self.hydrated_tx.send(norm_path.to_string());
                }
                Ok(h.cache_path)
            }
            Err(e) => {
                warn!(path = %norm_path, error = %e, "on-demand hydrate failed");
                Err(libc::EIO)
            }
        }
    }
}

impl<R: RemoteStorage + 'static> Filesystem for ShamFuseFs<R> {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(norm_path) = self.child_path(parent, name) else {
            reply.error(libc::ENOENT);
            return;
        };
        match self.db.get(&norm_path) {
            Ok(Some(rec)) => {
                let ino = self.inodes.get_or_assign(&norm_path);
                reply.entry(&TTL, &self.attr_from_record(ino, &rec), 0);
            }
            Ok(None) => reply.error(libc::ENOENT),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyAttr) {
        if ino == ROOT_INO {
            reply.attr(&TTL, &self.root_attr());
            return;
        }
        let Some(norm_path) = self.inodes.path_of(ino) else {
            reply.error(libc::ENOENT);
            return;
        };
        match self.db.get(&norm_path) {
            Ok(Some(rec)) => reply.attr(&TTL, &self.attr_from_record(ino, &rec)),
            Ok(None) => reply.error(libc::ENOENT),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Some(dir_path) = self.inodes.path_of(ino) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Ok(children) = self.db.list_direct_children(&dir_path) else {
            reply.error(libc::EIO);
            return;
        };

        let parent_ino = if dir_path.is_empty() {
            ROOT_INO
        } else if let Some((parent, _)) = dir_path.rsplit_once('/') {
            self.inodes.get_or_assign(parent)
        } else {
            ROOT_INO
        };

        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ino, FileType::Directory, ".".into()),
            (parent_ino, FileType::Directory, "..".into()),
        ];

        for rec in children {
            let child_ino = self.inodes.get_or_assign(&rec.norm_path);
            let name = rec
                .norm_path
                .rsplit('/')
                .next()
                .unwrap_or(&rec.norm_path)
                .to_string();
            let ft = if rec.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            entries.push((child_ino, ft, name));
        }

        for (i, (e_ino, ft, name)) in entries.into_iter().enumerate().skip(offset.max(0) as usize) {
            if reply.add(e_ino, (i + 1) as i64, ft, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let Some(norm_path) = self.inodes.path_of(ino) else {
            reply.error(libc::ENOENT);
            return;
        };
        let cache_path = match self.ensure_hydrated(&norm_path) {
            Ok(p) => p,
            Err(code) => {
                reply.error(code);
                return;
            }
        };
        let trunc = (flags & libc::O_TRUNC) != 0;
        if trunc {
            match OpenOptions::new().write(true).truncate(true).open(&cache_path) {
                Ok(f) => {
                    let _ = f.sync_all();
                }
                Err(_) => {
                    reply.error(libc::EIO);
                    return;
                }
            }
            let _ = self.db.set_state(&norm_path, FileState::Dirty);
            self.locks.set_state(&norm_path, FileState::Dirty);
        }

        self.locks.inc_reader(&norm_path);
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.insert(
            fh,
            OpenHandle {
                norm_path,
                cache_path,
                modified: trunc,
            },
        );
        reply.opened(fh, 0);
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(norm_path) = self.child_path(parent, name) else {
            reply.error(libc::EINVAL);
            return;
        };
        if std::fs::create_dir_all(&self.cache_dir).is_err() {
            reply.error(libc::EIO);
            return;
        }
        let cache_uuid = Uuid::new_v4().to_string();
        let cache_path = self.cache_dir.join(&cache_uuid);
        if File::create(&cache_path).is_err() {
            reply.error(libc::EIO);
            return;
        }

        let now = Self::now_sec();
        let rec = FileRecord {
            norm_path: norm_path.clone(),
            is_dir: false,
            cache_uuid: Some(cache_uuid),
            state: FileState::Dirty,
            is_pinned: false,
            remote_size: 0,
            remote_mtime: 0,
            last_accessed_at: now,
        };
        if self.db.upsert(&rec).is_err() {
            let _ = std::fs::remove_file(&cache_path);
            reply.error(libc::EIO);
            return;
        }
        self.locks.set_state(&norm_path, FileState::Dirty);
        self.locks.inc_reader(&norm_path);

        let ino = self.inodes.get_or_assign(&norm_path);
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.insert(
            fh,
            OpenHandle {
                norm_path,
                cache_path,
                modified: true,
            },
        );
        reply.created(&TTL, &self.attr_from_record(ino, &rec), 0, fh, 0);
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let Some(handle) = self.handles.get(&fh) else {
            reply.error(libc::EBADF);
            return;
        };
        let Ok(file) = File::open(&handle.cache_path) else {
            reply.error(libc::EIO);
            return;
        };
        let mut buf = vec![0u8; size as usize];
        match file.read_at(&mut buf, offset as u64) {
            Ok(n) => reply.data(&buf[..n]),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let Some(mut handle) = self.handles.get_mut(&fh) else {
            reply.error(libc::EBADF);
            return;
        };
        let Ok(file) = OpenOptions::new().write(true).open(&handle.cache_path) else {
            reply.error(libc::EIO);
            return;
        };
        match file.write_at(data, offset as u64) {
            Ok(written) => {
                handle.modified = true;
                let norm_path = handle.norm_path.clone();
                drop(handle);
                let _ = self.db.set_state(&norm_path, FileState::Dirty);
                self.locks.set_state(&norm_path, FileState::Dirty);
                reply.written(written as u32);
            }
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if ino == ROOT_INO {
            reply.attr(&TTL, &self.root_attr());
            return;
        }
        let Some(norm_path) = self.inodes.path_of(ino) else {
            reply.error(libc::ENOENT);
            return;
        };
        if let Some(new_size) = size {
            let cache_path = match self.ensure_hydrated(&norm_path) {
                Ok(p) => p,
                Err(code) => {
                    reply.error(code);
                    return;
                }
            };
            match OpenOptions::new().write(true).open(&cache_path) {
                Ok(f) => {
                    if f.set_len(new_size).is_err() {
                        reply.error(libc::EIO);
                        return;
                    }
                    let _ = f.sync_all();
                }
                Err(_) => {
                    reply.error(libc::EIO);
                    return;
                }
            }
            let _ = self.db.set_state(&norm_path, FileState::Dirty);
            self.locks.set_state(&norm_path, FileState::Dirty);
            let _ = self.writeback_tx.send(norm_path.clone());
        }
        match self.db.get(&norm_path) {
            Ok(Some(rec)) => reply.attr(&TTL, &self.attr_from_record(ino, &rec)),
            _ => reply.error(libc::ENOENT),
        }
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        if let Some(handle) = self.handles.get(&fh) {
            if handle.modified {
                if let Ok(f) = OpenOptions::new().read(true).open(&handle.cache_path) {
                    let _ = f.sync_all();
                }
            }
        }
        reply.ok();
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some((_, handle)) = self.handles.remove(&fh) {
            let remaining = self.locks.dec_reader(&handle.norm_path);
            if handle.modified {
                if let Ok(f) = OpenOptions::new().read(true).open(&handle.cache_path) {
                    let _ = f.sync_all();
                }
                debug!(path = %handle.norm_path, "queued modified file for writeback");
                let _ = self.writeback_tx.send(handle.norm_path.clone());
            } else if remaining == 0 {
                // PendingDehydrate だった場合はクローズ完了で安全に殻へ戻す (DB更新後にキャッシュ削除)
                if let Ok(Some(rec)) = self.db.get(&handle.norm_path) {
                    if rec.state == FileState::PendingDehydrate {
                        if self.db.clear_cache_to_placeholder(&handle.norm_path).is_ok() {
                            self.locks
                                .update_state_if_present(&handle.norm_path, FileState::Placeholder);
                            if let Some(ref uuid) = rec.cache_uuid {
                                let _ = std::fs::remove_file(self.cache_dir.join(uuid));
                            }
                        }
                    }
                }
            }
        }
        reply.ok();
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(norm_path) = self.child_path(parent, name) else {
            reply.error(libc::EINVAL);
            return;
        };
        let now = Self::now_sec();
        let rec = FileRecord {
            norm_path: norm_path.clone(),
            is_dir: true,
            cache_uuid: None,
            state: FileState::Clean,
            is_pinned: false,
            remote_size: 0,
            remote_mtime: now,
            last_accessed_at: now,
        };
        if self.db.upsert(&rec).is_err() {
            reply.error(libc::EIO);
            return;
        }
        let ino = self.inodes.get_or_assign(&norm_path);
        reply.entry(&TTL, &self.attr_from_record(ino, &rec), 0);
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(norm_path) = self.child_path(parent, name) else {
            reply.error(libc::ENOENT);
            return;
        };
        if self.locks.check_mutation_allowed(&norm_path).is_err()
            || self.locks.has_active_readers_or_holds(&norm_path)
        {
            reply.error(libc::EBUSY);
            return;
        }
        let cache_uuid = self
            .db
            .get(&norm_path)
            .ok()
            .flatten()
            .and_then(|rec| rec.cache_uuid);

        if self.remote.delete(Path::new(&norm_path)).is_err() {
            reply.error(libc::EIO);
            return;
        }
        if self.db.delete(&norm_path).is_err() {
            reply.error(libc::EIO);
            return;
        }
        self.locks.remove_prefix(&norm_path);
        self.inodes.remove_path(&norm_path);
        if let Some(uuid) = cache_uuid {
            let _ = std::fs::remove_file(self.cache_dir.join(uuid));
        }
        reply.ok();
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(norm_path) = self.child_path(parent, name) else {
            reply.error(libc::ENOENT);
            return;
        };
        // 階層ロック: 配下に Dirty / Syncing / PendingDehydrate / Hold があれば -EBUSY で完全ブロック
        if self.locks.check_mutation_allowed(&norm_path).is_err() {
            reply.error(libc::EBUSY);
            return;
        }
        if let Ok(children) = self.db.list_direct_children(&norm_path) {
            if !children.is_empty() {
                reply.error(libc::ENOTEMPTY);
                return;
            }
        }
        if self.remote.delete(Path::new(&norm_path)).is_err() {
            reply.error(libc::EIO);
            return;
        }
        if self.db.delete(&norm_path).is_err() {
            reply.error(libc::EIO);
            return;
        }
        self.locks.remove_prefix(&norm_path);
        self.inodes.remove_path(&norm_path);
        reply.ok();
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(old_path), Some(new_path)) =
            (self.child_path(parent, name), self.child_path(newparent, newname))
        else {
            reply.error(libc::EINVAL);
            return;
        };
        if self.locks.check_mutation_allowed(&old_path).is_err()
            || self.locks.check_mutation_allowed(&new_path).is_err()
        {
            reply.error(libc::EBUSY);
            return;
        }
        if self
            .remote
            .rename_atomic(Path::new(&old_path), Path::new(&new_path))
            .is_err()
        {
            reply.error(libc::EIO);
            return;
        }
        if self.db.rename_prefix(&old_path, &new_path).is_err() {
            reply.error(libc::EIO);
            return;
        }
        self.locks.rename_prefix(&old_path, &new_path);
        self.inodes.rename_prefix(&old_path, &new_path);
        // オープン中のハンドルが指すパスも追従更新
        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", new_path.trim_end_matches('/'));
        for mut h in self.handles.iter_mut() {
            if h.norm_path == old_path {
                h.norm_path = new_path.clone();
            } else if let Some(rest) = h.norm_path.strip_prefix(&old_prefix) {
                h.norm_path = format!("{new_prefix}{rest}");
            }
        }
        reply.ok();
    }
}
