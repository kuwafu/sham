use crate::events::DaemonEvent;
use crate::notify::send_alert;
use remote_smb::probe::{probe_tcp, BackoffController};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant as StdInstant, SystemTime, UNIX_EPOCH};
use sync_core::config::Config;
use sync_core::db::recovery::{nuke_and_rebuild, rollback_syncing_on_startup};
use sync_core::db::repo::StateDb;
use sync_core::error::{Result, SyncError};
use sync_core::guard::filename::sanitize_and_validate;
use sync_core::guard::ignore::IgnoreMatcher;
use sync_core::pipeline::hydrate::{available_disk_bytes, hydrate_file, rehydrate_file};
use sync_core::pipeline::purge::gc_orphan_remote_tmps;
use sync_core::pipeline::reconcile::{reconcile_with_trash, ReconcileOptions, ReconcileReport};
use sync_core::pipeline::trash::gc_trash;
use sync_core::pipeline::writeback::{
    execute_pending_delete, writeback_file, PendingDeleteOutcome, WritebackOutcome,
};
use sync_core::state::lock::PathLockManager;
use sync_core::state::machine::FileState;
use sync_core::{FetchContext, RemoteStorage};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;
use tracing::{error, info, warn};

#[derive(Debug, Serialize)]
pub struct StatusSnapshot {
    pub version: String,
    pub online: bool,
    pub total_entries: usize,
    pub dirty_count: usize,
    pub syncing_count: usize,
    pub pinned_count: usize,
    pub pending_delete_count: usize,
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
    online: AtomicBool,
    auth_alerted: AtomicBool,
    backoff: Mutex<BackoffController>,
    events_tx: broadcast::Sender<DaemonEvent>,
    writeback_tx: UnboundedSender<String>,
    delete_tx: UnboundedSender<String>,
    shutdown_tx: watch::Sender<bool>,
}

impl<R: RemoteStorage + 'static> DaemonRuntime<R> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        remote: Arc<R>,
        db: Arc<StateDb>,
        locks: Arc<PathLockManager>,
        writeback_tx: UnboundedSender<String>,
        delete_tx: UnboundedSender<String>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            config,
            remote,
            db,
            locks,
            ignore: IgnoreMatcher::default(),
            breaker_tripped: AtomicBool::new(false),
            online: AtomicBool::new(true),
            auth_alerted: AtomicBool::new(false),
            backoff: Mutex::new(BackoffController::default()),
            events_tx,
            writeback_tx,
            delete_tx,
            shutdown_tx,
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

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }

    pub fn trigger_shutdown(&self) {
        info!("shutdown requested via IPC/signal");
        let _ = self.shutdown_tx.send(true);
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    pub fn emit(&self, ev: DaemonEvent) {
        let _ = self.events_tx.send(ev);
    }

    fn maybe_alert_auth_failure(&self, err: &SyncError) {
        if err.to_string().contains("STATUS_LOGON_FAILURE")
            && !self.auth_alerted.swap(true, Ordering::Relaxed)
        {
            send_alert(
                "SHAM: SMB 認証エラー",
                "STATUS_LOGON_FAILURE が発生しました。パスワード環境変数またはサーバー設定を確認してください。",
            );
        }
    }

    pub fn startup_recover(&self) -> Result<Vec<String>> {
        let rolled = rollback_syncing_on_startup(&self.db)?;
        if !rolled.is_empty() {
            warn!(count = rolled.len(), "rolled back stuck Syncing entries to Dirty");
        }
        // DB の既存状態 (Dirty / PendingDehydrate / Pin 等) を起動直後の PathLockManager へ反映
        if let Ok(all) = self.db.list_all() {
            for rec in all {
                self.locks
                    .set_state_and_pin(&rec.norm_path, rec.state, rec.is_pinned);
            }
        }
        self.requeue_all_dirty();
        self.requeue_all_pending_deletes();
        let trash_dir = self.config.local.effective_trash_dir();
        let _ = gc_trash(
            &trash_dir,
            self.config.local.trash_retention_days,
            Self::now_sec(),
        );
        Ok(rolled)
    }

    pub fn requeue_all_dirty(&self) {
        if let Ok(dirty) = self.db.list_by_state(FileState::Dirty) {
            if !dirty.is_empty() {
                info!(count = dirty.len(), "re-queueing dirty files after reconnect");
                for rec in dirty {
                    let _ = self.writeback_tx.send(rec.norm_path);
                }
            }
        }
    }

    pub fn requeue_all_pending_deletes(&self) {
        if let Ok(dels) = self.db.list_pending_deletes() {
            if !dels.is_empty() {
                info!(count = dels.len(), "re-queueing pending remote deletes");
                for rec in dels {
                    let _ = self.delete_tx.send(rec.norm_path);
                }
            }
        }
    }

    pub async fn probe_remote(&self) -> bool {
        if let Some(ref mock_root) = self.config.remote.mock_root {
            !mock_root.join(".simulate_offline").exists()
        } else {
            probe_tcp(
                &self.config.remote.host,
                self.config.remote.port,
                self.config.remote.probe_timeout_ms,
            )
            .await
        }
    }

    pub fn record_probe_result(&self, reachable: bool) -> (bool, bool) {
        let now = StdInstant::now();
        let mut backoff = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        if reachable {
            backoff.record_success();
            let was_online = self.online.swap(true, Ordering::Relaxed);
            drop(backoff);
            if !was_online {
                info!("remote connectivity restored; switching back to ONLINE");
                self.emit(DaemonEvent::Online { ts: Self::now_sec() });
                return (true, true);
            }
            (true, false)
        } else {
            let delay = backoff.record_failure(now);
            let was_online = self.online.swap(false, Ordering::Relaxed);
            drop(backoff);
            if was_online {
                warn!(backoff_sec = delay.as_secs(), "remote unreachable; switching to OFFLINE");
                self.emit(DaemonEvent::Offline {
                    backoff_sec: delay.as_secs(),
                    ts: Self::now_sec(),
                });
            }
            (false, false)
        }
    }

    pub fn is_backoff_ready(&self) -> bool {
        let backoff = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        backoff.is_ready(StdInstant::now())
    }

    pub fn status(&self) -> Result<StatusSnapshot> {
        let all = self.db.list_all()?;
        let dirty_count = all.iter().filter(|r| r.state == FileState::Dirty).count();
        let syncing_count = all.iter().filter(|r| r.state == FileState::Syncing).count();
        let pinned_count = all.iter().filter(|r| r.is_pinned).count();
        let pending_delete_count = self.db.list_pending_deletes()?.len();
        Ok(StatusSnapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            online: self.is_online(),
            total_entries: all.len(),
            dirty_count,
            syncing_count,
            pinned_count,
            pending_delete_count,
            circuit_breaker_tripped: self.breaker_tripped.load(Ordering::Relaxed),
        })
    }

    pub fn run_reconcile(&self, dry_run: bool, approve_delete: bool) -> Result<ReconcileSummary> {
        if !self.is_online() {
            return Err(SyncError::Offline("remote is currently offline".into()));
        }

        let opts = ReconcileOptions {
            sentinel_file: self.config.remote.sentinel_file.clone(),
            quiet_period_sec: self.config.sync.quiet_period_sec,
            delete_breaker_min_count: self.config.sync.delete_breaker_min_count,
            delete_breaker_ratio: self.config.sync.delete_breaker_ratio,
            dry_run,
            approve_delete,
        };
        let now = Self::now_sec();
        let trash_dir = self.config.local.effective_trash_dir();
        let res = reconcile_with_trash(
            self.remote.as_ref(),
            self.db.as_ref(),
            self.locks.as_ref(),
            &self.config.local.cache_dir,
            Some(&trash_dir),
            &self.ignore,
            &opts,
            true,
            now,
        );

        let report: ReconcileReport = match res {
            Ok(r) => {
                self.breaker_tripped.store(false, Ordering::Relaxed);
                self.auth_alerted.store(false, Ordering::Relaxed);
                r
            }
            Err(SyncError::CircuitBreakerTripped { count, ratio }) => {
                self.breaker_tripped.store(true, Ordering::Relaxed);
                self.emit(DaemonEvent::CircuitBreakerTripped {
                    count,
                    ratio,
                    ts: now,
                });
                send_alert(
                    "SHAM: 大量削除ブレーカー発動",
                    &format!(
                        "{count}件 ({:.1}%) の削除を検知し停止しました。shamctl approve-delete で承認してください。",
                        ratio * 100.0
                    ),
                );
                return Err(SyncError::CircuitBreakerTripped { count, ratio });
            }
            Err(SyncError::SentinelMissing) => {
                self.emit(DaemonEvent::SentinelMissing { ts: now });
                return Err(SyncError::SentinelMissing);
            }
            Err(e) => {
                if matches!(e, SyncError::Offline(_)) {
                    self.record_probe_result(false);
                }
                self.maybe_alert_auth_failure(&e);
                return Err(e);
            }
        };

        let mut rehydrated = 0usize;
        if !dry_run {
            let mut rehydrated_paths: Vec<String> = Vec::new();
            for p in &report.pinned_needs_rehydrate {
                if rehydrate_file(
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
                    rehydrated_paths.push(p.clone());
                    self.emit(DaemonEvent::Hydrated {
                        path: p.clone(),
                        ts: now,
                    });
                }
            }
            let _ = gc_orphan_remote_tmps(
                self.remote.as_ref(),
                now,
                self.config.sync.orphan_tmp_gc_sec,
            );
            #[cfg(windows)]
            {
                // 子ファイル→親ディレクトリの順で削除し、remove_dir_all の誤検知を防ぐ
                let mut deleted_sorted = report.deleted.clone();
                deleted_sorted.sort_by_key(|p| std::cmp::Reverse(p.len()));
                for del_path in &deleted_sorted {
                    let _ = vfs_win::remove_local_entry(&self.config.local.mount_point, del_path);
                }
                // リモート更新された非Pin/Pinファイルの古い SyncRoot 実体を除去して新プレースホルダーへ置換
                for upd_path in &report.updated_dehydrated {
                    let _ = vfs_win::remove_local_entry(&self.config.local.mount_point, upd_path);
                }
                for pin_path in &rehydrated_paths {
                    let _ = vfs_win::remove_local_entry(&self.config.local.mount_point, pin_path);
                }
                let _ = vfs_win::sync_placeholders_from_db(&self.config.local.mount_point, &self.db);
                for pin_path in &rehydrated_paths {
                    let _ = vfs_win::set_pin_state(&self.config.local.mount_point, pin_path, true);
                }
            }
            let _ = rehydrated_paths;
            if !report.added.is_empty() || !report.deleted.is_empty() {
                self.emit(DaemonEvent::Reconciled {
                    added: report.added.len(),
                    deleted: report.deleted.len(),
                    ts: now,
                });
            }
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
        self.locks.set_pin(&norm, pinned);
        #[cfg(windows)]
        {
            let _ = vfs_win::set_pin_state(&self.config.local.mount_point, &norm, pinned);
        }
        if pinned {
            let h = hydrate_file(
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
            if !h.already_hydrated {
                self.emit(DaemonEvent::Hydrated {
                    path: norm,
                    ts: Self::now_sec(),
                });
            }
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
        if !res.already_hydrated {
            self.emit(DaemonEvent::Hydrated {
                path: norm,
                ts: Self::now_sec(),
            });
        }
        Ok(res.size)
    }

    pub fn dehydrate_now(&self, raw_path: &str) -> Result<()> {
        let norm = sanitize_and_validate(raw_path)
            .map_err(|e| SyncError::Config(format!("invalid path: {e:?}")))?;
        let Some(rec) = self.db.get(&norm)? else {
            return Err(SyncError::Config(format!("not found: {norm}")));
        };
        if rec.is_dir {
            return Err(SyncError::Config(format!("cannot dehydrate directory: {norm}")));
        }
        if rec.state != FileState::Clean {
            return Err(SyncError::Busy(format!("cannot dehydrate non-clean file: {norm}")));
        }
        if let Some(rt) = self.locks.get(&norm) {
            if rt.open_readers > 0 || rt.hold_count > 0 {
                self.db.set_state(&norm, FileState::PendingDehydrate)?;
                self.locks.set_state(&norm, FileState::PendingDehydrate);
                return Ok(());
            }
        }
        #[cfg(windows)]
        {
            vfs_win::dehydrate_placeholder(&self.config.local.mount_point, &norm)?;
        }
        self.db.clear_cache_to_placeholder(&norm)?;
        self.locks.update_state_if_present(&norm, FileState::Placeholder);
        if let Some(ref uuid) = rec.cache_uuid {
            let _ = std::fs::remove_file(self.config.local.cache_dir.join(uuid));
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

    pub async fn run_connectivity_and_reconcile_loop(self: Arc<Self>) {
        let interval = Duration::from_secs(self.config.sync.reconcile_interval_sec.max(2));
        let trash_gc_interval = Duration::from_secs(3600);
        let mut last_reconcile = Instant::now();
        let mut last_trash_gc = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));

        loop {
            tick.tick().await;

            if last_trash_gc.elapsed() >= trash_gc_interval {
                let trash_dir = self.config.local.effective_trash_dir();
                let days = self.config.local.trash_retention_days;
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = gc_trash(&trash_dir, days, Self::now_sec());
                })
                .await;
                last_trash_gc = Instant::now();
            }

            if !self.is_online() && !self.is_backoff_ready() {
                continue;
            }

            let reachable = self.probe_remote().await;
            let (is_online, just_recovered) = self.record_probe_result(reachable);

            if !is_online {
                continue;
            }

            if just_recovered {
                let rt_step = Arc::clone(&self);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = rt_step.run_reconcile(false, false) {
                        warn!(error = %e, "reconcile on reconnect failed");
                    }
                    rt_step.requeue_all_dirty();
                    rt_step.requeue_all_pending_deletes();
                })
                .await;
                last_reconcile = Instant::now();
                continue;
            }

            if last_reconcile.elapsed() >= interval {
                let rt_step = Arc::clone(&self);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = rt_step.run_reconcile(false, false) {
                        warn!(error = %e, "periodic reconcile error");
                    }
                })
                .await;
                last_reconcile = Instant::now();
            }
        }
    }

    /// Route B Step 4: PendingDelete キューを消化してリモート削除を安全に実行するワーカー
    pub async fn run_delete_worker(self: Arc<Self>, mut rx: UnboundedReceiver<String>) {
        while let Some(path) = rx.recv().await {
            if !self.probe_remote().await {
                self.record_probe_result(false);
                info!(path = %path, "deferred remote delete while offline; keeping PendingDelete");
                continue;
            }
            self.record_probe_result(true);

            let rt = Arc::clone(&self);
            let p_clone = path.clone();
            let res = tokio::task::spawn_blocking(move || {
                let Some(rec) = rt.db.get_pending_delete(&p_clone)? else {
                    return Ok(PendingDeleteOutcome::AlreadyDeleted);
                };
                execute_pending_delete(
                    rt.remote.as_ref(),
                    rt.db.as_ref(),
                    rt.locks.as_ref(),
                    &rec,
                )
            })
            .await;

            match res {
                Ok(Ok(
                    PendingDeleteOutcome::AbortedRemoteModified
                    | PendingDeleteOutcome::AbortedUnknownBaseline,
                )) => {
                    let rt_rec = Arc::clone(&self);
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = rt_rec.run_reconcile(false, false);
                    })
                    .await;
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    if matches!(e, SyncError::Offline(_)) {
                        self.record_probe_result(false);
                    }
                    self.maybe_alert_auth_failure(&e);
                    warn!(path = %path, error = %e, "pending delete failed; will retry on reconnect");
                }
                Err(e) => error!(path = %path, error = %e, "delete worker panicked"),
            }
        }
    }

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

                        if !self.probe_remote().await {
                            self.record_probe_result(false);
                            info!(path = %path, "deferred writeback while offline; keeping Dirty");
                            continue;
                        }
                        self.record_probe_result(true);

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
                            Ok(Ok(WritebackOutcome::Synced { norm_path, confirmed_meta })) => {
                                info!(path = %norm_path, "writeback synced");
                                #[cfg(windows)]
                                {
                                    let _ = vfs_win::mark_in_sync_with_mtime(
                                        &self.config.local.mount_point,
                                        &norm_path,
                                        true,
                                        Some(confirmed_meta.mtime_sec),
                                    );
                                }
                                let _ = confirmed_meta;
                                self.emit(DaemonEvent::Synced {
                                    path: norm_path,
                                    ts: Self::now_sec(),
                                });
                            }
                            Ok(Ok(WritebackOutcome::Conflicted { norm_path, conflict_path })) => {
                                #[cfg(windows)]
                                {
                                    // ローカル編集分は conflict_path へ退避済みのため、元パスはサーバー正本プレースホルダーへ置換して再競合ループを防止
                                    let _ = vfs_win::remove_local_entry(
                                        &self.config.local.mount_point,
                                        &norm_path,
                                    );
                                    let _ = vfs_win::sync_placeholders_from_db(
                                        &self.config.local.mount_point,
                                        &self.db,
                                    );
                                }
                                self.emit(DaemonEvent::ConflictDetected {
                                    path: norm_path.clone(),
                                    conflict_path: conflict_path.clone(),
                                    ts: Self::now_sec(),
                                });
                                send_alert(
                                    "SHAM: 競合検知 (.conflict 退避)",
                                    &format!("{norm_path} -> {conflict_path}"),
                                );
                            }
                            Ok(Ok(WritebackOutcome::SkippedNotDirty)) => {}
                            Ok(Err(e)) => {
                                if matches!(e, SyncError::Offline(_)) {
                                    self.record_probe_result(false);
                                }
                                self.maybe_alert_auth_failure(&e);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_snapshot_includes_cargo_pkg_version() {
        let snap = StatusSnapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            online: true,
            total_entries: 1,
            dirty_count: 0,
            syncing_count: 0,
            pinned_count: 0,
            pending_delete_count: 0,
            circuit_breaker_tripped: false,
        };
        let v = serde_json::to_value(&snap).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }
}
