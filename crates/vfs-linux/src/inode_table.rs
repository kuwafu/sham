use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};

pub const ROOT_INO: u64 = 1;

/// REM-03: FUSE inode 番号は起動中メモリでのみ動的採番（SQLite 永続化を完全廃止）
#[derive(Debug)]
pub struct InodeTable {
    next_ino: AtomicU64,
    ino_to_path: DashMap<u64, String>,
    path_to_ino: DashMap<String, u64>,
}

impl Default for InodeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl InodeTable {
    pub fn new() -> Self {
        let ino_to_path = DashMap::new();
        let path_to_ino = DashMap::new();
        ino_to_path.insert(ROOT_INO, String::new());
        path_to_ino.insert(String::new(), ROOT_INO);
        Self {
            next_ino: AtomicU64::new(ROOT_INO + 1),
            ino_to_path,
            path_to_ino,
        }
    }

    pub fn get_or_assign(&self, norm_path: &str) -> u64 {
        if let Some(existing) = self.path_to_ino.get(norm_path) {
            return *existing;
        }
        *self
            .path_to_ino
            .entry(norm_path.to_string())
            .or_insert_with(|| {
                let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
                self.ino_to_path.insert(ino, norm_path.to_string());
                ino
            })
    }

    pub fn path_of(&self, ino: u64) -> Option<String> {
        self.ino_to_path.get(&ino).map(|v| v.clone())
    }

    pub fn remove_path(&self, norm_path: &str) {
        if let Some((_, ino)) = self.path_to_ino.remove(norm_path) {
            self.ino_to_path.remove(&ino);
        }
    }

    pub fn rename_prefix(&self, old_path: &str, new_path: &str) {
        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", new_path.trim_end_matches('/'));
        let affected: Vec<(String, u64)> = self
            .path_to_ino
            .iter()
            .filter(|e| e.key() == old_path || e.key().starts_with(&old_prefix))
            .map(|e| (e.key().clone(), *e.value()))
            .collect();

        for (old_k, ino) in affected {
            self.path_to_ino.remove(&old_k);
            let new_k = if old_k == old_path {
                new_path.to_string()
            } else if let Some(rest) = old_k.strip_prefix(&old_prefix) {
                format!("{new_prefix}{rest}")
            } else {
                continue;
            };
            self.path_to_ino.insert(new_k.clone(), ino);
            self.ino_to_path.insert(ino, new_k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigns_unique_inodes_and_renames_prefix() {
        let tbl = InodeTable::new();
        assert_eq!(tbl.path_of(ROOT_INO).as_deref(), Some(""));
        let a = tbl.get_or_assign("dir/a.md");
        let b = tbl.get_or_assign("dir/b.md");
        assert_ne!(a, b);
        assert_eq!(tbl.get_or_assign("dir/a.md"), a);

        tbl.rename_prefix("dir", "archive");
        assert_eq!(tbl.path_of(a).as_deref(), Some("archive/a.md"));
        assert_eq!(tbl.path_of(b).as_deref(), Some("archive/b.md"));
    }
}
