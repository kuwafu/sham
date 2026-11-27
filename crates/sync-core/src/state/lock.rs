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

    /// `open_readers` / `hold_count` / `is_pinned` を維持したまま `state` を原子的に更新する
    pub fn set_state(&self, norm_path: &str, state: FileState) {
        self.entries
            .entry(norm_path.to_string())
            .or_default()
            .state = state;
    }

    /// 既存エントリが存在する場合のみ `state` を原子的に更新する
    pub fn update_state_if_present(&self, norm_path: &str, state: FileState) {
        if let Some(mut e) = self.entries.get_mut(norm_path) {
            e.state = state;
        }
    }

    /// `open_readers` / `hold_count` / `state` を維持したまま `is_pinned` を原子的に更新する
    pub fn set_pin(&self, norm_path: &str, is_pinned: bool) {
        self.entries
            .entry(norm_path.to_string())
            .or_default()
            .is_pinned = is_pinned;
    }

    /// `open_readers` / `hold_count` を維持したまま `state` と `is_pinned` を原子的に更新する
    pub fn set_state_and_pin(&self, norm_path: &str, state: FileState, is_pinned: bool) {
        let mut e = self.entries.entry(norm_path.to_string()).or_default();
        e.state = state;
        e.is_pinned = is_pinned;
    }

    pub fn get(&self, norm_path: &str) -> Option<EntryRuntimeState> {
        self.entries.get(norm_path).map(|v| v.clone())
    }

    /// 対象または配下にオープン中リーダー・Holdが存在するか判定する
    pub fn has_active_readers_or_holds(&self, norm_target: &str) -> bool {
        let prefix = format!("{}/", norm_target.trim_end_matches('/'));
        for item in self.entries.iter() {
            let key = item.key();
            if key == norm_target || key.starts_with(&prefix) {
                let val = item.value();
                if val.open_readers > 0 || val.hold_count > 0 {
                    return true;
                }
            }
        }
        false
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
            // open_readers > 0 / hold_count > 0 / Dirty / Syncing は削除から保護
            self.entries.remove_if(&k, |_, v| {
                v.open_readers == 0
                    && v.hold_count == 0
                    && !matches!(v.state, FileState::Dirty | FileState::Syncing)
            });
        }
    }

    pub fn rename_prefix(&self, old_path: &str, new_path: &str) {
        if old_path == new_path {
            return;
        }
        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", new_path.trim_end_matches('/'));
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.key() == old_path || e.key().starts_with(&old_prefix))
            .map(|e| e.key().clone())
            .collect();
        for k in keys {
            let updated = if k == old_path {
                new_path.to_string()
            } else if let Some(rest) = k.strip_prefix(&old_prefix) {
                format!("{new_prefix}{rest}")
            } else {
                continue;
            };
            if let Some((_, v)) = self.entries.remove(&k) {
                self.entries.insert(updated, v);
            }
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

    #[test]
    fn atomic_updates_preserve_counters_and_remove_prefix_protects_active_entries() {
        let mgr = PathLockManager::new();
        mgr.inc_reader("dir/open.md");
        mgr.acquire_hold("dir/held.md");
        mgr.set_state("dir/dirty.md", FileState::Dirty);
        mgr.set_state("dir/syncing.md", FileState::Syncing);
        mgr.set_state("dir/clean.md", FileState::Clean);

        // set_state / set_pin / set_state_and_pin が open_readers / hold_count を消さないこと
        mgr.set_state("dir/open.md", FileState::Clean);
        mgr.set_pin("dir/open.md", true);
        let open_rt = mgr.get("dir/open.md").unwrap();
        assert_eq!(open_rt.state, FileState::Clean);
        assert!(open_rt.is_pinned);
        assert_eq!(open_rt.open_readers, 1);

        mgr.set_state_and_pin("dir/held.md", FileState::Clean, true);
        let held_rt = mgr.get("dir/held.md").unwrap();
        assert_eq!(held_rt.hold_count, 1);
        assert!(held_rt.is_pinned);

        // remove_prefix は clean のみ消し、open / held / dirty / syncing は保護すること
        mgr.remove_prefix("dir");
        assert!(mgr.get("dir/clean.md").is_none());
        assert!(mgr.get("dir/open.md").is_some());
        assert!(mgr.get("dir/held.md").is_some());
        assert!(mgr.get("dir/dirty.md").is_some());
        assert!(mgr.get("dir/syncing.md").is_some());
    }
}
