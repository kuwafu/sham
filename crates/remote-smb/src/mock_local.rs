use crate::{RemoteEntry, RemoteStorage};
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use sync_core::error::{Result, SyncError};
use sync_core::guard::ignore::EntryKind;
use sync_core::FileMeta;

/// テスト・オフライン検証用: ローカル別ディレクトリを ZFS + Samba 正本に見立てるモック
#[derive(Debug, Clone)]
pub struct LocalMockRemote {
    root: PathBuf,
}

impl LocalMockRemote {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve(&self, rel: &Path) -> Result<PathBuf> {
        let mut clean = PathBuf::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(c) => clean.push(c),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(SyncError::Config(format!(
                        "unsafe relative path in mock remote: {}",
                        rel.display()
                    )));
                }
            }
        }
        Ok(self.root.join(clean))
    }

    fn meta_from_fs(md: &fs::Metadata) -> FileMeta {
        let mtime_sec = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        FileMeta {
            size: if md.is_dir() { 0 } else { md.len() },
            mtime_sec,
            is_dir: md.is_dir(),
        }
    }

    fn kind_from_ft(ft: fs::FileType) -> EntryKind {
        if ft.is_symlink() {
            EntryKind::Symlink
        } else if ft.is_file() {
            EntryKind::RegularFile
        } else if ft.is_dir() {
            EntryKind::Directory
        } else {
            EntryKind::Special
        }
    }

    fn walk_dir(&self, dir: &Path, prefix: &Path, out: &mut Vec<RemoteEntry>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = prefix.join(entry.file_name());
            // ADD-05: follow symlinks = no (symlink_metadata でリンク先を辿らない)
            let md = fs::symlink_metadata(&path)?;
            let kind = Self::kind_from_ft(md.file_type());
            let meta = Self::meta_from_fs(&md);
            out.push(RemoteEntry {
                rel_path: rel.clone(),
                kind,
                meta,
            });
            if kind == EntryKind::Directory {
                self.walk_dir(&path, &rel, out)?;
            }
        }
        Ok(())
    }
}

impl RemoteStorage for LocalMockRemote {
    fn check_sentinel(&self, sentinel: &str) -> Result<bool> {
        let p = self.resolve(Path::new(sentinel))?;
        Ok(p.is_file())
    }

    fn stat(&self, rel_path: &Path) -> Result<Option<FileMeta>> {
        let p = self.resolve(rel_path)?;
        match fs::symlink_metadata(&p) {
            Ok(md) if md.file_type().is_symlink() => Ok(None),
            Ok(md) => Ok(Some(Self::meta_from_fs(&md))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SyncError::Io(e)),
        }
    }

    fn list_recursive(&self) -> Result<Vec<RemoteEntry>> {
        let mut out = Vec::new();
        self.walk_dir(&self.root, Path::new(""), &mut out)?;
        Ok(out)
    }

    fn download_to(&self, rel_path: &Path, dest: &Path) -> Result<FileMeta> {
        let src_path = self.resolve(rel_path)?;
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // 低メモリ設計: Vec<u8> 全読込せずストリーミングコピー + fsync徹底
        let mut reader = File::open(&src_path)?;
        let mut writer = File::create(dest)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;

        let md = fs::symlink_metadata(&src_path)?;
        Ok(Self::meta_from_fs(&md))
    }

    fn upload_tmp(&self, src: &Path, tmp_rel_path: &Path) -> Result<()> {
        let dst_path = self.resolve(tmp_rel_path)?;
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut reader = File::open(src)?;
        let mut writer = File::create(&dst_path)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(())
    }

    fn rename_atomic(&self, from_rel: &Path, to_rel: &Path) -> Result<FileMeta> {
        let from_p = self.resolve(from_rel)?;
        let to_p = self.resolve(to_rel)?;
        if let Some(parent) = to_p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&from_p, &to_p)?;
        // ADD-02 ②: rename後にサーバー側で確定した mtime+size を再stat
        let md = fs::symlink_metadata(&to_p)?;
        Ok(Self::meta_from_fs(&md))
    }

    fn delete(&self, rel_path: &Path) -> Result<()> {
        let p = self.resolve(rel_path)?;
        match fs::symlink_metadata(&p) {
            Ok(md) if md.is_dir() => fs::remove_dir(&p)?,
            Ok(_) => fs::remove_file(&p)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(SyncError::Io(e)),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn sentinel_and_atomic_roundtrip() {
        let base = std::env::temp_dir().join(format!("sham_mock_{}", Uuid::new_v4()));
        let remote_root = base.join("server");
        let local_root = base.join("client");
        fs::create_dir_all(&local_root).unwrap();

        let remote = LocalMockRemote::new(&remote_root).unwrap();
        assert!(!remote.check_sentinel(".vfs_root_marker").unwrap());
        fs::write(remote_root.join(".vfs_root_marker"), b"ok").unwrap();
        assert!(remote.check_sentinel(".vfs_root_marker").unwrap());

        let local_src = local_root.join("draft.md");
        fs::write(&local_src, b"# SHAM test content").unwrap();

        remote
            .upload_tmp(&local_src, Path::new("notes/.tmp_sync_1"))
            .unwrap();
        let meta = remote
            .rename_atomic(Path::new("notes/.tmp_sync_1"), Path::new("notes/final.md"))
            .unwrap();
        assert_eq!(meta.size, 19);

        let dl_dest = local_root.join("downloaded.md");
        remote
            .download_to(Path::new("notes/final.md"), &dl_dest)
            .unwrap();
        assert_eq!(fs::read(&dl_dest).unwrap(), b"# SHAM test content");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn list_recursive_flags_symlinks_without_following() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("sham_sym_{}", Uuid::new_v4()));
        let remote_root = base.join("server");
        let outside_dir = base.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("secret.txt"), b"do not escape").unwrap();

        let remote = LocalMockRemote::new(&remote_root).unwrap();
        symlink(&outside_dir, remote_root.join("escape_link")).unwrap();

        let entries = remote.list_recursive().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, EntryKind::Symlink);
        assert!(remote.stat(Path::new("escape_link")).unwrap().is_none());

        let _ = fs::remove_dir_all(&base);
    }
}
