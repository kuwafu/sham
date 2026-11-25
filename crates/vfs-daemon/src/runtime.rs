use crate::notify::send_alert;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sync_core::config::Config;
use sync_core::db::recovery::{nuke_and_rebuild, rollback_syncing_on_startup};
use sync_core::db::repo::StateDb;
use sync_core::error::{Result, SyncError};
use sync_core::guard::filename::sanitize_and_validate;
use sync_core::guard::ignore::IgnoreMatcher;
use sync_core::pipeline::hydrate::{available_disk_bytes, hydrate_file};
use sync_core::pipeline::purge::gc_orphan_remote_tmps;
use sync_core::pipeline::reconcile::{reconcile, ReconcileOptions, ReconcileReport};
use sync_core::pipeline::writeback::{writeback_file, WritebackOutcome};
use sync_core::state::lock::PathLockManager;
use sync_core::state::machine::FileState;
use sync_core::{FetchContext, RemoteStorage};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;
use tracing::{error, info, warn};

#[derive(Debug, Serialize)]
pub struct StatusSnapshot {
    pub total_entries: usize,
    pub dirty_count: usize,
    pub syncing_count: usize,
    pub pinned_count: usize,
    pub circuit_breaker_tripped: bool,
}

#[derive(Debug, Serialize)]
pub struct ReconcileSummary {
    pub added: usize,
    pub updated_dehydrated: usize,
    pub updated_pending: usize,
    pub pinned_rehydrated: usize,
    pub deleted: usize,
    pub skipped_quiet: usize,
    pub quarantined: usize,
}

pub struct DaemonRuntime<R: RemoteStorage + 'static> {
    pub config: Config,
    pub remote: Arc<R>,
    pub db: Arc<StateDb>,
    pub locks: Arc<PathLockManager>,
    pub ignore: IgnoreMatcher,
    breaker_tripped: AtomicBool,
}

impl<R: RemoteStorage + 'static> DaemonRuntime<R> {
    pub fn new(config: Config, remote: Arc<R>, db: Arc<StateDb>, locks: Arc<PathLockManager>) -> Self {
        Self {
            config,
            remote,
            db,
            locks,
            ignore: IgnoreMatcher::default(),
            breaker_tripped: AtomicBool::new(false),
        }
    }

    pub fn now_sec() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    pub fn min_free_bytes(&self) -> u64 {
        self.config.local.min_free_gb.saturating_mul(1024 * 1024 * 1024)
    }

    pub fn startup_recover(&self) -> Result<Vec<String>> {
        let rolled = rollback_syncing_on_startup(&self.db)?;
        if !rolled.is_empty() {
            warn!(count = rolled.len(), "rolled back stuck Syncing entries to Dirty");
        }
        Ok(rolled)
    }

    pub fn status(&self) -> Result<StatusSnapshot> {
        let all = self.db.list_all()?;
        let dirty_count = all.iter().filter(|r| r.state == FileState::Dirty).count();
        let syncing_count = all.iter().filter(|r| r.state == FileState::Syncing).count();
        let pinned_count = all.iter().filter(|r| r.is_pinned).count();
        Ok(StatusSnapshot {
            total_entries: all.len(),
            dirty_count,
            syncing_count,
            pinned_count,
            circuit_breaker_tripped: self.breaker_tripped.load(Ordering::Relaxed),
        })
    }

    pub fn run_reconcile(&self, dry_run: bool, approve_delete: bool) -> Result<ReconcileSummary> {
        let opts = ReconcileOptions {
            sentinel_file: self.config.remote.sentinel_file.clone(),
            quiet_period_sec: self.config.sync.quiet_period_sec,
            delete_breaker_min_count: self.config.sync.delete_breaker_min_count,
            delete_breaker_ratio: self.config.sync.delete_breaker_ratio,
            dry_run,
            approve_delete,
        };
        let now = Self::now_sec();
        let res = reconcile(
            self.remote.as_ref(),
            self.db.as_ref(),
            self.locks.as_ref(),
            &self.config.local.cache_dir,
            &self.ignore,
            &opts,
            now,
        );

        let report: ReconcileReport = match res {
            Ok(r) => {
                self.breaker_tripped.store(false, Ordering::Relaxed);
                r
            }
            Err(SyncError::CircuitBreakerTripped { count, ratio }) => {
                self.breaker_tripped.store(true, Ordering::Relaxed);
                send_alert(
                    "SHAM: 大量削除ブレーカー発動",
                    &format!("{count}件 ({:.1}%) の削除を検知し停止しました。shamctl approve-delete で承認してください。", ratio * 100.0),
                );
                return Err(SyncError::CircuitBreakerTripped { count, ratio });
            }
            Err(SyncError::SentinelMissing) => {
                send_alert("SHAM: 共有ルート異常", "センチネル未検出のため同期を中断しました。");
                return Err(SyncError::SentinelMissing);
            }
            Err(e) => return Err(e),
        };

        // Pin対象で未実体化/サーバー更新されたものを裏で自動再DL
        let mut rehydrated = 0usize;
        if !dry_run {
            for p in &report.pinned_needs_rehydrate {
                if hydrate_file(
                    self.remote.as_ref(),
                    self.db.as_ref(),
                    self.locks.as_ref(),
                    &self.config.local.cache_dir,
                    p,
                    FetchContext::UserExplicit,
                    self.min_free_bytes(),
                    now,
                    available_disk_bytes,
                )
                .is_ok()
                {
                    rehydrated += 1;
                }
            }
            let _ = gc_orphan_remote_tmps(
                self.remote.as_ref(),
                now,
                self.config.sync.orphan_tmp_gc_sec,
            );
        }

        Ok(ReconcileSummary {
            added: report.added.len(),
            updated_dehydrated: report.updated_dehydrated.len(),
            updated_pending: report.updated_pending_dehydrate.len(),
            pinned_rehydrated: rehydrated,
            deleted: report.deleted.len(),
            skipped_quiet: report.skipped_quiet.len(),
            quarantined: report.quarantined_invalid.len() + report.quarantined_case_collision.len(),
        })
    }

    pub fn set_pin(&self, raw_path: &str, pinned: bool) -> Result<()> {
        let norm = sanitize_and_validate(raw_path)
            .map_err(|e| SyncError::Config(format!("invalid path: {e:?}")))?;
        self.db.set_pin(&norm, pinned)?;
        let mut rt = self.locks.get(&norm).unwrap_or_default();
        rt.is_pinned = pinned;
        self.locks.upsert(norm.clone(), rt);
        if pinned {
            let _ = hydrate_file(
                self.remote.as_ref(),
                self.db.as_ref(),
                self.locks.as_ref(),
                &self.config.local.cache_dir,
                &norm,
                FetchContext::UserExplicit,
                self.min_free_bytes(),
                Self::now_sec(),
                available_disk_bytes,
            )?;
        }
        Ok(())
    }

    pub fn hydrate_now(&self, raw_path: &str) -> Result<u64> {
        let norm = sanitize_and_validate(raw_path)
            .map_err(|e| SyncError::Config(format!("invalid path: {e:?}")))?;
        let res = hydrate_file(
            self.remote.as_ref(),
            self.db.as_ref(),
            self.locks.as_ref(),
            &self.config.local.cache_dir,
            &norm,
            FetchContext::UserExplicit,
            self.min_free_bytes(),
            Self::now_sec(),
            available_disk_bytes,
        )?;
        Ok(res.size)
    }

    pub fn dehydrate_now(&self, raw_path: &str) -> Result<()> {
        let norm = sanitize_and_validate(raw_path)
            .map_err(|e| SyncError::Config(format!("invalid path: {e:?}")))?;
        let Some(rec) = self.db.get(&norm)? else {
            return Err(SyncError::Config(format!("not found: {norm}")));
        };
        if rec.state != FileState::Clean {
            return Err(SyncError::Busy(format!("cannot dehydrate non-clean file: {norm}")));
        }
        if let Some(rt) = self.locks.get(&norm) {
            if rt.open_readers > 0 || rt.hold_count > 0 {
                self.db.set_state(&norm, FileState::PendingDehydrate)?;
                return Ok(());
            }
        }
        if let Some(ref uuid) = rec.cache_uuid {
            let _ = std::fs::remove_file(self.config.local.cache_dir.join(uuid));
        }
        self.db.clear_cache_to_placeholder(&norm)?;
        if let Some(mut rt) = self.locks.get(&norm) {
            rt.state = FileState::Placeholder;
            self.locks.upsert(norm, rt);
        }
        Ok(())
    }

    pub fn hold_path(&self, raw_path: &str, release: bool) -> Result<()> {
        let norm = sanitize_and_validate(raw_path)
            .map_err(|e| SyncError::Config(format!("invalid path: {e:?}")))?;
        if release {
            self.locks.release_hold(&norm);
        } else {
            self.locks.acquire_hold(&norm);
        }
        Ok(())
    }

    pub fn nuke_rebuild_salvage(&self) -> Result<usize> {
        let salvage_dir = self
            .config
            .local
            .cache_dir
            .join(format!("salvage_{}", Self::now_sec()));
        let (_fresh, report) = nuke_and_rebuild(
            &self.config.local.db_path,
            &self.config.local.cache_dir,
            &salvage_dir,
        )?;
        Ok(report.salvaged_files.len())
    }

    /// 書き込みデバウンスワーカー: 最終変更から writeback_debounce_ms 経過後に 2段階Write-back 実行
    pub async fn run_writeback_worker(self: Arc<Self>, mut rx: UnboundedReceiver<String>) {
        let debounce = Duration::from_millis(self.config.sync.writeback_debounce_ms);
        let mut pending: HashMap<String, Instant> = HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_millis(250));

        loop {
            tokio::select! {
                maybe_path = rx.recv() => {
                    match maybe_path {
                        Some(p) => {
                            pending.insert(p, Instant::now() + debounce);
                        }
                        None => break,
                    }
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    let ready: Vec<String> = pending
                        .iter()
                        .filter(|(_, due)| now >= **due)
                        .map(|(p, _)| p.clone())
                        .collect();

                    for path in ready {
                        pending.remove(&path);
                        let stamp = Self::now_sec().to_string();
                        let rt = Arc::clone(&self);
                        let p_clone = path.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            writeback_file(
                                rt.remote.as_ref(),
                                rt.db.as_ref(),
                                rt.locks.as_ref(),
                                &rt.config.local.cache_dir,
                                &p_clone,
                                &stamp,
                            )
                        })
                        .await;

                        match res {
                            Ok(Ok(WritebackOutcome::Synced { norm_path, .. })) => {
                                info!(path = %norm_path, "writeback synced");
                            }
                            Ok(Ok(WritebackOutcome::Conflicted { norm_path, conflict_path })) => {
                                send_alert(
                                    "SHAM: 競合検知 (.conflict 退避)",
                                    &format!("{norm_path} -> {conflict_path}"),
                                );
                            }
                            Ok(Ok(WritebackOutcome::SkippedNotDirty)) => {}
                            Ok(Err(e)) => {
                                error!(path = %path, error = %e, "writeback failed");
                            }
                            Err(e) => {
                                error!(path = %path, error = %e, "writeback task panicked");
                            }
                        }
                    }
                }
            }
        }
    }
}
