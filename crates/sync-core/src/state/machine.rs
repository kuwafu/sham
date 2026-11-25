use crate::error::{Result, SyncError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Placeholder,
    Clean,
    Dirty,
    Syncing,
    PendingDehydrate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateEvent {
    HydrateCompleted,
    LocalModified,
    StartSync,
    SyncSucceeded,
    SyncFailedOrRollback,
    RemoteUpdatedWhileClosed { is_pinned: bool },
    RemoteUpdatedWhileOpen,
    HandleClosedAfterPending,
    LruEvict { is_pinned: bool },
}

impl FileState {
    /// 設計 v2.2 準拠のステート遷移関数
    pub fn transition(self, event: StateEvent, path: &str) -> Result<Self> {
        use FileState::*;
        use StateEvent::*;

        match (self, event) {
            (Placeholder, HydrateCompleted) => Ok(Clean),
            (Placeholder, LocalModified) | (Clean, LocalModified) => Ok(Dirty),
            (Dirty, LocalModified) => Ok(Dirty),
            (Dirty, StartSync) => Ok(Syncing),
            (Syncing, SyncSucceeded) => Ok(Clean),
            (Syncing, SyncFailedOrRollback) => Ok(Dirty),

            // サーバー側更新検知: 非Pinなら即Placeholder、Pin中ならClean維持(呼び出し側で裏再DL)
            (Clean, RemoteUpdatedWhileClosed { is_pinned: false }) => Ok(Placeholder),
            (Clean, RemoteUpdatedWhileClosed { is_pinned: true }) => Ok(Clean),
            (Clean, RemoteUpdatedWhileOpen) => Ok(PendingDehydrate),
            (PendingDehydrate, HandleClosedAfterPending) => Ok(Placeholder),

            // Dirty中はリモート更新・削除よりローカル正本を優先（状態維持）
            (Dirty, RemoteUpdatedWhileClosed { .. }) | (Dirty, RemoteUpdatedWhileOpen) => Ok(Dirty),

            // LRUパージ: Clean かつ非Pinのみ破棄可能。Pinned は絶対保護
            (Clean, LruEvict { is_pinned: false }) => Ok(Placeholder),
            (Clean, LruEvict { is_pinned: true }) => Err(SyncError::Busy(format!(
                "cannot evict pinned file: {path}"
            ))),

            _ => Err(SyncError::Busy(format!(
                "invalid state transition {self:?} -> {event:?} on {path}"
            ))),
        }
    }


    pub fn as_str(self) -> &'static str {
        match self {
            Self::Placeholder => "Placeholder",
            Self::Clean => "Clean",
            Self::Dirty => "Dirty",
            Self::Syncing => "Syncing",
            Self::PendingDehydrate => "PendingDehydrate",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "Placeholder" => Some(Self::Placeholder),
            "Clean" => Some(Self::Clean),
            "Dirty" => Some(Self::Dirty),
            "Syncing" => Some(Self::Syncing),
            "PendingDehydrate" => Some(Self::PendingDehydrate),
            _ => None,
        }
    }

    /// 親ディレクトリ削除・リネームをブロックすべき危険状態か
    pub fn blocks_parent_mutation(self) -> bool {
        matches!(self, Self::Dirty | Self::Syncing | Self::PendingDehydrate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_lifecycle_and_crash_rollback() {
        let s = FileState::Placeholder
            .transition(StateEvent::HydrateCompleted, "a.md")
            .unwrap();
        assert_eq!(s, FileState::Clean);

        let s = s.transition(StateEvent::LocalModified, "a.md").unwrap();
        assert_eq!(s, FileState::Dirty);

        let s = s.transition(StateEvent::StartSync, "a.md").unwrap();
        assert_eq!(s, FileState::Syncing);

        // ADD-03: 電源断等で Syncing が残った場合は強制 Dirty ロールバック
        let s = s.transition(StateEvent::SyncFailedOrRollback, "a.md").unwrap();
        assert_eq!(s, FileState::Dirty);
    }

    #[test]
    fn pinned_file_resists_lru_eviction() {
        let res = FileState::Clean.transition(StateEvent::LruEvict { is_pinned: true }, "lec.pdf");
        assert!(res.is_err());

        let ok = FileState::Clean
            .transition(StateEvent::LruEvict { is_pinned: false }, "tmp.pdf")
            .unwrap();
        assert_eq!(ok, FileState::Placeholder);
    }
}
