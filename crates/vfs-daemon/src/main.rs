#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod events;
mod ipc_server;
mod logging;
mod notify;
mod runtime;
mod trigger_server;
#[cfg(windows)]
mod win_lifecycle;

use crate::events::DaemonEvent;
use crate::runtime::DaemonRuntime;
use clap::Parser;
use remote_smb::mock_local::LocalMockRemote;
use remote_smb::smb_client::{SmbRemote, SmbRemoteConfig};
use remote_smb::RemoteBackend;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use sync_core::config::Config;
use sync_core::db::repo::StateDb;
use sync_core::state::lock::PathLockManager;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "shamd",
    version = env!("CARGO_PKG_VERSION"),
    about = "SHAM (SMB Hydrated Atomic Mount) Daemon"
)]
struct Cli {
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,
    /// デバッグ用: コンソール出力を有効化してフォアグラウンド実行する
    #[arg(long)]
    foreground: bool,
}

/// セルフアップデート等で残った同ディレクトリの古い .old バイナリを掃除する
fn cleanup_old_binaries() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".old") && (lower.starts_with("shamd") || lower.starts_with("shamctl")) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[tokio::main]
async fn main() {
    cleanup_old_binaries();

    let cli = Cli::parse();

    #[cfg(windows)]
    win_lifecycle::attach_parent_console_if_requested(cli.foreground);

    #[cfg(windows)]
    let _single_instance_guard = match win_lifecycle::acquire_single_instance_mutex() {
        Some(g) => g,
        None => {
            // 既存インスタンス稼働中: 二重マウント・SQLite競合を防ぐため即終了
            std::process::exit(0);
        }
    };

    let config = match Config::load(&cli.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to load config {}: {e}", cli.config.display());
            std::process::exit(1);
        }
    };

    logging::init_logging(config.local.effective_log_dir(), cli.foreground);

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
    let (del_tx, del_rx) = mpsc::unbounded_channel();
    let (hyd_tx, mut hyd_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    #[cfg(windows)]
    win_lifecycle::install_shutdown_hooks(shutdown_tx.clone());

    let rt = Arc::new(DaemonRuntime::new(
        config.clone(),
        Arc::clone(&remote),
        Arc::clone(&db),
        Arc::clone(&locks),
        wb_tx.clone(),
        del_tx.clone(),
        shutdown_tx,
    ));

    if let Err(e) = rt.startup_recover() {
        error!(error = %e, "startup recovery failed");
    }

    let initial_online = rt.probe_remote().await;
    rt.record_probe_result(initial_online);

    #[cfg(windows)]
    let cfapi_session = match vfs_win::mount_cfapi(
        &config.local.mount_point,
        Arc::clone(&remote),
        Arc::clone(&db),
        Arc::clone(&locks),
        config.local.cache_dir.clone(),
        config.local.effective_trash_dir(),
        rt.min_free_bytes(),
        config.sync.writeback_debounce_ms,
        wb_tx,
        del_tx,
        hyd_tx,
    ) {
        Ok(sess) => {
            info!(
                mount = %config.local.mount_point.display(),
                trash = %config.local.effective_trash_dir().display(),
                "SHAM Windows cfapi SyncRoot mounted"
            );
            sess
        }
        Err(e) => {
            error!(error = %e, "failed to mount Windows cfapi SyncRoot");
            std::process::exit(1);
        }
    };

    if initial_online {
        match rt.run_reconcile(false, false) {
            Ok(sum) => info!(?sum, "initial reconcile completed"),
            Err(e) => warn!(error = %e, "initial reconcile failed (will retry periodically)"),
        }
    } else {
        warn!("starting in OFFLINE mode; will reconcile on reconnect");
    }

    #[cfg(target_os = "linux")]
    let fuse_session = match vfs_linux::mount_background(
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

    let hyd_handle = {
        let rt_hyd = Arc::clone(&rt);
        tokio::spawn(async move {
            while let Some(path) = hyd_rx.recv().await {
                rt_hyd.emit(DaemonEvent::Hydrated {
                    path,
                    ts: DaemonRuntime::<RemoteBackend>::now_sec(),
                });
            }
        })
    };

    let wb_handle = tokio::spawn(Arc::clone(&rt).run_writeback_worker(wb_rx));
    let del_handle = tokio::spawn(Arc::clone(&rt).run_delete_worker(del_rx));
    let conn_handle = tokio::spawn(Arc::clone(&rt).run_connectivity_and_reconcile_loop());

    let ipc_handle = {
        let rt_ipc = Arc::clone(&rt);
        let sock = config.ipc.socket_path.clone();
        tokio::spawn(async move {
            if let Err(e) = ipc_server::serve_ipc(&sock, rt_ipc).await {
                error!(error = %e, "IPC server stopped");
            }
        })
    };

    let trig_handle = {
        let rt_trig = Arc::clone(&rt);
        let bind = config.ipc.trigger_bind.clone();
        tokio::spawn(async move {
            if let Err(e) = trigger_server::serve_trigger(&bind, rt_trig).await {
                error!(error = %e, "Trigger server stopped");
            }
        })
    };

    info!("shamd v{} is running.", env!("CARGO_PKG_VERSION"));

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("register SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received Ctrl+C signal");
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM signal");
            }
            _ = async {
                while !*shutdown_rx.borrow() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                info!("received graceful shutdown trigger");
            }
        }
    }

    #[cfg(not(unix))]
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("received Ctrl+C signal");
        }
        _ = async {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        } => {
            info!("received graceful shutdown trigger");
        }
    }

    // 1. cfapi SyncRoot / FUSE の安全切断 & ローカルウォッチャー停止
    info!("teardown 1/3: disconnecting VFS mount and stopping local watcher...");
    #[cfg(windows)]
    drop(cfapi_session);
    #[cfg(target_os = "linux")]
    drop(fuse_session);

    // 2. バックグラウンドワーカー停止
    info!("teardown 2/3: stopping background workers...");
    hyd_handle.abort();
    wb_handle.abort();
    del_handle.abort();
    conn_handle.abort();
    ipc_handle.abort();
    trig_handle.abort();

    // 3. SQLite WAL チェックポイント実行後にプロセス終了
    info!("teardown 3/3: checkpointing SQLite WAL...");
    if let Err(e) = db.wal_checkpoint() {
        warn!(error = %e, "SQLite WAL checkpoint failed");
    }

    #[cfg(unix)]
    let _ = std::fs::remove_file(&config.ipc.socket_path);

    info!("shamd exited cleanly.");
}
