use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use crate::error::GatewayError;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct CdpSession {
    out_tx: mpsc::UnboundedSender<String>,
    events_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
    pending: PendingMap,
    closed: Arc<AtomicBool>,
    next_id: Arc<AtomicU64>,
}

impl CdpSession {
    pub async fn connect(ws_url: &str) -> Result<Self, GatewayError> {
        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(128 << 20);
        ws_cfg.max_frame_size = Some(128 << 20);
        let connect_fut = tokio_tungstenite::connect_async_with_config(ws_url, Some(ws_cfg), true);
        let (stream, _) = tokio::time::timeout(Duration::from_secs(10), connect_fut)
            .await
            .map_err(|_| GatewayError::upstream("CDP WebSocket connect timeout"))?
            .map_err(|e| GatewayError::upstream(format!("CDP WebSocket connect failed: {}", e)))?;

        let (mut write, mut read) = stream.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let dialog_out_tx = out_tx.clone();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<Value>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let next_id = Arc::new(AtomicU64::new(1));
        let reader_next_id = next_id.clone();

        let writer_closed = closed.clone();
        tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if write.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            writer_closed.store(true, Ordering::SeqCst);
            let _ = write.close().await;
        });

        let reader_pending = pending.clone();
        let reader_closed = closed.clone();
        tokio::spawn(async move {
            while let Some(msg) = read.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned(),
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => continue,
                };
                let value: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let sender = reader_pending.lock().unwrap().remove(&id);
                    if let Some(tx) = sender {
                        if let Some(err) = value.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown CDP error");
                            let data = err.get("data").and_then(Value::as_str).unwrap_or("");
                            let full = if data.is_empty() { msg.to_string() } else { format!("{} ({})", msg, data) };
                            let _ = tx.send(Err(full));
                        } else {
                            let _ = tx.send(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                } else if value.get("method").is_some() {
                    if value.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening") {
                        let did = reader_next_id.fetch_add(1, Ordering::Relaxed);
                        let cmd = json!({
                            "id": did,
                            "method": "Page.handleJavaScriptDialog",
                            "params": {"accept": false},
                        })
                        .to_string();
                        let _ = dialog_out_tx.send(cmd);
                    }
                    if events_tx.send(value).is_err() {
                        break;
                    }
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
            let mut map = reader_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("CDP connection closed".to_string()));
            }
        });

        Ok(Self {
            out_tx,
            events_rx: Arc::new(tokio::sync::Mutex::new(events_rx)),
            pending,
            closed,
            next_id,
        })
    }

    pub fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, GatewayError> {
        self.call_timeout(method, params, Duration::from_secs(15)).await
    }

    pub async fn call_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, GatewayError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let payload = json!({"id": id, "method": method, "params": params}).to_string();
        if self.out_tx.send(payload).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(GatewayError::upstream("CDP connection is closed"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(msg))) => Err(GatewayError::upstream(format!("CDP {} failed: {}", method, msg))),
            Ok(Err(_)) => Err(GatewayError::upstream("CDP connection closed")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(GatewayError::upstream(format!("CDP {} timeout", method)))
            }
        }
    }

    pub async fn eval(&self, expression: &str, await_promise: bool) -> Result<Value, GatewayError> {
        self.eval_timeout(expression, await_promise, Duration::from_secs(15)).await
    }

    pub async fn eval_timeout(&self, expression: &str, await_promise: bool, timeout: Duration) -> Result<Value, GatewayError> {
        let res = self
            .call_timeout(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": await_promise,
                }),
                timeout,
            )
            .await?;
        if let Some(details) = res.get("exceptionDetails").filter(|d| !d.is_null()) {
            let desc = details
                .get("exception")
                .and_then(|e| e.get("description").or_else(|| e.get("value")))
                .and_then(Value::as_str)
                .or_else(|| details.get("text").and_then(Value::as_str))
                .unwrap_or("unknown exception");
            return Err(GatewayError::upstream(format!("Doubao page script error: {}", desc)));
        }
        Ok(res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(Value::Null))
    }

    pub async fn recv_event(&self) -> Option<Value> {
        self.events_rx.lock().await.recv().await
    }

    pub fn drain_events(&self) {
        if let Ok(mut rx) = self.events_rx.try_lock() {
            while rx.try_recv().is_ok() {}
        }
    }
}
