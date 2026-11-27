use crate::runtime::DaemonRuntime;
use std::sync::Arc;
use sync_core::RemoteStorage;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::{info, warn};

pub async fn serve_trigger<R: RemoteStorage + 'static>(
    bind_addr: &str,
    rt: Arc<DaemonRuntime<R>>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    info!(bind = %bind_addr, "Push trigger HTTP endpoint listening (POST /trigger)");

    loop {
        let (mut sock, peer) = listener.accept().await?;
        let rt_clone = Arc::clone(&rt);
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let Ok(n) = sock.read(&mut buf).await else { return };
            let head = String::from_utf8_lossy(&buf[..n]);
            let is_trigger = head.starts_with("POST /trigger") || head.starts_with("GET /trigger");
            if is_trigger {
                info!(%peer, "received push trigger; running immediate reconcile");
                let res = tokio::task::spawn_blocking(move || rt_clone.run_reconcile(false, false)).await;
                let (status, body) = match res {
                    Ok(Ok(summary)) => ("200 OK", serde_json::to_string(&summary).unwrap_or_else(|_| "{}".into())),
                    Ok(Err(e)) => {
                        warn!(error = %e, "triggered reconcile returned error");
                        (
                            "500 Internal Server Error",
                            serde_json::json!({ "error": e.to_string() }).to_string(),
                        )
                    }
                    Err(_) => ("500 Internal Server Error", "{\"error\":\"panic\"}".into()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else {
                let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
    }
}
