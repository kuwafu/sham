use crate::{RemoteEntry, RemoteStorage};
use smb2::{Error as SmbError, ErrorKind, FileInfo, RenameOptions, SmbClient, Tree};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};
use sync_core::error::{Result, SyncError};
use sync_core::guard::ignore::EntryKind;
use sync_core::FileMeta;
use tokio::runtime::Builder as RtBuilder;
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, warn};

const STREAM_CHUNK_BYTES: usize = 256 * 1024;
const SHARING_RETRY_MS: [u64; 3] = [100, 300, 1000];
const UPLOAD_TIMEOUT_MIN_SECS: u64 = 60;
const UPLOAD_TIMEOUT_MAX_SECS: u64 = 6 * 3600;
/// 最低想定帯域 (512 KiB/s) 基準でファイルサイズ比例のアップロードタイムアウトを算出
const UPLOAD_BYTES_PER_SEC_FLOOR: u64 = 512 * 1024;

fn upload_timeout_for_size(base_timeout: Duration, file_size: u64) -> Duration {
    let base_secs = base_timeout.as_secs().max(UPLOAD_TIMEOUT_MIN_SECS);
    let extra_secs = file_size / UPLOAD_BYTES_PER_SEC_FLOOR;
    let total_secs = base_secs
        .saturating_add(extra_secs)
        .min(UPLOAD_TIMEOUT_MAX_SECS);
    Duration::from_secs(total_secs)
}

#[derive(Debug, Clone)]
pub struct SmbRemoteConfig {
    pub host: String,
    pub port: u16,
    pub share: String,
    pub username: String,
    pub password: String,
    pub op_timeout: Duration,
}

struct SmbSession {
    client: SmbClient,
    tree: Tree,
}

enum SmbOp {
    Stat {
        rel_path: PathBuf,
        reply: SyncSender<Result<Option<FileMeta>>>,
    },
    ListRecursive {
        reply: SyncSender<Result<Vec<RemoteEntry>>>,
    },
    DownloadTo {
        rel_path: PathBuf,
        dest: PathBuf,
        reply: SyncSender<Result<FileMeta>>,
    },
    UploadTmp {
        src: PathBuf,
        tmp_rel_path: PathBuf,
        reply: SyncSender<Result<()>>,
    },
    RenameAtomic {
        from_rel: PathBuf,
        to_rel: PathBuf,
        reply: SyncSender<Result<FileMeta>>,
    },
    Delete {
        rel_path: PathBuf,
        reply: SyncSender<Result<()>>,
    },
}

/// ユーザー空間 SMB2/3 クライアント実装 (ADD-04: 専用OSスレッドへ完全隔離)
pub struct SmbRemote {
    tx: tokio_mpsc::UnboundedSender<SmbOp>,
}

impl SmbRemote {
    pub fn new(cfg: SmbRemoteConfig) -> Result<Self> {
        let (tx, rx) = tokio_mpsc::unbounded_channel();
        thread::Builder::new()
            .name("sham-smb-worker".into())
            .spawn(move || smb_worker_main(cfg, rx))
            .map_err(SyncError::Io)?;
        Ok(Self { tx })
    }

    fn call<T>(&self, build: impl FnOnce(SyncSender<Result<T>>) -> SmbOp) -> Result<T> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(build(reply_tx))
            .map_err(|_| SyncError::Offline("smb worker thread stopped".into()))?;
        reply_rx
            .recv()
            .map_err(|_| SyncError::Offline("smb worker dropped reply channel".into()))?
    }
}

fn to_smb_path(rel: &Path) -> String {
    rel.to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string()
}

fn filetime_to_unix(ft: Option<std::time::SystemTime>) -> i64 {
    ft.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn meta_from_info(info: &FileInfo) -> FileMeta {
    FileMeta {
        size: if info.is_directory { 0 } else { info.size },
        mtime_sec: filetime_to_unix(info.modified.to_system_time()),
        is_dir: info.is_directory,
    }
}

fn is_disconnect_err(err: &SmbError) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionLost
            | ErrorKind::TimedOut
            | ErrorKind::SessionExpired
            | ErrorKind::Cancelled
    )
}

fn map_smb_err(err: SmbError, ctx: &str) -> SyncError {
    if is_disconnect_err(&err) {
        return SyncError::Offline(format!("smb {ctx}: {err}"));
    }
    match err.kind() {
        ErrorKind::SharingViolation => {
            SyncError::Conflict(format!("smb sharing violation on {ctx}: {err}"))
        }
        ErrorKind::DiskFull => SyncError::DiskFull,
        _ => SyncError::Io(std::io::Error::other(format!("smb {ctx}: {err}"))),
    }
}

async fn ensure_session<'a>(
    cfg: &SmbRemoteConfig,
    slot: &'a mut Option<SmbSession>,
) -> std::result::Result<&'a mut SmbSession, SmbError> {
    if slot.is_none() {
        let addr = format!("{}:{}", cfg.host, cfg.port);
        let timeout = cfg.op_timeout;
        let mut client = tokio::time::timeout(
            timeout,
            smb2::connect(&addr, &cfg.username, &cfg.password),
        )
        .await
        .map_err(|_| SmbError::Timeout)??;
        let tree = tokio::time::timeout(timeout, client.connect_share(&cfg.share))
            .await
            .map_err(|_| SmbError::Timeout)??;
        debug!(addr = %addr, share = %cfg.share, "connected SMB2/3 share");
        *slot = Some(SmbSession { client, tree });
    }
    Ok(slot.as_mut().expect("session initialized"))
}

async fn ensure_parent_dirs(
    sess: &mut SmbSession,
    rel: &Path,
    timeout: Duration,
) -> std::result::Result<(), SmbError> {
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    let mut cur = PathBuf::new();
    for comp in parent.components() {
        cur.push(comp);
        let smb_dir = to_smb_path(&cur);
        if smb_dir.is_empty() {
            continue;
        }
        // 既に存在するディレクトリには不要な CREATE を投げない
        match tokio::time::timeout(timeout, sess.client.stat(&mut sess.tree, &smb_dir))
            .await
            .map_err(|_| SmbError::Timeout)?
        {
            Ok(info) if info.is_directory => continue,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let res = tokio::time::timeout(
            timeout,
            sess.client.create_directory(&sess.tree, &smb_dir),
        )
        .await
        .map_err(|_| SmbError::Timeout)?;
        match res {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn op_stat(
    cfg: &SmbRemoteConfig,
    slot: &mut Option<SmbSession>,
    rel_path: &Path,
) -> Result<Option<FileMeta>> {
    let smb_path = to_smb_path(rel_path);
    let sess = match ensure_session(cfg, slot).await {
        Ok(s) => s,
        Err(e) => return Err(map_smb_err(e, "connect")),
    };
    let res = tokio::time::timeout(cfg.op_timeout, sess.client.stat(&mut sess.tree, &smb_path))
        .await
        .map_err(|_| SmbError::Timeout);
    match res {
        Ok(Ok(info)) if info.is_link() => Err(SyncError::Conflict(format!(
            "refusing symlink on remote: {smb_path}"
        ))),
        Ok(Ok(info)) => Ok(Some(meta_from_info(&info))),
        Ok(Err(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(Err(e)) => {
            if is_disconnect_err(&e) {
                *slot = None;
            }
            Err(map_smb_err(e, "stat"))
        }
        Err(e) => {
            *slot = None;
            Err(map_smb_err(e, "stat"))
        }
    }
}

async fn op_list_recursive(
    cfg: &SmbRemoteConfig,
    slot: &mut Option<SmbSession>,
) -> Result<Vec<RemoteEntry>> {
    let sess = match ensure_session(cfg, slot).await {
        Ok(s) => s,
        Err(e) => return Err(map_smb_err(e, "connect")),
    };

    let mut stack = vec![String::new()];
    let mut out = Vec::new();

    while let Some(rel_dir) = stack.pop() {
        let smb_dir = to_smb_path(Path::new(&rel_dir));
        let res = tokio::time::timeout(
            cfg.op_timeout,
            sess.client.list_directory(&mut sess.tree, &smb_dir),
        )
        .await
        .map_err(|_| SmbError::Timeout);

        let entries = match res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                if is_disconnect_err(&e) {
                    *slot = None;
                }
                return Err(map_smb_err(e, "list_directory"));
            }
            Err(e) => {
                *slot = None;
                return Err(map_smb_err(e, "list_directory"));
            }
        };

        for e in entries {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let child_rel = if rel_dir.is_empty() {
                e.name.clone()
            } else {
                format!("{rel_dir}/{}", e.name)
            };
            let kind = if e.is_link() {
                EntryKind::Symlink
            } else if e.is_directory {
                EntryKind::Directory
            } else {
                EntryKind::RegularFile
            };
            let meta = FileMeta {
                size: if e.is_directory { 0 } else { e.size },
                mtime_sec: filetime_to_unix(e.modified.to_system_time()),
                is_dir: e.is_directory,
            };
            out.push(RemoteEntry {
                rel_path: PathBuf::from(&child_rel),
                kind,
                meta,
            });
            if kind == EntryKind::Directory {
                stack.push(child_rel);
            }
        }
    }
    Ok(out)
}

async fn op_download_to(
    cfg: &SmbRemoteConfig,
    slot: &mut Option<SmbSession>,
    rel_path: &Path,
    dest: &Path,
) -> Result<FileMeta> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let smb_path = to_smb_path(rel_path);
    let sess = match ensure_session(cfg, slot).await {
        Ok(s) => s,
        Err(e) => return Err(map_smb_err(e, "connect")),
    };

    let work: std::result::Result<FileMeta, SmbError> = async {
        let mut dl = tokio::time::timeout(cfg.op_timeout, sess.client.download(&sess.tree, &smb_path))
            .await
            .map_err(|_| SmbError::Timeout)??;
        let mut file = File::create(dest).map_err(SmbError::Io)?;
        loop {
            let next = tokio::time::timeout(cfg.op_timeout, dl.next_chunk())
                .await
                .map_err(|_| SmbError::Timeout)?;
            match next {
                Some(Ok(bytes)) => file.write_all(&bytes).map_err(SmbError::Io)?,
                Some(Err(e)) => return Err(e),
                None => break,
            }
        }
        file.sync_all().map_err(SmbError::Io)?;
        drop(dl);
        let info = tokio::time::timeout(cfg.op_timeout, sess.client.stat(&mut sess.tree, &smb_path))
            .await
            .map_err(|_| SmbError::Timeout)??;
        Ok(meta_from_info(&info))
    }
    .await;

    match work {
        Ok(m) => Ok(m),
        Err(e) => {
            if is_disconnect_err(&e) {
                *slot = None;
            }
            Err(map_smb_err(e, "download"))
        }
    }
}

async fn op_upload_tmp(
    cfg: &SmbRemoteConfig,
    slot: &mut Option<SmbSession>,
    src: &Path,
    tmp_rel_path: &Path,
) -> Result<()> {
    let smb_path = to_smb_path(tmp_rel_path);
    let sess = match ensure_session(cfg, slot).await {
        Ok(s) => s,
        Err(e) => return Err(map_smb_err(e, "connect")),
    };

    let work: std::result::Result<(), SmbError> = async {
        ensure_parent_dirs(sess, tmp_rel_path, cfg.op_timeout).await?;
        let file_size = std::fs::metadata(src).map_err(SmbError::Io)?.len();
        let mut file = File::open(src).map_err(SmbError::Io)?;
        let mut next_chunk = || -> Option<std::result::Result<Vec<u8>, std::io::Error>> {
            let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
            match file.read(&mut buf) {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some(Ok(buf))
                }
                Err(e) => Some(Err(e)),
            }
        };
        let upload_timeout = upload_timeout_for_size(cfg.op_timeout, file_size);
        tokio::time::timeout(
            upload_timeout,
            sess.client
                .write_file_streamed(&sess.tree, &smb_path, &mut next_chunk),
        )
        .await
        .map_err(|_| SmbError::Timeout)??;
        Ok(())
    }
    .await;

    match work {
        Ok(()) => Ok(()),
        Err(e) => {
            if is_disconnect_err(&e) {
                *slot = None;
            }
            Err(map_smb_err(e, "upload_tmp"))
        }
    }
}

async fn op_rename_atomic(
    cfg: &SmbRemoteConfig,
    slot: &mut Option<SmbSession>,
    from_rel: &Path,
    to_rel: &Path,
) -> Result<FileMeta> {
    let from_smb = to_smb_path(from_rel);
    let to_smb = to_smb_path(to_rel);
    let mut last_err = None;

    for attempt in 0..=SHARING_RETRY_MS.len() {
        let sess = match ensure_session(cfg, slot).await {
            Ok(s) => s,
            Err(e) => return Err(map_smb_err(e, "connect")),
        };

        let work: std::result::Result<FileMeta, SmbError> = async {
            ensure_parent_dirs(sess, to_rel, cfg.op_timeout).await?;
            let opts = RenameOptions::new().replace_if_exists(true);
            tokio::time::timeout(
                cfg.op_timeout,
                sess.client.rename_with(&sess.tree, &from_smb, &to_smb, opts),
            )
            .await
            .map_err(|_| SmbError::Timeout)??;
            let info = tokio::time::timeout(cfg.op_timeout, sess.client.stat(&mut sess.tree, &to_smb))
                .await
                .map_err(|_| SmbError::Timeout)??;
            Ok(meta_from_info(&info))
        }
        .await;

        match work {
            Ok(meta) => return Ok(meta),
            Err(e) if e.kind() == ErrorKind::SharingViolation && attempt < SHARING_RETRY_MS.len() => {
                let wait_ms = SHARING_RETRY_MS[attempt];
                warn!(attempt, wait_ms, error = %e, "SHARING_VIOLATION on rename; retrying");
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                last_err = Some(map_smb_err(e, "rename_atomic"));
            }
            Err(e) => {
                if is_disconnect_err(&e) {
                    *slot = None;
                }
                return Err(map_smb_err(e, "rename_atomic"));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| SyncError::Conflict("rename sharing violation".into())))
}

async fn op_delete(
    cfg: &SmbRemoteConfig,
    slot: &mut Option<SmbSession>,
    rel_path: &Path,
) -> Result<()> {
    let smb_path = to_smb_path(rel_path);
    let sess = match ensure_session(cfg, slot).await {
        Ok(s) => s,
        Err(e) => return Err(map_smb_err(e, "connect")),
    };

    let work: std::result::Result<(), SmbError> = async {
        match tokio::time::timeout(cfg.op_timeout, sess.client.stat(&mut sess.tree, &smb_path))
            .await
            .map_err(|_| SmbError::Timeout)?
        {
            Ok(info) if info.is_link() => Err(SmbError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to delete remote symlink: {smb_path}"),
            ))),
            Ok(info) if info.is_directory => {
                match tokio::time::timeout(
                    cfg.op_timeout,
                    sess.client.delete_directory(&sess.tree, &smb_path),
                )
                .await
                .map_err(|_| SmbError::Timeout)?
                {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            }
            Ok(_) => {
                match tokio::time::timeout(
                    cfg.op_timeout,
                    sess.client.delete_file(&sess.tree, &smb_path),
                )
                .await
                .map_err(|_| SmbError::Timeout)?
                {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
    .await;

    match work {
        Ok(()) => Ok(()),
        Err(e) => {
            if is_disconnect_err(&e) {
                *slot = None;
            }
            Err(map_smb_err(e, "delete"))
        }
    }
}

fn smb_worker_main(cfg: SmbRemoteConfig, mut rx: tokio_mpsc::UnboundedReceiver<SmbOp>) {
    let rt = RtBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("build smb worker tokio runtime");

    rt.block_on(async move {
        let mut session: Option<SmbSession> = None;
        while let Some(op) = rx.recv().await {
            match op {
                SmbOp::Stat { rel_path, reply } => {
                    let _ = reply.send(op_stat(&cfg, &mut session, &rel_path).await);
                }
                SmbOp::ListRecursive { reply } => {
                    let _ = reply.send(op_list_recursive(&cfg, &mut session).await);
                }
                SmbOp::DownloadTo {
                    rel_path,
                    dest,
                    reply,
                } => {
                    let _ = reply.send(op_download_to(&cfg, &mut session, &rel_path, &dest).await);
                }
                SmbOp::UploadTmp {
                    src,
                    tmp_rel_path,
                    reply,
                } => {
                    let _ = reply.send(op_upload_tmp(&cfg, &mut session, &src, &tmp_rel_path).await);
                }
                SmbOp::RenameAtomic {
                    from_rel,
                    to_rel,
                    reply,
                } => {
                    let _ = reply.send(op_rename_atomic(&cfg, &mut session, &from_rel, &to_rel).await);
                }
                SmbOp::Delete { rel_path, reply } => {
                    let _ = reply.send(op_delete(&cfg, &mut session, &rel_path).await);
                }
            }
        }
    });
}

impl RemoteStorage for SmbRemote {
    fn check_sentinel(&self, sentinel: &str) -> Result<bool> {
        Ok(self.stat(Path::new(sentinel))?.is_some())
    }

    fn stat(&self, rel_path: &Path) -> Result<Option<FileMeta>> {
        let rel_path = rel_path.to_path_buf();
        self.call(|reply| SmbOp::Stat { rel_path, reply })
    }

    fn list_recursive(&self) -> Result<Vec<RemoteEntry>> {
        self.call(|reply| SmbOp::ListRecursive { reply })
    }

    fn download_to(&self, rel_path: &Path, dest: &Path) -> Result<FileMeta> {
        let rel_path = rel_path.to_path_buf();
        let dest = dest.to_path_buf();
        self.call(|reply| SmbOp::DownloadTo {
            rel_path,
            dest,
            reply,
        })
    }

    fn upload_tmp(&self, src: &Path, tmp_rel_path: &Path) -> Result<()> {
        let src = src.to_path_buf();
        let tmp_rel_path = tmp_rel_path.to_path_buf();
        self.call(|reply| SmbOp::UploadTmp {
            src,
            tmp_rel_path,
            reply,
        })
    }

    fn rename_atomic(&self, from_rel: &Path, to_rel: &Path) -> Result<FileMeta> {
        let from_rel = from_rel.to_path_buf();
        let to_rel = to_rel.to_path_buf();
        self.call(|reply| SmbOp::RenameAtomic {
            from_rel,
            to_rel,
            reply,
        })
    }

    fn delete(&self, rel_path: &Path) -> Result<()> {
        let rel_path = rel_path.to_path_buf();
        self.call(|reply| SmbOp::Delete { rel_path, reply })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_timeout_scales_with_file_size() {
        let base = Duration::from_secs(15);
        assert_eq!(upload_timeout_for_size(base, 0), Duration::from_secs(60));
        assert_eq!(
            upload_timeout_for_size(base, 100 * 1024 * 1024),
            Duration::from_secs(60 + 200)
        );
        assert_eq!(
            upload_timeout_for_size(base, u64::MAX),
            Duration::from_secs(UPLOAD_TIMEOUT_MAX_SECS)
        );
    }
}
