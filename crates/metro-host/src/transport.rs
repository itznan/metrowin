use crate::adapter::HostAdapter;
use crate::protocol::{HostEvent, HostEventEnvelope, HostRequest, HostResponse};
use metro_core::{CorrelationId, MetroError, MetroResult};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum HostWireFrame {
    Response(HostResponse),
    Event(HostEventEnvelope),
}

/// Runs a local line-delimited JSON-RPC transport loop (stdin/stdout pipes in production,
/// duplex buffers in integration tests) with concurrent request handling and event streaming.
pub async fn run_ndjson_loop<R, W>(
    adapter: Arc<HostAdapter>,
    mut reader: R,
    mut writer: W,
) -> MetroResult<()>
where
    R: AsyncBufRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<HostWireFrame>(256);

    let writer_handle = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if let Ok(mut line) = serde_json::to_string(&frame) {
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        }
    });

    let mut events_rx = adapter.subscribe();
    let ev_tx = out_tx.clone();
    let stop_events = CancellationToken::new();
    let stop_ev_child = stop_events.child_token();
    let event_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop_ev_child.cancelled() => {
                    // Drain any buffered events emitted before shutdown finished.
                    while let Ok(env) = events_rx.try_recv() {
                        if ev_tx.send(HostWireFrame::Event(env)).await.is_err() {
                            break;
                        }
                    }
                    break;
                }
                recv = events_rx.recv() => match recv {
                    Ok(env) => {
                        let done = matches!(env.event, HostEvent::ShutdownCompleted);
                        if ev_tx.send(HostWireFrame::Event(env)).await.is_err() || done {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    let mut line = String::new();
    let mut active = Vec::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| MetroError::transport(format!("host pipe read failed: {e}"), false))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tx_clone = out_tx.clone();
        match serde_json::from_str::<HostRequest>(trimmed) {
            Ok(req) => {
                let is_shutdown = req.method == "system.shutdown";
                // Control-plane mutations/cancellations run inline to preserve pipe ordering
                // so a subsequent request immediately sees updated slice ownership or cancellation.
                if req.method.starts_with("system.") {
                    let resp = adapter.dispatch(req).await;
                    let _ = tx_clone.send(HostWireFrame::Response(resp)).await;
                } else {
                    let ad = Arc::clone(&adapter);
                    active.push(tokio::spawn(async move {
                        let resp = ad.dispatch(req).await;
                        let _ = tx_clone.send(HostWireFrame::Response(resp)).await;
                    }));
                }
                if is_shutdown {
                    break;
                }
            }
            Err(err) => {
                let resp = HostResponse::err(
                    "malformed".to_owned(),
                    CorrelationId::next(),
                    &MetroError::Decode(format!("invalid HostRequest JSON: {err}")),
                );
                let _ = tx_clone.send(HostWireFrame::Response(resp)).await;
            }
        }
    }

    for handle in active {
        let _ = handle.await;
    }
    if !adapter.is_shutdown() {
        adapter.shutdown().await;
    }
    stop_events.cancel();
    drop(out_tx);
    let _ = event_handle.await;
    let _ = writer_handle.await;
    Ok(())
}
