//! JSON-RPC client for the core's socket. Used by `driverctl`, the `mcp-bridge`
//! subcommand and the integration tests. The GPUI shell can use it too.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use std::path::Path;

use driver_proto::methods::{
    CallerRole, Initialize, InitializeAuth, InitializeParams, InitializeResult,
};
use driver_proto::transport::token_file;
use driver_proto::{
    ErrorCode, Message, Method, Notification, Request, RequestId, Response, RpcError,
    PROTOCOL_VERSION,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::auth;
use crate::paths::AppPaths;
use crate::transport;

/// Client-side error.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Rpc(RpcError),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("connection to the core closed")]
    Closed,
    #[error("cannot decode: {0}")]
    Decode(#[from] serde_json::Error),
}

impl ClientError {
    pub fn rpc(&self) -> Option<&RpcError> {
        match self {
            ClientError::Rpc(e) => Some(e),
            _ => None,
        }
    }
}

type Pending = Arc<Mutex<HashMap<RequestId, oneshot::Sender<Response>>>>;

/// A connection to the core. Cheap to share behind an `Arc`; calls may run
/// concurrently.
pub struct Client {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: AtomicI64,
    notifications: Mutex<Option<mpsc::UnboundedReceiver<Notification>>>,
    closed: tokio::sync::watch::Receiver<bool>,
}

impl Client {
    /// Connect without the `initialize` handshake.
    pub async fn connect(socket: &str) -> std::io::Result<Client> {
        let stream = transport::connect(socket).await?;
        let (mut lines, mut writer) = transport::split(stream);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (note_tx, note_rx) = mpsc::unbounded_channel::<Notification>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);

        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if writer.send(&line).await.is_err() {
                    break;
                }
            }
        });

        let pending_r = pending.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                match Message::parse(&line) {
                    Ok(Message::Response(r)) => {
                        if let Some(id) = r.id.clone() {
                            if let Some(tx) = pending_r.lock().unwrap().remove(&id) {
                                let _ = tx.send(r);
                            }
                        }
                    }
                    Ok(Message::Notification(n)) => {
                        let _ = note_tx.send(n);
                    }
                    Ok(Message::Request(_)) => {}
                    Err(e) => tracing::warn!("client: bad line from core: {e}"),
                }
            }
            // Mark closed before failing the open calls: a call registered after the
            // clear then sees the flag (see `call_value`), so none waits forever.
            closed_tx.send_replace(true);
            pending_r.lock().unwrap().clear();
        });

        Ok(Client {
            out: out_tx,
            pending,
            next_id: AtomicI64::new(1),
            notifications: Mutex::new(Some(note_rx)),
            closed: closed_rx,
        })
    }

    /// Connect and run `initialize` as a user client. The caller token is read from
    /// `<data dir>/core.token`: first from the default data dir (`DRIVER_DATA_DIR`,
    /// else the local app-data dir), then, if the core reports another data dir, from
    /// there with a second `initialize`. Fails with `Forbidden` when no valid token is
    /// found.
    pub async fn connect_init(
        socket: &str,
        client_name: &str,
    ) -> Result<(Client, InitializeResult), ClientError> {
        Client::connect_user(socket, client_name, None).await
    }

    /// [`Client::connect_init`] that looks in `data_dir` first.
    pub async fn connect_user(
        socket: &str,
        client_name: &str,
        data_dir: Option<&Path>,
    ) -> Result<(Client, InitializeResult), ClientError> {
        let c = Client::connect(socket).await?;
        let guess = data_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(AppPaths::default_root);
        let sent = auth::read_token(&guess);
        let mut init = c.initialize(client_name, sent.clone(), None).await?;
        if init.role != CallerRole::User {
            let reported = auth::read_token(Path::new(&init.data_dir));
            if reported.is_some() && reported != sent {
                init = c.initialize(client_name, reported, None).await?;
            }
        }
        if init.role != CallerRole::User {
            return Err(ClientError::Rpc(RpcError::new(
                ErrorCode::Forbidden,
                format!(
                    "no valid caller token: the core expects the content of {}",
                    token_file(Path::new(&init.data_dir)).display()
                ),
            )));
        }
        Ok((c, init))
    }

    /// Connect and run `initialize` as the mcp-bridge of a session.
    pub async fn connect_bridge(
        socket: &str,
        secret: &str,
    ) -> Result<(Client, InitializeResult), ClientError> {
        let c = Client::connect(socket).await?;
        let init = c
            .initialize("mcp-bridge", None, Some(secret.to_string()))
            .await?;
        Ok((c, init))
    }

    /// `initialize` with optional credentials (see `InitializeAuth`).
    pub async fn initialize(
        &self,
        client_name: &str,
        token: Option<String>,
        bridge_secret: Option<String>,
    ) -> Result<InitializeResult, ClientError> {
        let mut params = serde_json::to_value(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: client_name.into(),
            client_version: Some(env!("CARGO_PKG_VERSION").into()),
        })?;
        let cred = serde_json::to_value(InitializeAuth {
            token,
            bridge_secret,
        })?;
        if let (Some(p), Value::Object(c)) = (params.as_object_mut(), cred) {
            p.extend(c);
        }
        let v = self.call_value(Initialize::NAME, params).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Typed call.
    pub async fn call<M: Method>(&self, params: M::Params) -> Result<M::Result, ClientError> {
        let v = self
            .call_value(M::NAME, serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Untyped call.
    pub async fn call_value(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = RequestId::Num(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        // A closed connection never answers; the reader fails only the calls it saw.
        if *self.closed.borrow() {
            self.pending.lock().unwrap().remove(&id);
            return Err(ClientError::Closed);
        }
        let line = Message::Request(Request::new(id.clone(), method, params)).to_line();
        if self.out.send(line).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(ClientError::Closed);
        }
        let resp = rx.await.map_err(|_| ClientError::Closed)?;
        match (resp.error, resp.result) {
            (Some(e), _) => Err(ClientError::Rpc(e)),
            (None, Some(v)) => Ok(v),
            (None, None) => Ok(Value::Null),
        }
    }

    /// Take the notification stream (once). Notifications arrive after `subscribe`.
    pub fn take_notifications(&self) -> Option<mpsc::UnboundedReceiver<Notification>> {
        self.notifications.lock().unwrap().take()
    }

    /// Resolves when the connection closes.
    pub async fn closed(&self) {
        let mut rx = self.closed.clone();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interprocess::local_socket::tokio::prelude::*;
    use std::time::Duration;

    /// A call on a connection the core already closed fails at once instead of waiting
    /// forever (the mcp-bridge sends `bridge.cancel` after its backend went away; with
    /// a dead core it must still exit).
    #[tokio::test]
    async fn a_call_after_the_core_closed_fails() {
        let name = format!("driver-test-client-{}", crate::util::short_id("c"));
        let listener = transport::listen(&name).unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.map(drop) });
        let c = Client::connect(&name).await.unwrap();
        accept.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(10), c.closed())
            .await
            .expect("the client notices the closed connection");
        let r = tokio::time::timeout(Duration::from_secs(10), c.call_value("ping", Value::Null))
            .await
            .expect("a call on a closed connection must not hang");
        assert!(matches!(r, Err(ClientError::Closed)), "{r:?}");
    }
}
