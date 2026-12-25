//! Minimal Chrome DevTools Protocol client: request/response by id, events on a channel.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// A CDP event: `method` and `params`.
#[derive(Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
}

#[derive(Clone)]
pub struct Cdp {
    tx: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
}

impl Cdp {
    /// Connect to a target's websocket. Events arrive on the returned receiver, which
    /// closes when the connection drops.
    pub async fn connect(ws_url: &str) -> Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .with_context(|| format!("connecting to {ws_url}"))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::default();

        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        });
        let pend = pending.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    if let Some(reply) = pend.lock().unwrap().remove(&id) {
                        let res = match v.get("error") {
                            Some(e) => Err(anyhow!("CDP error: {e}")),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = reply.send(res);
                    }
                } else if let Some(method) = v.get("method").and_then(Value::as_str) {
                    let params = v.get("params").cloned().unwrap_or(Value::Null);
                    if ev_tx
                        .send(Event {
                            method: method.to_string(),
                            params,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
            // Connection gone: fail everything still waiting.
            for (_, reply) in pend.lock().unwrap().drain() {
                let _ = reply.send(Err(anyhow!("CDP connection closed")));
            }
        });
        Ok((
            Self {
                tx,
                pending,
                next_id: Arc::new(AtomicU64::new(1)),
            },
            ev_rx,
        ))
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, reply_tx);
        let msg = json!({ "id": id, "method": method, "params": params });
        if self.tx.send(Message::Text(msg.to_string().into())).is_err() {
            self.pending.lock().unwrap().remove(&id);
            bail!("CDP connection closed");
        }
        match tokio::time::timeout(Duration::from_secs(30), reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("CDP connection closed"),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("CDP {method} timed out")
            }
        }
    }

    /// Evaluate a JS expression in the page (awaiting promises) and return its JSON value.
    pub async fn eval(&self, expr: &str) -> Result<Value> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expr, "awaitPromise": true,
                    "returnByValue": true, "userGesture": true,
                }),
            )
            .await?;
        if let Some(ex) = res.get("exceptionDetails") {
            let msg = ex
                .pointer("/exception/description")
                .or_else(|| ex.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("page error: {}", msg.lines().next().unwrap_or(msg));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
}
