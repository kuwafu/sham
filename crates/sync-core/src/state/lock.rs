use crate::error::{Result, SyncError};
use crate::state::machine::FileState;
use dashmap::DashMap;

#[derive(Debug, Clone)]
pub struct EntryRuntimeState {
    pub state: FileState,
    pub is_pinned: bool,
    pub open_readers: u32,
    pub hold_count: u32,
}

impl Default for EntryRuntimeState {
    fn default() -> Self {
        Self {
            state: FileState::Placeholder,
            is_pinned: false,
            open_readers: 0,
            hold_count: 0,
        }
    }
}

/// DashMap ベースの並列パス状態＆親ディレクトリ階層ロックガード
#[derive(Debug, Default)]
pub struct PathLockManager {
    entries: DashMap<String, EntryRuntimeState>,
}

impl PathLockManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&self, norm_path: impl Into<String>, entry: EntryRuntimeState) {
        self.entries.insert(norm_path.into(), entry);
    }

    pub fn get(&self, norm_path: &str) -> Option<EntryRuntimeState> {
        self.entries.get(norm_path).map(|v| v.clone())
    }


    pub fn inc_reader(&self, norm_path: &str) -> u32 {
        let mut e = self.entries.entry(norm_path.to_string()).or_default();
        e.open_readers = e.open_readers.saturating_add(1);
        e.open_readers
    }

    pub fn dec_reader(&self, norm_path: &str) -> u32 {
        if let Some(mut e) = self.entries.get_mut(norm_path) {
            e.open_readers = e.open_readers.saturating_sub(1);
            return e.open_readers;
        }
        0
    }

    pub fn acquire_hold(&self, norm_path: &str) {
        self.entries
            .entry(norm_path.to_string())
            .or_default()
            .hold_count += 1;
    }

    pub fn release_hold(&self, norm_path: &str) {
        if let Some(mut e) = self.entries.get_mut(norm_path) {
            e.hold_count = e.hold_count.saturating_sub(1);
        }
    }

    /// 単体ファイルまたは親ディレクトリに対する削除・リネーム可否チェック (v2.2 階層ガード)
    /// 対象自身、または配下プレフィックス一致に Dirty / Syncing / PendingDehydrate / Hold が
    /// 1つでも存在すれば Busy (-EBUSY / IN_USE) で完全ブロックする。
    pub fn check_mutation_allowed(&self, norm_target: &str) -> Result<()> {
        let prefix = format!("{}/", norm_target.trim_end_matches('/'));

        for item in self.entries.iter() {
            let key = item.key();
            let val = item.value();
            let is_target_or_child = key == norm_target || key.starts_with(&prefix);
            if !is_target_or_child {
                continue;
            }
            if val.state.blocks_parent_mutation() || val.hold_count > 0 {
                return Err(SyncError::Busy(format!(
                    "blocked mutation on '{norm_target}': descendant '{key}' is {:?} (hold={})",
                    val.state, val.hold_count
                )));
            }
        }
        Ok(())
    }

    pub fn remove_prefix(&self, norm_target: &str) {
        let prefix = format!("{}/", norm_target.trim_end_matches('/'));
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.key() == norm_target || e.key().starts_with(&prefix))
            .map(|e| e.key().clone())
            .collect();
        for k in keys {
            self.entries.remove(&k);
        }
    }

    pub fn rename_prefix(&self, old_path: &str, new_path: &str) {
        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", new_path.trim_end_matches('/'));
        let pairs: Vec<(String, EntryRuntimeState)> = self
            .entries
            .iter()
            .filter(|e| e.key() == old_path || e.key().starts_with(&old_prefix))
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        for (k, v) in pairs {
            self.entries.remove(&k);
            let updated = if k == old_path {
                new_path.to_string()
            } else if let Some(rest) = k.strip_prefix(&old_prefix) {
                format!("{new_prefix}{rest}")
            } else {
                continue;
            };
            self.entries.insert(updated, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parent_dir_rename_when_child_is_dirty_or_held() {
        let mgr = PathLockManager::new();
        mgr.upsert(
            "lectures/fall/note.md",
            EntryRuntimeState {
                state: FileState::Dirty,
                ..Default::default()
            },
        );
        mgr.upsert(
            "lectures/spring/ok.md",
            EntryRuntimeState {
                state: FileState::Clean,
                ..Default::default()
            },
        );

        // 親ディレクトリは子にDirtyがあるのでブロック
        assert!(mgr.check_mutation_allowed("lectures/fall").is_err());
        assert!(mgr.check_mutation_allowed("lectures").is_err());
        // 無関係な兄弟ディレクトリは許可
        assert!(mgr.check_mutation_allowed("lectures/spring").is_ok());

        // Hold中もブロック
        mgr.acquire_hold("lectures/spring/ok.md");
        assert!(mgr.check_mutation_allowed("lectures/spring").is_err());
        mgr.release_hold("lectures/spring/ok.md");
        assert!(mgr.check_mutation_allowed("lectures/spring").is_ok());
    }

    #[test]
    fn avoids_false_prefix_match_on_similar_dir_names() {
        let mgr = PathLockManager::new();
        mgr.upsert(
            "doc2/secret.md",
            EntryRuntimeState {
                state: FileState::Syncing,
                ..Default::default()
            },
        );
        // "doc" は "doc2/..." の親ではないので許可されるべき
        assert!(mgr.check_mutation_allowed("doc").is_ok());
    }
}
