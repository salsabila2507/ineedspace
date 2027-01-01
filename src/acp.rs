//! Agent Client Protocol client over stdio NDJSON JSON-RPC.
//! Spawns the CLI, it keeps its own login. We never see its credentials.

use serde_json::{json, Value};
use std::io::{BufReader, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// An agent asking a person before it acts (REA: agent_waits /
/// pending approvals). The turn blocks until the person decides,
/// the wait times out, or no person surface is attached (decline).
#[derive(Clone, Debug, PartialEq)]
pub struct PermissionRequest {
    pub title: String,
    pub detail: String,
    /// Unified-style edit diff (regression) when the tool edits a
    /// file: approving an edit from raw JSON old/new strings is
    /// not informed consent. Empty for non-edit tools.
    pub diff: String,
    pub options: Vec<PermissionOption>,
}

impl PermissionRequest {
    pub fn reject_option(&self) -> Option<&PermissionOption> {
        self.options.iter().find(|o| o.kind.starts_with("reject"))
    }
    pub fn is_allow(&self, option_id: &str) -> bool {
        self.options.iter().any(|o| o.option_id == option_id && o.kind.starts_with("allow"))
    }
}

/// Image content block for a prompt (regression): attached images
/// travel as data, not just a path the agent may not open.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageAttachment {
    pub mime: String,
    pub data_base64: String,
}

/// ACP prompt content blocks: text first, then image blocks.
pub fn prompt_blocks(text: &str, images: &[ImageAttachment]) -> Value {
    let mut blocks = vec![json!({"type": "text", "text": text})];
    for img in images {
        blocks.push(json!({"type": "image", "data": img.data_base64,
                           "mimeType": img.mime}));
    }
    Value::Array(blocks)
}

pub type PermissionHandler = Box<dyn FnMut(&PermissionRequest) -> Option<String> + Send>;

/// What the ACP handshake actually did, so the turn can tell the
/// person (resumed vs fresh, sign-in completed) instead of guessing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitOutcome {
    pub resumed: bool,
    pub authenticated_with: Option<String>,
    pub resume_error: Option<String>,
    /// Agent advertised promptCapabilities.image in initialize.
    pub image_prompt: bool,
}

/// Read one line, stopping at `cap` bytes: over-cap lines are
/// discarded up to their newline, memory stays bounded.
fn read_capped_line(
    reader: &mut impl std::io::BufRead,
    cap: usize,
) -> std::io::Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut over = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() && !over { return Ok(None); }
            break;
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(p) => (p + 1, true),
            None => (chunk.len(), false),
        };
        if !over {
            if buf.len() + take > cap {
                over = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        reader.consume(take);
        if done { break; }
    }
    if over {
        return Ok(Some(String::new())); // skipped by JSON parse
    }
    Ok(Some(String::from_utf8_lossy(&buf).trim_end().to_string()))
}

fn timeout_error(method: &str) -> String {
    format!(
        "The agent did not answer {method} in time. It may be waiting on its own sign-in; open that CLI once, sign in, then retry."
    )
}

/// The CLI closed its stdout (exited or crashed). This is NOT a
/// timeout: waiting out the full deadline would hang the turn for
/// minutes after the process is already gone, so fail fast.
fn disconnected_error(method: &str) -> String {
    format!(
        "The agent CLI exited before answering {method} (its output pipe closed). Check the CLI runs on its own, sign in there if needed, then retry."
    )
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    Text(String),
    Reasoning(String),
    Tool(String),
    Plan(Vec<(String, String)>),
    /// The agent itself asks a person to take over its browser tab
    /// (captcha / 2FA / payment / login). Reason is sanitized.
    TakeoverRequest(String),
}

/// Agent-supplied takeover reason: short plain words only, so it can
/// never smuggle markup/control text into the banner or history.
pub fn sanitize_takeover_reason(raw: &str) -> String {
    let clean: String = raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == ' ' || c == '-' { c.to_ascii_lowercase() } else { ' ' })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean: String = clean.chars().take(60).collect();
    if clean.is_empty() { "manual".into() } else { clean }
}

pub struct AcpClient {
    child: Child,
    /// Bounded queue to the stdin writer thread (regression): a CLI
    /// that never reads its stdin can no longer block the turn
    /// thread inside write() forever. send() polls this queue,
    /// honours Stop, and times out plainly.
    stdin_tx: SyncSender<String>,
    send_timeout: Duration,
    rx: Receiver<Value>,
    next_id: u64,
    pub session_id: String,
    permission_handler: Option<PermissionHandler>,
    takeover_handler: Option<Box<dyn FnMut(&str) -> bool + Send>>,
    /// Person clicked Stop: polled inside every request wait
    /// (initialize, authenticate, session/new|load, prompt), so
    /// Stop lands in ~50 ms even while the CLI is still signing
    /// in, instead of after the 30-300 s handshake deadline.
    stop_handler: Option<Box<dyn FnMut() -> bool + Send>>,
}

impl AcpClient {
    pub fn spawn(program: &Path, args: &[&str], cwd: &Path) -> Result<Self, String> {
        let mut cmd = crate::harness::command_for(program, args);
        crate::harness::clean_env(&mut cmd);
        let mut child = cmd
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "Could not start {}: {e}. Check the CLI is installed, then try again.",
                    program.display()
                )
            })?;
        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("CLI stdin unavailable".into());
            }
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("CLI stdout unavailable".into());
            }
        };
        // Bounded reader queue (regression): the line cap bounds one
        // message, this bounds how many parsed messages can pile
        // up while the turn thread is busy (permission modal,
        // takeover wait). A flooding CLI now backpressures into
        // its own stdout pipe instead of our memory. Blocking
        // send is deliberate: dropping could lose the prompt
        // response; Drop kills the CLI and closes the queue.
        let (tx, rx) = sync_channel::<Value>(256);
        std::thread::spawn(move || {
            // Capped line reader: the cap is enforced while reading,
            // so a CLI streaming gigabytes without a newline cannot
            // OOM us before a length check runs.
            let mut reader = BufReader::new(stdout);
            loop {
                match read_capped_line(&mut reader, 8_000_000) {
                    Ok(Some(line)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if tx.send(v).is_err() { break; }
                        }
                    }
                    _ => break,
                }
            }
        });
        // Drain stderr so a chatty CLI cannot deadlock on a full
        // pipe. Capped lines: one endless stderr line must not
        // allocate without bound either.
        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                while matches!(read_capped_line(&mut reader, 64 * 1024), Ok(Some(_))) {}
            });
        }
        // Writer thread owns stdin. Queue is small on purpose:
        // backpressure must surface in send(), not as unbounded
        // memory holding prompts for a CLI that never reads.
        let (stdin_tx, stdin_rx) = sync_channel::<String>(32);
        std::thread::spawn(move || {
            while let Ok(line) = stdin_rx.recv() {
                if writeln!(stdin, "{line}").is_err() || stdin.flush().is_err() {
                    break; // pipe closed: send() sees Disconnected
                }
            }
        });
        Ok(Self {
            child,
            stdin_tx,
            send_timeout: Duration::from_secs(15),
            rx,
            next_id: 1,
            session_id: String::new(),
            permission_handler: None,
            takeover_handler: None,
            stop_handler: None,
        })
    }

    /// Attach the wait-for-person surface. Without one, permission
    /// requests are declined (never auto-approved).
    pub fn set_permission_handler(&mut self, handler: PermissionHandler) {
        self.permission_handler = Some(handler);
    }

    /// Attach the agent-requested-takeover surface. Returns true
    /// when a person surface will hold the tab (turn pauses);
    /// false = nobody attached, agent is told and continues.
    pub fn set_takeover_handler(&mut self, handler: Box<dyn FnMut(&str) -> bool + Send>) {
        self.takeover_handler = Some(handler);
    }

    /// Attach the Stop flag. Checked before and during every
    /// request wait; a stopped request errors "Stopped by you."
    /// and Drop kills the CLI, so a hung sign-in cannot hold
    /// the turn slot after Stop.
    pub fn set_stop_handler(&mut self, handler: Box<dyn FnMut() -> bool + Send>) {
        self.stop_handler = Some(handler);
    }

    fn stop_requested(&mut self) -> bool {
        self.stop_handler.as_mut().map(|h| h()).unwrap_or(false)
    }

    fn send(&mut self, v: &Value) -> Result<(), String> {
        self.send_line(v.to_string(), true)
    }

    /// Queue one line for the stdin writer. Never blocks the turn
    /// thread indefinitely: Stop interrupts the wait and a CLI
    /// that stops reading fails plainly after send_timeout
    /// instead of hanging inside write() with Stop unreachable.
    fn send_line(&mut self, mut line: String, honour_stop: bool) -> Result<(), String> {
        let deadline = Instant::now() + self.send_timeout;
        loop {
            if honour_stop && self.stop_requested() {
                return Err("Stopped by you.".into());
            }
            match self.stdin_tx.try_send(line) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(back)) => {
                    line = back;
                    if Instant::now() >= deadline {
                        return Err("The agent CLI is not reading its input (its stdin pipe is full). It may be stuck on its own sign-in; open that CLI once, sign in, then retry.".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err("The agent CLI exited before answering (its input pipe closed). Check the CLI runs on its own, sign in there if needed, then retry.".into());
                }
            }
        }
    }

    /// Best-effort send that never waits: cancel must not queue
    /// behind a stuck prompt write and delay Stop.
    fn send_best_effort(&mut self, v: &Value) {
        let _ = self.stdin_tx.try_send(v.to_string());
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Value, String> {
        if self.stop_requested() {
            return Err("Stopped by you.".into());
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + timeout;
        loop {
            if self.stop_requested() {
                // Best-effort cancel when a session exists; Drop
                // kills the CLI either way.
                if !self.session_id.is_empty() {
                    self.cancel();
                }
                return Err("Stopped by you.".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(timeout_error(method));
            }
            match self.rx.recv_timeout(left.min(Duration::from_millis(50))) {
                Ok(msg) => {
                    if msg.get("method").is_none() && msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        if let Some(err) = msg.get("error") {
                            return Err(format!(
                                "The agent returned an error for {method}: {err}. Check its sign-in and model, then retry."
                            ));
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                    self.handle_incoming(&msg, on_event)?;
                }
                // Reader thread ended: stdout EOF, the CLI is gone.
                // Fail now, not at the deadline.
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(disconnected_error(method));
                }
                // 50 ms slice elapsed: loop to re-check Stop and
                // the real deadline (checked at the top).
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn handle_incoming(
        &mut self,
        msg: &Value,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), String> {
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        if method.is_empty() {
            // A response, not a request: stale/unknown responses are
            // ignored, never answered with method-not-found.
            return Ok(());
        }
        // Session-scoped messages must name THIS session exactly:
        // another session, a missing sessionId, or anything before
        // the session exists never enters history or the modal.
        if method.starts_with("session/") {
            let msg_session = msg.pointer("/params/sessionId").and_then(|v| v.as_str());
            if self.session_id.is_empty() || msg_session != Some(self.session_id.as_str()) {
                if let Some(id) = msg.get("id").cloned() {
                    let result = match method {
                        "session/request_permission" =>
                            json!({"outcome":{"outcome":"cancelled"}}),
                        "session/request_takeover" =>
                            json!({"outcome":"unavailable"}),
                        _ => {
                            self.send(&json!({"jsonrpc":"2.0","id":id,"error":{
                                "code":-32602,"message":"unknown session"}}))?;
                            return Ok(());
                        }
                    };
                    self.send(&json!({"jsonrpc":"2.0","id":id,"result":result}))?;
                }
                return Ok(());
            }
        }
        if method == "session/update" {
            if let Some(update) = msg.pointer("/params/update") {
                if let Some(ev) = parse_update(update) {
                    on_event(ev);
                }
            }
        } else if method == "session/request_permission" {
            // Wait for a person. Never auto-approve: no handler, a
            // timeout, or an unknown option id all decline.
            if let Some(id) = msg.get("id").cloned() {
                let req = parse_permission_request(msg);
                on_event(AgentEvent::Tool(format!(
                    "Permission requested: {}",
                    req.title
                )));
                let chosen = match &mut self.permission_handler {
                    Some(handler) => handler(&req),
                    None => None,
                };
                let valid = chosen.as_ref().map(|oid| {
                    req.options.iter().any(|o| &o.option_id == oid)
                }).unwrap_or(false);
                let (outcome, note) = if valid {
                    let oid = chosen.clone().unwrap();
                    let label = req.options.iter().find(|o| o.option_id == oid)
                        .map(|o| o.name.clone()).unwrap_or_else(|| oid.clone());
                    (json!({"outcome":"selected","optionId":oid}),
                     format!("Permission decided by you: {label} ({})", req.title))
                } else if let Some(reject) = req.reject_option() {
                    (json!({"outcome":"selected","optionId":reject.option_id}),
                     format!("Permission declined: {}", req.title))
                } else {
                    (json!({"outcome":"cancelled"}),
                     format!("Permission cancelled: {}", req.title))
                };
                self.send(&json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))?;
                on_event(AgentEvent::Tool(note));
            }
        } else if method == "session/request_takeover" {
            // Agent asks a person to take its tab (captcha/2FA/...).
            // The handler pauses the turn only when a person surface
            // is attached; headless the agent is told plainly.
            let reason = sanitize_takeover_reason(
                msg.pointer("/params/reason").and_then(|v| v.as_str()).unwrap_or("manual"));
            let paused = match &mut self.takeover_handler {
                Some(handler) => handler(&reason),
                None => false,
            };
            on_event(AgentEvent::TakeoverRequest(reason));
            if let Some(id) = msg.get("id").cloned() {
                self.send(&json!({"jsonrpc":"2.0","id":id,"result":{
                    "outcome": if paused { "paused" } else { "unavailable" }}}))?;
            }
        } else if let Some(id) = msg.get("id").cloned() {
            // Unknown agent-initiated request: reply method-not-found
            // instead of dropping it and hanging the agent.
            self.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("method not supported: {method}")}}))?;
        }
        Ok(())
    }

    pub fn initialize(&mut self, cwd: &Path) -> Result<(), String> {
        self.initialize_with(cwd, &[], None).map(|_| ())
    }

    /// Full ACP handshake: initialize, authenticate only if the agent
    /// actually demands it, resume a saved session via session/load
    /// when the agent advertises loadSession, else session/new.
    /// `mcp_servers` are ACP McpServer objects (name/command/args/env)
    /// handed to the agent so its tools include our installed plugins.
    pub fn initialize_with(
        &mut self,
        cwd: &Path,
        mcp_servers: &[Value],
        resume_session: Option<&str>,
    ) -> Result<InitOutcome, String> {
        let mut sink = |_| {};
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}},
                "clientInfo": {"name": "ineedspace", "version": env!("CARGO_PKG_VERSION")}
            }),
            Duration::from_secs(30),
            &mut sink,
        )?;
        if let Some(v) = init.get("protocolVersion").and_then(|v| v.as_u64()) {
            if v != 1 {
                return Err(format!(
                    "The agent speaks ACP protocol version {v}, this app speaks 1. Update the CLI or the app, then retry."));
            }
        }
        let auth_methods: Vec<String> = init
            .get("authMethods")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let can_load = init
            .pointer("/agentCapabilities/loadSession")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut outcome = InitOutcome::default();
        outcome.image_prompt = init
            .pointer("/agentCapabilities/promptCapabilities/image")
            .and_then(|v| v.as_bool()).unwrap_or(false);
        // One attempt, then (only on an auth error) authenticate with
        // the agent's own method and retry once. Authenticating up
        // front would pop a login flow even when already signed in.
        for attempt in 0..2 {
            match self.open_session(cwd, mcp_servers, resume_session, can_load, &mut sink) {
                Ok((session_id, resumed, resume_error)) => {
                    self.session_id = session_id;
                    outcome.resumed = resumed;
                    outcome.resume_error = resume_error;
                    return Ok(outcome);
                }
                Err(e) => {
                    let wants_auth = is_auth_error(&e);
                    if attempt == 0 && wants_auth && !auth_methods.is_empty() {
                        let preferred = std::env::var("INEEDSPACE_ACP_AUTH_METHOD").ok();
                        let method = preferred
                            .filter(|p| auth_methods.contains(p))
                            .unwrap_or_else(|| auth_methods[0].clone());
                        self.request(
                            "authenticate",
                            json!({"methodId": method}),
                            Duration::from_secs(300),
                            &mut sink,
                        )
                        .map_err(|ae| {
                            if ae == "Stopped by you." { ae } else {
                                format!(
                                    "The agent asked to sign in ({method}) and it did not finish: {ae}. Sign in in that CLI once, then retry."
                                )
                            }
                        })?;
                        outcome.authenticated_with = Some(method);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err("The agent could not open a session. Check its sign-in, then retry.".into())
    }

    fn open_session(
        &mut self,
        cwd: &Path,
        mcp_servers: &[Value],
        resume_session: Option<&str>,
        can_load: bool,
        sink: &mut dyn FnMut(AgentEvent),
    ) -> Result<(String, bool, Option<String>), String> {
        let mut resume_error = None;
        if let (Some(saved), true) = (resume_session.filter(|s| !s.is_empty()), can_load) {
            // Expected session during load, so its updates pass the
            // strict session filter; cleared on fallback below.
            self.session_id = saved.to_string();
            match self.request(
                "session/load",
                json!({
                    "sessionId": saved,
                    "cwd": cwd.to_string_lossy(),
                    "mcpServers": mcp_servers,
                }),
                Duration::from_secs(60),
                sink,
            ) {
                Ok(_) => return Ok((saved.to_string(), true, None)),
                Err(e) => {
                    // Auth errors must bubble up so authenticate runs;
                    // Stop must bubble too (never fall back fresh
                    // after the person said stop); a stale session
                    // just falls back to a fresh one.
                    if is_auth_error(&e) || e == "Stopped by you." {
                        return Err(e);
                    }
                    resume_error = Some(e);
                    self.session_id = String::new();
                }
            }
        }
        let result = self.request(
            "session/new",
            json!({"cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers}),
            Duration::from_secs(60),
            sink,
        )?;
        let session_id = result
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if session_id.is_empty() {
            return Err(
                "The agent started but gave no session. Check its sign-in, then retry.".into(),
            );
        }
        Ok((session_id, false, resume_error))
    }

    pub fn prompt(
        &mut self,
        text: &str,
        timeout: Duration,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<String, String> {
        let mut full = String::new();
        let mut collect = |ev: AgentEvent| {
            if let AgentEvent::Text(t) = &ev {
                full.push_str(t);
            }
            on_event(ev);
        };
        self.request(
            "session/prompt",
            json!({
                "sessionId": self.session_id,
                "prompt": prompt_blocks(text, &[])
            }),
            timeout,
            &mut collect,
        )?;
        Ok(full)
    }

    /// Prompt with live steering: while the turn runs, `steer_source` is
    /// polled and each steer text is injected as another session/prompt
    /// on the SAME session immediately, not queued for the next turn.
    /// Returns the combined agent text.
    /// `pause_source` returns Some(reason) while a person holds
    /// this agent's browser tab: the running prompt is cancelled,
    /// `wait_resume` blocks until Done/expiry, then a follow-up in
    /// the same session tells the agent to continue. Pause lands at
    /// the generation boundary, not mid tool-call.
    pub fn prompt_with_steer(
        &mut self,
        text: &str,
        timeout: Duration,
        on_event: &mut dyn FnMut(AgentEvent),
        steer_source: &mut dyn FnMut() -> Vec<String>,
        pause_source: &mut dyn FnMut() -> Option<String>,
        wait_resume: &mut dyn FnMut() -> bool,
        stop_source: &mut dyn FnMut() -> bool,
    ) -> Result<String, String> {
        self.prompt_with_steer_images(text, &[], timeout, on_event,
            steer_source, pause_source, wait_resume, stop_source)
    }

    /// Same, with image content blocks on the first prompt.
    pub fn prompt_with_steer_images(
        &mut self,
        text: &str,
        images: &[ImageAttachment],
        timeout: Duration,
        on_event: &mut dyn FnMut(AgentEvent),
        steer_source: &mut dyn FnMut() -> Vec<String>,
        pause_source: &mut dyn FnMut() -> Option<String>,
        wait_resume: &mut dyn FnMut() -> bool,
        stop_source: &mut dyn FnMut() -> bool,
    ) -> Result<String, String> {
        let mut full = String::new();
        let mut pending: Vec<(u64, bool)> = Vec::new();
        let send_prompt = |me: &mut Self, t: &str, imgs: &[ImageAttachment], pending: &mut Vec<(u64, bool)>, is_steer: bool| {
            let id = me.next_id;
            me.next_id += 1;
            // Pending only after the send lands: a failed steer send
            // left an id nobody would ever answer, hanging the turn
            // to the full deadline after the main prompt finished.
            me.send(&json!({
                "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                "params": {"sessionId": me.session_id,
                           "prompt": prompt_blocks(t, imgs)}
            }))?;
            pending.push((id, is_steer));
            Ok::<(), String>(())
        };
        send_prompt(self, text, images, &mut pending, false)?;
        let mut deadline = Instant::now() + timeout;
        let mut pause_cancelled = false;
        let mut stop_sent: Option<Instant> = None;
        while !pending.is_empty() {
            // Stop: session/cancel once, then a short grace for
            // the agent to wind down. An agent that ignores
            // cancel must not hang the turn to the deadline:
            // after grace we return and Drop kills the CLI.
            if stop_sent.is_none() && stop_source() {
                on_event(AgentEvent::Tool("Stopped by you. Cancelling the agent...".into()));
                self.cancel();
                stop_sent = Some(Instant::now());
            }
            if let Some(at) = stop_sent {
                if at.elapsed() > Duration::from_secs(5) {
                    return Err("Stopped by you.".into());
                }
            }
            if !pause_cancelled {
                if let Some(reason) = pause_source() {
                    on_event(AgentEvent::Tool(format!(
                        "Paused: a person took over the browser tab ({reason}). Waiting for Done."
                    )));
                    self.cancel();
                    pause_cancelled = true;
                }
            }
            for steer in if pause_cancelled || stop_sent.is_some() { Vec::new() } else { steer_source() } {
                on_event(AgentEvent::Tool(format!("Steer injected: {steer}")));
                // A steer send failure is reported, never fatal to
                // the main prompt already running.
                if let Err(e) = send_prompt(
                    self,
                    &format!("[steer from user while you are working] {steer}"),
                    &[],
                    &mut pending,
                    true,
                ) {
                    on_event(AgentEvent::Tool(format!("Steer could not be sent: {e}")));
                }
            }
            if Instant::now() > deadline {
                return Err(
                    "The agent did not finish in time. It may be waiting on its own sign-in; open that CLI once, sign in, then retry."
                        .into(),
                );
            }
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(msg) => {
                    // Agent-initiated requests carry a method and may
                    // reuse our ids (ids are per-direction); only a
                    // method-less message is a response to us.
                    if msg.get("method").is_none() {
                      if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                        if let Some(pos) = pending.iter().position(|(p, _)| *p == id) {
                            let (_, is_steer) = pending.remove(pos);
                            if stop_sent.is_some() && pending.is_empty() {
                                return Err("Stopped by you.".into());
                            }
                            if pause_cancelled && pending.is_empty() {
                                // Generation stopped for the takeover.
                                // Block until Done/expiry, extend the
                                // deadline by the wait, then continue
                                // in the same session.
                                let wait_start = Instant::now();
                                let resumed = wait_resume();
                                if stop_source() {
                                    return Err("Stopped by you.".into());
                                }
                                deadline += wait_start.elapsed();
                                pause_cancelled = false;
                                on_event(AgentEvent::Tool(if resumed {
                                    "Takeover finished. Agent resuming.".into()
                                } else {
                                    "Takeover timed out. Agent resuming.".into()
                                }));
                                if let Err(e) = send_prompt(
                                    self,
                                    "[takeover finished] The person handled the browser tab. Re-check the page state and continue the task.",
                                    &[],
                                    &mut pending,
                                    false,
                                ) {
                                    return Err(format!("Could not resume after takeover: {e}"));
                                }
                                continue;
                            }
                            if let Some(err) = msg.get("error") {
                                if is_steer {
                                    // Steer rejected (many agents take
                                    // one prompt at a time): main turn
                                    // result must survive.
                                    on_event(AgentEvent::Tool(format!(
                                        "Steer was not accepted by the agent ({err}); it will apply as your next message if you resend it.")));
                                    continue;
                                }
                                return Err(format!(
                                    "The agent returned an error: {err}. Check its sign-in and model, then retry."
                                ));
                            }
                            continue;
                        }
                      }
                    }
                    let mut collect = |ev: AgentEvent| {
                        if let AgentEvent::Text(t) = &ev {
                            full.push_str(t);
                        }
                        on_event(ev);
                    };
                    self.handle_incoming(&msg, &mut collect)?;
                }
                // CLI died mid-turn: fail fast instead of polling
                // steer until the (10 minute) deadline.
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(disconnected_error("session/prompt"));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Ok(full)
    }

    pub fn cancel(&mut self) {
        self.send_best_effort(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": self.session_id}
        }));
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn is_auth_error(e: &str) -> bool {
    let l = e.to_lowercase();
    ["auth required", "login required", "log in", "sign in", "unauthorized", "not authenticated", "authentication required", "authentication failed"]
        .iter().any(|k| l.contains(k))
}

/// Build a readable +/- diff from an edit-shaped tool input
/// (regression). Shapes seen in the wild: ACP toolCall.content
/// [{type:"diff",path,oldText,newText}], rawInput
/// {filePath,oldString,newString} / {path,oldText,newText} /
/// {edits:[...]}, a ready unified `diff` string, and write
/// {filePath,content} (all-added). Capped; truncation is marked
/// so nobody approves a tail they never saw.
pub fn edit_diff(tool: &Value) -> String {
    fn get<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
        keys.iter().find_map(|k| v.get(k).and_then(|x| x.as_str()))
    }
    fn render(path: &str, old: &str, new: &str, out: &mut String) {
        if !path.is_empty() {
            out.push_str(&format!("--- {path}\n+++ {path}\n"));
        }
        let old_l: Vec<&str> = old.lines().collect();
        let new_l: Vec<&str> = new.lines().collect();
        // Trim common prefix/suffix, keep 2 context lines.
        let mut pre = 0;
        while pre < old_l.len() && pre < new_l.len() && old_l[pre] == new_l[pre] { pre += 1; }
        let mut suf = 0;
        while suf < old_l.len() - pre && suf < new_l.len() - pre
            && old_l[old_l.len() - 1 - suf] == new_l[new_l.len() - 1 - suf] { suf += 1; }
        let ctx = pre.saturating_sub(2);
        for l in &old_l[ctx..pre] { out.push_str(&format!(" {l}\n")); }
        for l in &old_l[pre..old_l.len() - suf] { out.push_str(&format!("-{l}\n")); }
        for l in &new_l[pre..new_l.len() - suf] { out.push_str(&format!("+{l}\n")); }
        let tail = old_l.len() - suf;
        for l in &old_l[tail..(tail + 2).min(old_l.len())] { out.push_str(&format!(" {l}\n")); }
    }
    let mut out = String::new();
    // ACP diff content blocks on the tool call itself.
    if let Some(content) = tool.get("content").and_then(|c| c.as_array()) {
        for block in content {
            if block.get("type").and_then(|t| t.as_str()) == Some("diff") {
                render(get(block, &["path", "filePath"]).unwrap_or(""),
                    get(block, &["oldText", "oldString"]).unwrap_or(""),
                    get(block, &["newText", "newString"]).unwrap_or(""), &mut out);
            }
        }
    }
    let raw = tool.get("rawInput").unwrap_or(tool);
    if out.is_empty() {
        if let Some(d) = get(raw, &["diff"]) {
            if d.contains('\n') && (d.contains("\n+") || d.contains("\n-") || d.starts_with("---")) {
                out.push_str(d);
                if !out.ends_with('\n') { out.push('\n'); }
            }
        }
    }
    if out.is_empty() {
        let path = get(raw, &["filePath", "filepath", "file_path", "path", "file", "filename", "target"]).unwrap_or("");
        if let Some(edits) = raw.get("edits").and_then(|e| e.as_array()) {
            for e in edits {
                render(path,
                    get(e, &["oldText", "oldString", "old_string"]).unwrap_or(""),
                    get(e, &["newText", "newString", "new_string"]).unwrap_or(""), &mut out);
            }
        } else if let (Some(old), Some(new)) = (
            get(raw, &["oldString", "old_string", "oldText", "old_text"]),
            get(raw, &["newString", "new_string", "newText", "new_text"]),
        ) {
            render(path, old, new, &mut out);
        } else if let Some(content) = get(raw, &["content"]) {
            if !path.is_empty() {
                out.push_str("write file (existing content, if any, is not shown)\n");
                render(path, "", content, &mut out);
            }
        }
    }
    if out.is_empty() {
        // apply_patch shape: rawInput.patchText / patch, and
        // embedded metadata.files[] with per-file patch/diff.
        if let Some(patch) = get(raw, &["patchText", "patch"]) {
            out.push_str(patch);
            if !out.ends_with('\n') { out.push('\n'); }
        } else if let Some(files) = raw.get("files").and_then(|f| f.as_array()) {
            for f in files {
                let path = get(f, &["file", "filePath", "path"]).unwrap_or("");
                if let Some(d) = get(f, &["patch", "diff"]) {
                    if !path.is_empty() && !d.contains(path) {
                        out.push_str(&format!("--- {path}\n+++ {path}\n"));
                    }
                    out.push_str(d);
                    if !out.ends_with('\n') { out.push('\n'); }
                }
            }
        }
    }
    // Strip control/ANSI bytes: diff text is agent-supplied and
    // reaches a terminal; escape sequences must not ride along.
    out.retain(|c| c == '\n' || c == '\t' || !c.is_control());
    if out.chars().count() > 4000 {
        out = out.chars().take(4000).collect();
        out.push_str("\n[diff truncated at 4000 chars; reject if you cannot verify the full edit]\n");
    }
    out
}

pub fn parse_permission_request(msg: &Value) -> PermissionRequest {
    let tool = msg.pointer("/params/toolCall").cloned().unwrap_or(Value::Null);
    let title = tool.get("title").and_then(|v| v.as_str())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("run a tool")
        .to_string();
    let mut detail = String::new();
    if let Some(kind) = tool.get("kind").and_then(|v| v.as_str()) {
        if !kind.is_empty() { detail.push_str(kind); }
    }
    if let Some(raw) = tool.get("rawInput") {
        if !raw.is_null() {
            let text = match raw.as_str() {
                Some(t) => t.to_string(),
                None => serde_json::to_string_pretty(raw).unwrap_or_default(),
            };
            if !detail.is_empty() { detail.push_str("\n"); }
            let shown: String = text.chars().take(1200).collect();
            detail.push_str(&shown);
            if text.chars().count() > 1200 {
                detail.push_str("\n[detail truncated at 1200 chars; reject if you cannot verify the full command]");
            }
        }
    }
    let options: Vec<PermissionOption> = msg.pointer("/params/options")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|o| {
            let option_id = o.get("optionId")?.as_str()?.to_string();
            if option_id.is_empty() { return None; }
            Some(PermissionOption {
                name: o.get("name").and_then(|v| v.as_str()).unwrap_or(&option_id).to_string(),
                kind: o.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                option_id,
            })
        }).collect())
        .unwrap_or_default();
    // Duplicate optionId = spoofable buttons; keep first only.
    let mut seen = std::collections::HashSet::new();
    let options: Vec<_> = options.into_iter()
        .filter(|o| seen.insert(o.option_id.clone())).collect();
    // regression audit: title/detail/option text is agent-supplied
    // and reaches a terminal; strip control/ANSI like the diff.
    let clean = |t: &str| -> String {
        t.chars().filter(|c| *c == '\n' || *c == '\t' || !c.is_control()).collect()
    };
    let title: String = clean(&title).chars().take(200).collect();
    let detail = clean(&detail);
    let options: Vec<_> = options.into_iter().map(|mut o| {
        o.name = clean(&o.name).chars().take(80).collect();
        o.kind = clean(&o.kind).chars().take(40).collect();
        o
    }).collect();
    let diff = edit_diff(&tool);
    PermissionRequest { title, detail, diff, options }
}

pub fn parse_update(update: &Value) -> Option<AgentEvent> {
    let kind = update
        .get("sessionUpdate")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = update
        .pointer("/content/text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match kind {
        "agent_message_chunk" if !text.is_empty() => Some(AgentEvent::Text(text.to_string())),
        "agent_thought_chunk" if !text.is_empty() => {
            Some(AgentEvent::Reasoning(text.to_string()))
        }
        "tool_call" | "tool_call_update" => {
            let title = update
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            let status = update
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Agents without the extension request can still ask via
            // a tool_call titled request_takeover[: reason].
            let lower = title.to_ascii_lowercase();
            for prefix in ["request_takeover", "request-takeover", "request takeover"] {
                if let Some(rest) = lower.strip_prefix(prefix) {
                    let reason = rest.trim_start_matches([':', '-', ' ']);
                    return Some(AgentEvent::TakeoverRequest(
                        sanitize_takeover_reason(reason)));
                }
            }
            Some(AgentEvent::Tool(format!("{title} {status}").trim().to_string()))
        }
        "plan" => {
            let entries = update
                .get("entries")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|e| {
                            (
                                e.get("content")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                e.get("status")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("pending")
                                    .to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(AgentEvent::Plan(entries))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_permission_request_options_and_detail() {
        let req = parse_permission_request(&json!({
            "method":"session/request_permission",
            "params":{"sessionId":"s","toolCall":{"title":"Run shell command","kind":"execute","rawInput":{"command":"ls"}},
            "options":[{"optionId":"allow_once","name":"Allow once","kind":"allow_once"},
                       {"optionId":"reject_once","name":"Reject","kind":"reject_once"}]}
        }));
        assert_eq!(req.title, "Run shell command");
        assert!(req.detail.contains("ls"));
        assert!(req.is_allow("allow_once"));
        assert_eq!(req.reject_option().unwrap().option_id, "reject_once");
        // Missing title/options stay safe: no allow, no reject.
        let bare = parse_permission_request(&json!({"params":{}}));
        assert_eq!(bare.title, "run a tool");
        // Edit permission carries a +/- diff, not just raw JSON.
        let edit = parse_permission_request(&json!({
            "params":{"toolCall":{"title":"Edit src/main.rs","kind":"edit",
              "rawInput":{"filePath":"src/main.rs","oldString":"let a = 1;\nlet b = 2;","newString":"let a = 1;\nlet b = 3;"}},
            "options":[]}
        }));
        assert!(edit.diff.contains("--- src/main.rs"), "{}", edit.diff);
        assert!(edit.diff.contains("-let b = 2;"));
        assert!(edit.diff.contains("+let b = 3;"));
        assert!(edit.diff.contains(" let a = 1;"), "context kept: {}", edit.diff);
        // ACP diff content block shape.
        let block = parse_permission_request(&json!({
            "params":{"toolCall":{"title":"Edit","kind":"edit",
              "content":[{"type":"diff","path":"a.txt","oldText":"x","newText":"y"}]},
            "options":[]}
        }));
        assert!(block.diff.contains("-x") && block.diff.contains("+y"));
        // Non-edit stays empty.
        assert!(req.diff.is_empty());
        // apply_patch + metadata.files shapes.
        let patch = parse_permission_request(&json!({
            "params":{"toolCall":{"title":"Patch","kind":"edit",
              "rawInput":{"patchText":"*** Begin Patch\n*** Update File: a.rs\n-old\n+new\n*** End Patch"}},
            "options":[]}}));
        assert!(patch.diff.contains("-old") && patch.diff.contains("+new"));
        let files = edit_diff(&json!({"files":[{"file":"b.rs","patch":"-x\n+y"}]}));
        assert!(files.contains("--- b.rs") && files.contains("+y"));
        // ANSI/control stripped.
        let esc = edit_diff(&json!({"filePath":"c","oldString":"\u{1b}[31mred","newString":"plain"}));
        assert!(!esc.contains('\u{1b}'));
        assert!(bare.options.is_empty());
    }

    #[test]
    fn parses_text_reasoning_tool_and_plan_updates() {
        assert_eq!(
            parse_update(&json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}})),
            Some(AgentEvent::Text("hi".into()))
        );
        assert_eq!(
            parse_update(&json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"think"}})),
            Some(AgentEvent::Reasoning("think".into()))
        );
        assert!(matches!(
            parse_update(&json!({"sessionUpdate":"tool_call","title":"read file","status":"running"})),
            Some(AgentEvent::Tool(_))
        ));
        assert!(matches!(
            parse_update(&json!({"sessionUpdate":"plan","entries":[{"content":"recon","status":"pending"}]})),
            Some(AgentEvent::Plan(_))
        ));
    }

    #[test]
    fn takeover_marker_and_reason_sanitize() {
        assert_eq!(
            parse_update(&json!({"sessionUpdate":"tool_call","title":"request_takeover: Captcha! <script>","status":"pending"})),
            Some(AgentEvent::TakeoverRequest("captcha script".into())));
        assert_eq!(sanitize_takeover_reason(""), "manual");
        assert_eq!(sanitize_takeover_reason("2FA code"), "2fa code");
        assert!(sanitize_takeover_reason(&"x ".repeat(80)).chars().count() <= 60);
    }

    #[cfg(unix)]
    #[test]
    fn cli_exit_fails_fast_not_at_timeout() {
        // CLI exits immediately: request must report the disconnect
        // at once, not wait out the 30 s deadline as a "timeout".
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"),
            &["-c", "exit 0"],
            Path::new("/tmp"),
        )
        .unwrap();
        let start = Instant::now();
        let err = client
            .request("initialize", json!({}), Duration::from_secs(30), &mut |_| {})
            .unwrap_err();
        assert!(err.contains("exited"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());

        // Same mid-turn: prompt_with_steer must not poll to deadline.
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"),
            &["-c", "read line; exit 0"],
            Path::new("/tmp"),
        )
        .unwrap();
        client.session_id = "s".into();
        let start = Instant::now();
        let err = client
            .prompt_with_steer("hi", Duration::from_secs(30), &mut |_| {}, &mut || Vec::new(), &mut || None, &mut || true, &mut || false)
            .unwrap_err();
        assert!(err.contains("exited"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn stop_lands_during_initialize_and_authenticate() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // CLI that never answers initialize: Stop must cut the
        // 30 s handshake wait, not ride it out.
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::SeqCst);
        });
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"), &["-c", "exec sleep 10"], Path::new("/tmp")).unwrap();
        let flag2 = stop.clone();
        client.set_stop_handler(Box::new(move || flag2.load(Ordering::SeqCst)));
        let start = Instant::now();
        let err = client.initialize(Path::new("/tmp")).unwrap_err();
        assert_eq!(err, "Stopped by you.");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());

        // CLI answers initialize, demands auth, then hangs in
        // authenticate (300 s deadline): Stop cuts that too.
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"authMethods":[{"id":"login"}]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"auth required"}}\n' "$id"
      ;;
    *'"method":"authenticate"'*)
      exec sleep 10
      ;;
  esac
done
"#;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::SeqCst);
        });
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"), &["-c", script], Path::new("/tmp")).unwrap();
        let flag2 = stop.clone();
        client.set_stop_handler(Box::new(move || flag2.load(Ordering::SeqCst)));
        let start = Instant::now();
        let err = client.initialize(Path::new("/tmp")).unwrap_err();
        assert_eq!(err, "Stopped by you.", "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn silent_cli_still_reports_timeout() {
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"),
            &["-c", "exec sleep 5"],
            Path::new("/tmp"),
        )
        .unwrap();
        let start = Instant::now();
        let err = client
            .request("initialize", json!({}), Duration::from_millis(150), &mut |_| {})
            .unwrap_err();
        assert!(err.contains("in time"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }
    #[cfg(unix)]
    #[test]
    fn stdin_write_never_blocks_turn_thread() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // CLI never reads stdin: pipe fills, writer blocks, queue
        // fills. send() must time out plainly, not hang in write().
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"), &["-c", "exec sleep 10"], Path::new("/tmp")).unwrap();
        client.send_timeout = Duration::from_millis(300);
        let big = json!({"pad": "x".repeat(200_000)});
        let start = Instant::now();
        let mut err = String::new();
        for _ in 0..40 {
            if let Err(e) = client.send(&big) { err = e; break; }
        }
        assert!(err.contains("not reading its input"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        // cancel is best-effort: returns at once even with a full queue.
        let start = Instant::now();
        client.cancel();
        assert!(start.elapsed() < Duration::from_millis(200), "{:?}", start.elapsed());
        drop(client);

        // Stop interrupts a send waiting on the full queue.
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let mut client = AcpClient::spawn(
            Path::new("/bin/sh"), &["-c", "exec sleep 10"], Path::new("/tmp")).unwrap();
        client.send_timeout = Duration::from_secs(30);
        let flag = stop.clone();
        client.set_stop_handler(Box::new(move || flag.load(Ordering::SeqCst)));
        let big = json!({"pad": "x".repeat(200_000)});
        // Fill pipe + queue without blocking: each send succeeds
        // until the queue is full; the next would wait 30 s.
        let mut filled = 0;
        client.send_timeout = Duration::from_millis(200);
        for _ in 0..40 {
            if client.send(&big).is_err() { break; }
            filled += 1;
        }
        assert!(filled > 0 && filled < 40, "filled={filled}");
        client.send_timeout = Duration::from_secs(30);
        let flag = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        let err = client.send(&big).unwrap_err();
        assert_eq!(err, "Stopped by you.");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }
}
