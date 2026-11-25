mod ipc_server;
mod notify;
mod runtime;
mod trigger_server;

use crate::runtime::DaemonRuntime;
use clap::Parser;
use remote_smb::mock_local::LocalMockRemote;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use sync_core::config::Config;
use sync_core::db::repo::StateDb;
use sync_core::state::lock::PathLockManager;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(name = "shamd", about = "SHAM (SMB Hydrated Atomic Mount) Daemon")]
struct Cli {
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let config = match Config::load(&cli.config) {
        Ok(c) => c,
        Err(e) => {
            error!(path = %cli.config.display(), error = %e, "failed to load config");
            std::process::exit(1);
        }
    };

    let mock_root = match config.remote.mock_root.clone() {
        Some(p) => p,
        None => {
            error!("v0.0.1 currently requires remote.mock_root until smb_client.rs is wired");
            std::process::exit(1);
        }
    };

    let remote = Arc::new(LocalMockRemote::new(mock_root).expect("init mock remote"));
    let db = Arc::new(StateDb::open(&config.local.db_path).expect("open state db"));
    let locks = Arc::new(PathLockManager::new());

    let rt = Arc::new(DaemonRuntime::new(config.clone(), Arc::clone(&remote), Arc::clone(&db), Arc::clone(&locks)));
    if let Err(e) = rt.startup_recover() {
        error!(error = %e, "startup recovery failed");
    }

    match rt.run_reconcile(false, false) {
        Ok(sum) => info!(?sum, "initial reconcile completed"),
        Err(e) => warn!(error = %e, "initial reconcile failed (will retry periodically)"),
    }

    let (wb_tx, wb_rx) = mpsc::unbounded_channel();

    // Linux Pure Rust /dev/fuse バックグラウンドマウント
    #[cfg(target_os = "linux")]
    let _fuse_session = match vfs_linux::mount_background(
        &config.local.mount_point,
        Arc::clone(&remote),
        Arc::clone(&db),
        Arc::clone(&locks),
        config.local.cache_dir.clone(),
        rt.min_free_bytes(),
        wb_tx,
    ) {
        Ok(sess) => {
            info!(mount = %config.local.mount_point.display(), "SHAM FUSE mounted");
            sess
        }
        Err(e) => {
            error!(error = %e, "failed to mount FUSE");
            std::process::exit(1);
        }
    };

    // 書戻しデバウンスワーカー
    tokio::spawn(Arc::clone(&rt).run_writeback_worker(wb_rx));

    // 定期 Reconcile ループ
    {
        let rt_periodic = Arc::clone(&rt);
        let interval_sec = config.sync.reconcile_interval_sec.max(2);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_sec));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let rt_step = Arc::clone(&rt_periodic);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = rt_step.run_reconcile(false, false) {
                        warn!(error = %e, "periodic reconcile error");
                    }
                })
                .await;
            }
        });
    }

    // IPC サーバー (shamctl 用)
    {
        let rt_ipc = Arc::clone(&rt);
        let sock = config.ipc.socket_path.clone();
        tokio::spawn(async move {
            if let Err(e) = ipc_server::serve_ipc(&sock, rt_ipc).await {
                error!(error = %e, "IPC server stopped");
            }
        });
    }

    // Push トリガー HTTP 口 (POST /trigger)
    {
        let rt_trig = Arc::clone(&rt);
        let bind = config.ipc.trigger_bind.clone();
        tokio::spawn(async move {
            if let Err(e) = trigger_server::serve_trigger(&bind, rt_trig).await {
                error!(error = %e, "Trigger server stopped");
            }
        });
    }

    info!("shamd is running. Press Ctrl+C to unmount cleanly.");
    let _ = tokio::signal::ctrl_c().await;
    info!("shutting down shamd and unmounting FUSE...");
    let _ = std::fs::remove_file(&config.ipc.socket_path);
}
