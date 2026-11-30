//! One long-lived `claude -p --input-format stream-json` process.
//!
//! * stdin: user messages and control requests, one JSON object per line. Closing it
//!   ends the process after the running turn.
//! * stdout: stream-json, parsed by [`StreamParser`] into [`AdapterEvent`]s.
//! * stderr: kept as a short tail for the exit report and forwarded as
//!   [`AdapterEvent::Stderr`].
//!
//! The process runs without a console window and in its own job object / process
//! group ([`crate::procs`]), so killing it also kills the MCP bridge and any shell
//! commands it started.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use super::stream::{Item, StreamParser};
use crate::adapter::{AdapterEvent, BackendSession, StartedSession};
use crate::blobs::ImageData;
use crate::error::{CoreError, CoreResult};
use crate::procs::{self, ProcessGroup};
use crate::util;

const STDERR_TAIL: usize = 20;

/// Handle on a running CLI process.
pub struct ClaudeProcess {
    stdin: Mutex<Option<mpsc::UnboundedSender<String>>>,
    group: Arc<Mutex<ProcessGroup>>,
    next_request: AtomicU64,
    exited: watch::Receiver<bool>,
}

/// Spawn the CLI.
pub async fn spawn(
    exe: &PathBuf,
    args: Vec<String>,
    cwd: &PathBuf,
    env: Vec<(String, String)>,
) -> CoreResult<StartedSession> {
    let mut cmd = util::tokio_command(exe);
    cmd.args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // A nested Claude Code session must not think it runs inside another one.
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        // Driver decides about the advisor (see `args::spawn_env`), not an inherited value.
        .env_remove(super::args::ADVISOR_OFF_ENV);
    for (k, v) in env {
        cmd.env(k, v);
    }
    procs::prepare(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::backend(format!("cannot start {}: {e}", exe.display())))?;
    let group = Arc::new(Mutex::new(ProcessGroup::attach(&child)));
    let pid = child.id();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AdapterEvent>();
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
    let (exit_tx, exit_rx) = watch::channel(false);

    // stdin writer
    let mut stdin = child.stdin.take().expect("stdin piped");
    tokio::spawn(async move {
        while let Some(line) = in_rx.recv().await {
            let mut buf = line.into_bytes();
            buf.push(b'\n');
            if stdin.write_all(&buf).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // channel closed: dropping stdin closes the pipe
    });

    // stdout reader
    let stdout = child.stdout.take().expect("stdout piped");
    let tx = ev_tx.clone();
    let reply_tx = in_tx.clone();
    let out_task = tokio::spawn(async move {
        let mut parser = StreamParser::new();
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    for item in parser.parse_line(&line) {
                        match item {
                            Item::Record(d) => {
                                let _ = tx.send(AdapterEvent::Record(d));
                            }
                            Item::TurnUsage(u) => {
                                let _ = tx.send(AdapterEvent::TurnUsage(u));
                            }
                            Item::ResumePoint(id) => {
                                let _ = tx.send(AdapterEvent::ResumePoint(id));
                            }
                            Item::CommandOutput { command, text } => {
                                let _ = tx.send(AdapterEvent::CommandOutput { command, text });
                            }
                            Item::Image { media_type, bytes } => {
                                let _ = tx.send(AdapterEvent::Image { media_type, bytes });
                            }
                            Item::ControlRequest {
                                request_id,
                                request,
                            } => {
                                // We do not use in-band permission prompts (`can_use_tool`)
                                // or hooks; refuse anything the CLI asks so it never hangs.
                                let sub = request
                                    .get("subtype")
                                    .and_then(Value::as_str)
                                    .unwrap_or("?")
                                    .to_string();
                                tracing::warn!("claude asked an unexpected control request {sub}");
                                let resp = json!({
                                    "type": "control_response",
                                    "response": {
                                        "subtype": "error",
                                        "request_id": request_id,
                                        "error": format!("driver-core does not handle {sub}"),
                                    }
                                });
                                let _ = reply_tx.send(resp.to_string());
                            }
                            Item::ControlResponse { request_id, error } => {
                                if let Some(e) = error {
                                    let _ = tx.send(AdapterEvent::Record(
                                        driver_proto::EventData::Error {
                                            message: format!(
                                                "control request {request_id} failed: {e}"
                                            ),
                                        },
                                    ));
                                }
                            }
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    // Non-UTF-8 output: skip the line, keep reading.
                    tracing::warn!("claude stdout: {e}");
                    if e.kind() != std::io::ErrorKind::InvalidData {
                        break;
                    }
                }
            }
        }
    });

    // stderr reader
    let stderr = child.stderr.take().expect("stderr piped");
    let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let tail_w = tail.clone();
    let tx = ev_tx.clone();
    let err_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            {
                let mut t = tail_w.lock().unwrap();
                if t.len() == STDERR_TAIL {
                    t.pop_front();
                }
                t.push_back(line.clone());
            }
            let _ = tx.send(AdapterEvent::Stderr(line));
        }
    });

    // waiter: Exited is always the last event
    let group_w = group.clone();
    tokio::spawn(async move {
        let status = child.wait().await;
        // Give the readers a moment to drain; a grandchild holding the pipes open must
        // not keep the session alive.
        let _ = tokio::time::timeout(Duration::from_secs(3), out_task).await;
        let _ = tokio::time::timeout(Duration::from_millis(500), err_task).await;
        group_w.lock().unwrap().kill();
        let (code, error) = match status {
            Ok(s) => {
                let code = s.code();
                let error = if s.success() {
                    None
                } else {
                    let t: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
                    Some(if t.is_empty() {
                        format!("exited with {s}")
                    } else {
                        explain_exit(t.join("\n"))
                    })
                };
                (code, error)
            }
            Err(e) => (None, Some(format!("wait failed: {e}"))),
        };
        let _ = ev_tx.send(AdapterEvent::Exited { code, error });
        let _ = exit_tx.send(true);
    });

    let handle = ClaudeProcess {
        stdin: Mutex::new(Some(in_tx)),
        group,
        next_request: AtomicU64::new(1),
        exited: exit_rx,
    };
    Ok(StartedSession {
        handle: Box::new(handle),
        events: ev_rx,
        pid,
        args,
        classifier: false,
        notices: Vec::new(),
    })
}

/// The stderr tail of a failed CLI, with a plain explanation in front for failures the
/// user can fix. CLI 2.1.302 rejects an unknown mode with
/// `Error: option '--permission-mode <mode>' argument 'x' is invalid. Allowed choices are …`.
pub fn explain_exit(stderr: String) -> String {
    let l = stderr.to_lowercase();
    if l.contains("--permission-mode") && l.contains("'auto' is invalid") {
        return format!(
            "This Claude Code version does not offer auto mode, which the classifier option needs. Update Claude Code, or turn the option off for this session or in the project settings.\n{stderr}"
        );
    }
    stderr
}

impl ClaudeProcess {
    fn write(&self, v: Value) -> CoreResult<()> {
        let guard = self.stdin.lock().unwrap();
        match guard.as_ref() {
            Some(tx) => tx
                .send(v.to_string())
                .map_err(|_| CoreError::backend("the claude process has exited")),
            None => Err(CoreError::backend("the claude process is shutting down")),
        }
    }
}

/// Stream-json user message. With images the content is a list of blocks: the text
/// (left out when empty), then one `image` block per image.
pub fn user_message(text: &str, images: &[ImageData]) -> Value {
    if images.is_empty() {
        return json!({ "type": "user", "message": { "role": "user", "content": text } });
    }
    let mut content = Vec::with_capacity(images.len() + 1);
    if !text.trim().is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    for im in images {
        content.push(json!({
            "type": "image",
            "source": { "type": "base64", "media_type": im.media_type, "data": im.data },
        }));
    }
    json!({ "type": "user", "message": { "role": "user", "content": content } })
}

/// Stream-json interrupt control request.
pub fn interrupt_request(id: u64) -> Value {
    json!({ "type": "control_request", "request_id": format!("req_{id}"), "request": { "subtype": "interrupt" } })
}

#[async_trait]
impl BackendSession for ClaudeProcess {
    async fn send(&self, text: &str, images: &[ImageData]) -> CoreResult<()> {
        self.write(user_message(text, images))
    }

    async fn interrupt(&self) -> CoreResult<()> {
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        self.write(interrupt_request(id))
    }

    async fn shutdown(&self, grace: Duration) {
        // Closing stdin lets the CLI finish and exit on its own.
        self.stdin.lock().unwrap().take();
        let mut rx = self.exited.clone();
        let wait = async {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(grace, wait).await.is_err() {
            self.kill();
        }
    }

    fn kill(&self) {
        self.stdin.lock().unwrap().take();
        self.group.lock().unwrap().kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_message_with_images_is_a_block_list() {
        let plain = user_message("hi", &[]);
        assert_eq!(plain["message"]["content"], "hi");
        let img = ImageData {
            media_type: "image/png".into(),
            data: "QUJD".into(),
        };
        let v = user_message("look", std::slice::from_ref(&img));
        let c = v["message"]["content"].as_array().unwrap();
        assert_eq!(c[0], json!({"type": "text", "text": "look"}));
        assert_eq!(
            c[1],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}})
        );
        // Image only: no empty text block.
        let v = user_message("", &[img]);
        let c = v["message"]["content"].as_array().unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["type"], "image");
    }
}
