use crate::runtime::DaemonRuntime;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use sync_core::RemoteStorage;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tracing::{error, info};

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum IpcRequest {
    Status,
    Reconcile { #[serde(default)] dry_run: bool },
    Pin { path: String },
    Unpin { path: String },
    Hydrate { path: String },
    Dehydrate { path: String },
    Hold { path: String },
    ReleaseHold { path: String },
    Watch,
    ApproveDelete,
    NukeRebuild,
    Shutdown,
}

#[derive(Debug, Serialize)]
pub struct IpcResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IpcResponse {
    fn ok_val<T: Serialize>(v: T) -> Self {
        Self {
            ok: true,
            data: serde_json::to_value(v).ok(),
            error: None,
        }
    }
    fn err_msg(e: impl ToString) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(e.to_string()),
        }
    }
}

async fn handle_stream<S, R>(stream: S, rt: Arc<DaemonRuntime<R>>)
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: RemoteStorage + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    if let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str::<IpcRequest>(&line) {
            Ok(IpcRequest::Watch) => {
                let mut rx = rt.subscribe_events();
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if let Ok(mut out) = serde_json::to_string(&ev) {
                                out.push('\n');
                                if writer.write_all(out.as_bytes()).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    }
                }
            }
            Ok(req) => {
                let resp = handle_req(req, rt).await;
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes()).await;
                }
            }
            Err(e) => {
                let resp = IpcResponse::err_msg(format!("invalid json request: {e}"));
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes()).await;
                }
            }
        }
    }
}

#[cfg(unix)]
pub async fn serve_ipc<R: RemoteStorage + 'static>(
    socket_path: &Path,
    rt: Arc<DaemonRuntime<R>>,
) -> std::io::Result<()> {
    use tokio::net::UnixListener;

    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)?;
    info!(socket = %socket_path.display(), "IPC Unix socket server listening");

    loop {
        let (stream, _) = listener.accept().await?;
        let rt_clone = Arc::clone(&rt);
        tokio::spawn(async move {
            handle_stream(stream, rt_clone).await;
        });
    }
}

#[cfg(windows)]
pub async fn serve_ipc<R: RemoteStorage + 'static>(
    socket_path: &Path,
    rt: Arc<DaemonRuntime<R>>,
) -> std::io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_name = socket_path.to_string_lossy().to_string();
    info!(pipe = %pipe_name, "IPC Windows Named Pipe server listening");

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)?;

    loop {
        server.connect().await?;
        let connected = server;
        server = ServerOptions::new().create(&pipe_name)?;
        let rt_clone = Arc::clone(&rt);
        tokio::spawn(async move {
            handle_stream(connected, rt_clone).await;
        });
    }
}

async fn handle_req<R: RemoteStorage + 'static>(
    req: IpcRequest,
    rt: Arc<DaemonRuntime<R>>,
) -> IpcResponse {
    let res = tokio::task::spawn_blocking(move || match req {
        IpcRequest::Status => rt.status().map(IpcResponse::ok_val),
        IpcRequest::Reconcile { dry_run } => rt.run_reconcile(dry_run, false).map(IpcResponse::ok_val),
        IpcRequest::ApproveDelete => rt.run_reconcile(false, true).map(IpcResponse::ok_val),
        IpcRequest::Pin { path } => rt.set_pin(&path, true).map(|_| IpcResponse::ok_val("pinned")),
        IpcRequest::Unpin { path } => rt.set_pin(&path, false).map(|_| IpcResponse::ok_val("unpinned")),
        IpcRequest::Hydrate { path } => rt.hydrate_now(&path).map(|sz| IpcResponse::ok_val(serde_json::json!({ "hydrated_bytes": sz }))),
        IpcRequest::Dehydrate { path } => rt.dehydrate_now(&path).map(|_| IpcResponse::ok_val("dehydrated")),
        IpcRequest::Hold { path } => rt.hold_path(&path, false).map(|_| IpcResponse::ok_val("held")),
        IpcRequest::ReleaseHold { path } => rt.hold_path(&path, true).map(|_| IpcResponse::ok_val("released")),
        IpcRequest::NukeRebuild => rt.nuke_rebuild_salvage().map(|n| IpcResponse::ok_val(serde_json::json!({ "salvaged": n }))),
        IpcRequest::Shutdown => {
            rt.trigger_shutdown();
            Ok(IpcResponse::ok_val("shutting_down"))
        }
        IpcRequest::Watch => unreachable!(),
    })
    .await;

    match res {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => IpcResponse::err_msg(e),
        Err(e) => {
            error!(error = %e, "IPC handler panicked");
            IpcResponse::err_msg("internal worker error")
        }
    }
}
