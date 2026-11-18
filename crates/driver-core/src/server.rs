//! The JSON-RPC server: accepts connections on the local socket, runs each request
//! in its own task and forwards notifications to subscribed connections.
//!
//! Single instance: before listening the server tries to connect to its socket; when
//! another core answers it exits with [`EXIT_ALREADY_RUNNING`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use driver_proto::notifications::{Lagged, LaggedParams};
use driver_proto::{ErrorCode, Message, Notification, NotificationMethod, Response, RpcError};
use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::Stream;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::app::{App, AppConfig};
use crate::auth::Auth;
use crate::handlers::{self, Conn};
use crate::logging::RPC_TARGET;
use crate::transport;
use driver_proto::transport::token_file;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
/// Another core already serves this socket.
pub const EXIT_ALREADY_RUNNING: i32 = 3;

/// How long the server waits for backends to stop at exit.
const STOP_WAIT: Duration = Duration::from_secs(20);

/// Run a core until a `shutdown` request (or Ctrl-C when `signals`). Returns the
/// process exit code.
pub async fn run(cfg: AppConfig, signals: bool) -> i32 {
    if transport::connect(&cfg.socket).await.is_ok() {
        eprintln!(
            "driver-core: another core is already running on {}",
            cfg.socket
        );
        return EXIT_ALREADY_RUNNING;
    }
    if let Err(e) = create_data_dir(&cfg.data_dir) {
        eprintln!("driver-core: cannot create {}: {e}", cfg.data_dir.display());
        return EXIT_ERROR;
    }
    // The token file is in place before the socket exists, so a client that connects
    // never reads the token of an earlier run.
    let auth = Auth::generate();
    let token_path = token_file(&cfg.data_dir);
    let previous = std::fs::read_to_string(&token_path).ok();
    if let Err(e) = auth.write_token_file(&cfg.data_dir) {
        eprintln!("driver-core: cannot write {}: {e}", token_path.display());
        return EXIT_ERROR;
    }
    let listener = match transport::listen(&cfg.socket) {
        Ok(l) => l,
        Err(e) => {
            // Another core owns the socket: put its token back unless it rewrote it.
            if crate::auth::read_token(&cfg.data_dir).as_deref() == Some(auth.token().expose()) {
                match &previous {
                    Some(t) => {
                        let _ = crate::auth::write_private(&token_path, t);
                    }
                    None => {
                        let _ = std::fs::remove_file(&token_path);
                    }
                }
            }
            if e.kind() == std::io::ErrorKind::AddrInUse {
                eprintln!("driver-core: {} is in use by another core", cfg.socket);
                return EXIT_ALREADY_RUNNING;
            }
            eprintln!("driver-core: cannot listen on {}: {e}", cfg.socket);
            return EXIT_ERROR;
        }
    };
    // A core that lost a simultaneous start may have written its token in between.
    if crate::auth::read_token(&cfg.data_dir).as_deref() != Some(auth.token().expose()) {
        let _ = auth.write_token_file(&cfg.data_dir);
    }
    tracing::info!(
        "listening on {} (data in {})",
        cfg.socket,
        cfg.data_dir.display()
    );
    let app = App::with_auth(cfg, auth);
    app.start().await;
    if signals {
        let a = app.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                a.shutdown("interrupted").await;
            }
        });
    }
    let mut shutdown = app.shutdown_rx();
    let mut conns = JoinSet::new();
    let mut next_id = 0u64;
    loop {
        if *shutdown.borrow_and_update() {
            break;
        }
        tokio::select! {
            r = listener.accept() => match r {
                Ok(stream) => {
                    next_id += 1;
                    conns.spawn(connection(app.clone(), stream, next_id));
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = shutdown.changed() => {}
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    drop(listener);
    if tokio::time::timeout(STOP_WAIT, app.wait_stopped())
        .await
        .is_err()
    {
        tracing::warn!("backends did not stop within {STOP_WAIT:?}");
    }
    // Connections flush `core.shutdown` and close.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    conns.abort_all();
    tracing::info!("stopped");
    EXIT_OK
}

async fn connection(app: Arc<App>, stream: Stream, id: u64) {
    let (mut lines, mut writer) = transport::split(stream);
    let conn = Arc::new(Conn::new(id));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let mut bus = app.bus.subscribe();
    let filter = conn.filter.subscribe();

    let writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                line = rx.recv() => match line {
                    Some(l) => {
                        if writer.send(&l).await.is_err() {
                            return;
                        }
                    }
                    None => break,
                },
                n = bus.recv() => match n {
                    Ok(out) => {
                        let pass = filter.borrow().as_ref().is_some_and(|f| out.matches(f));
                        if pass && writer.send(&out.line).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        if filter.borrow().is_some() {
                            let line = lagged_line(missed);
                            if writer.send(&line).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        // Flush notifications that are already queued (e.g. core.shutdown).
        while let Ok(out) = bus.try_recv() {
            if filter.borrow().as_ref().is_some_and(|f| out.matches(f))
                && writer.send(&out.line).await.is_err()
            {
                return;
            }
        }
    });

    let mut stopped = app.stopped_rx();
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = stopped.wait_for(|s| *s) => break,
        };
        let line = match line {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!("connection {id}: read failed: {e}");
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        match Message::parse(&line) {
            Ok(Message::Request(req)) => {
                let (app, conn, tx) = (app.clone(), conn.clone(), tx.clone());
                tokio::spawn(async move {
                    let started = Instant::now();
                    let result = handlers::dispatch(&app, &conn, &req.method, req.params).await;
                    log_request(&conn, &req.method, started.elapsed(), result.as_ref().err());
                    let resp = match result {
                        Ok(v) => Response::ok(req.id, v),
                        Err(e) => Response::err(Some(req.id), e),
                    };
                    let _ = tx.send(Message::Response(resp).to_line());
                });
            }
            Ok(Message::Notification(n)) => {
                tracing::debug!("connection {id}: ignoring notification {}", n.method)
            }
            Ok(Message::Response(_)) => tracing::debug!("connection {id}: ignoring response"),
            Err(e) => {
                let resp = Response::err(
                    None,
                    RpcError::new(ErrorCode::ParseError, format!("parse error: {e}")),
                );
                let _ = tx.send(Message::Response(resp).to_line());
            }
        }
    }
    drop(tx);
    // Requests still running (e.g. a blocked bridge.permission) keep the writer alive
    // until they finish; the session teardown cancels them.
    let _ = writer_task.await;
    tracing::debug!("connection {id} closed");
}

/// Create the app-data root (owner-only on unix when the core creates it).
pub fn create_data_dir(dir: &std::path::Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// One line per request at debug (target [`RPC_TARGET`]); internal errors at warn.
fn log_request(conn: &Conn, method: &str, took: Duration, err: Option<&RpcError>) {
    let role = conn.role().name();
    let ms = (took.as_secs_f64() * 10_000.0).round() / 10.0;
    match err {
        None => tracing::debug!(target: RPC_TARGET, conn = conn.id, role, method, ms, "ok"),
        Some(e) if e.code == ErrorCode::InternalError as i64 => tracing::warn!(
            target: RPC_TARGET,
            conn = conn.id,
            role,
            method,
            ms,
            code = e.code,
            "failed: {}",
            e.message
        ),
        Some(e) => tracing::debug!(
            target: RPC_TARGET,
            conn = conn.id,
            role,
            method,
            ms,
            code = e.code,
            "failed: {}",
            e.message
        ),
    }
}

fn lagged_line(missed: u64) -> String {
    let params = serde_json::to_value(LaggedParams { missed }).unwrap_or_default();
    Message::Notification(Notification::new(
        <Lagged as NotificationMethod>::NAME,
        params,
    ))
    .to_line()
}
