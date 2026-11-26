mod events;
mod ipc_server;
mod notify;
mod runtime;
mod trigger_server;

use crate::events::DaemonEvent;
use crate::runtime::DaemonRuntime;
use clap::Parser;
use remote_smb::mock_local::LocalMockRemote;
use remote_smb::smb_client::{SmbRemote, SmbRemoteConfig};
use remote_smb::RemoteBackend;
use std::time::Duration;
use std::path::PathBuf;
use std::sync::Arc;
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

    let remote = Arc::new(match config.remote.mock_root.clone() {
        Some(p) => {
            info!(mock_root = %p.display(), "using LocalMockRemote backend");
            RemoteBackend::Mock(LocalMockRemote::new(p).expect("init mock remote"))
        }
        None => {
            info!(
                host = %config.remote.host,
                port = config.remote.port,
                share = %config.remote.share,
                "using user-space SMB2/3 backend"
            );
            let smb_cfg = SmbRemoteConfig {
                host: config.remote.host.clone(),
                port: config.remote.port,
                share: config.remote.share.clone(),
                username: config.remote.username.clone(),
                password: config.remote.resolve_password(),
                op_timeout: Duration::from_secs(15),
            };
            RemoteBackend::Smb(SmbRemote::new(smb_cfg).expect("init smb remote"))
        }
    });
    let db = Arc::new(StateDb::open(&config.local.db_path).expect("open state db"));
    let locks = Arc::new(PathLockManager::new());

    let (wb_tx, wb_rx) = mpsc::unbounded_channel();
    let (hyd_tx, mut hyd_rx) = mpsc::unbounded_channel();

    let rt = Arc::new(DaemonRuntime::new(
        config.clone(),
        Arc::clone(&remote),
        Arc::clone(&db),
        Arc::clone(&locks),
        wb_tx.clone(),
    ));

    if let Err(e) = rt.startup_recover() {
        error!(error = %e, "startup recovery failed");
    }

    let initial_online = rt.probe_remote().await;
    rt.record_probe_result(initial_online);
    if initial_online {
    // Windows Cloud Filter API (cfapi) SyncRoot 登録・接続
    #[cfg(windows)]
    let mut _cfapi_session: Option<vfs_win::CfapiSession> = None;
    #[cfg(windows)]
    {
        _cfapi_session = Some(match vfs_win::mount_cfapi(
        &config.local.mount_point,
        Arc::clone(&remote),
        Arc::clone(&db),
        Arc::clone(&locks),
        config.local.cache_dir.clone(),
        rt.min_free_bytes(),
        wb_tx,
        hyd_tx,
    ) {
        Ok(sess) => {
            info!(mount = %config.local.mount_point.display(), "SHAM Windows cfapi SyncRoot mounted");
            sess
        }
        Err(e) => {
            error!(error = %e, "failed to mount Windows cfapi SyncRoot");
            std::process::exit(1);
        }
    });
    }

        match rt.run_reconcile(false, false) {
            Ok(sum) => info!(?sum, "initial reconcile completed"),
            Err(e) => warn!(error = %e, "initial reconcile failed (will retry periodically)"),
        }
    } else {
        warn!("starting in OFFLINE mode; will reconcile on reconnect");
    }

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
        hyd_tx,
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

    // FUSE側 Hydrate 完了をイベントバスへ転送
    {
        let rt_hyd = Arc::clone(&rt);
        tokio::spawn(async move {
            while let Some(path) = hyd_rx.recv().await {
                rt_hyd.emit(DaemonEvent::Hydrated {
                    path,
                    ts: DaemonRuntime::<RemoteBackend>::now_sec(),
                });
            }
        });
    }

    // 書戻しデバウンスワーカー
    tokio::spawn(Arc::clone(&rt).run_writeback_worker(wb_rx));

    // 疎通監視・指数バックオフ復帰・定期Reconcileループ
    tokio::spawn(Arc::clone(&rt).run_connectivity_and_reconcile_loop());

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
    #[cfg(unix)]
    let _ = std::fs::remove_file(&config.ipc.socket_path);
}
