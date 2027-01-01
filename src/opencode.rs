//! Embedded core: spawn the local `opencode serve` process and talk to
//! its HTTP API on loopback. Free models need no key from us.

use crate::acp::{AgentEvent, ImageAttachment, PermissionOption, PermissionRequest};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

pub struct EmbeddedCore {
    child: Child,
    pub base: String,
    /// Random per-start password (OPENCODE_SERVER_PASSWORD). The
    /// loopback port alone is not a boundary: any local process or
    /// web page could otherwise drive the agent. Never logged.
    password: String,
    /// Session opened for this turn (regression reuse): set by
    /// open_session, read back by the turn to persist for reuse.
    session: std::sync::Mutex<Option<String>>,
    /// Person deciding embedded permission.asked (regression):
    /// same handler ACP turns use, so GUI modal / terminal /
    /// background-decline all apply to native tools too.
    permission_handler: std::sync::Mutex<Option<
        std::sync::Arc<dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync>>>,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(4096)
}

impl EmbeddedCore {
    pub fn start(program: &Path, cwd: &Path) -> Result<Self, String> {
        Self::start_with_stop(program, cwd, &mut || false)
    }

    /// Start with Stop polled during the health wait: Stop during
    /// a slow core boot returns at once (child killed) instead of
    /// after up to 5 x 30 s of retries.
    pub fn start_with_stop(
        program: &Path,
        cwd: &Path,
        stop_source: &mut dyn FnMut() -> bool,
    ) -> Result<Self, String> {
        Self::start_with_config(program, cwd, stop_source, None)
    }

    /// Start with inline config (regression: installed plugin MCP
    /// servers for the embedded harness, same set ACP agents get).
    pub fn start_with_config(
        program: &Path,
        cwd: &Path,
        stop_source: &mut dyn FnMut() -> bool,
        config_content: Option<&str>,
    ) -> Result<Self, String> {
        // free_port drops its listener before spawn, so another
        // process can win the port in between. Retry on a fresh port
        // when the child dies early or health never answers, instead
        // of failing the turn on a lost race.
        let mut last_error = String::new();
        for _attempt in 0..5 {
            if stop_source() {
                return Err("Stopped by you.".into());
            }
            match Self::start_once(program, cwd, stop_source, config_content) {
                Ok(core) => return Ok(core),
                Err(e) if e == "Stopped by you." => return Err(e),
                Err(e) => last_error = e,
            }
        }
        Err(last_error)
    }

    fn start_once(
        program: &Path,
        cwd: &Path,
        stop_source: &mut dyn FnMut() -> bool,
        config_content: Option<&str>,
    ) -> Result<Self, String> {
        let port = free_port();
        let port_s = port.to_string();
        let password: String = crate::store::os_random_bytes(24)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut cmd = crate::harness::command_for(
            program,
            &["serve", "--hostname", "127.0.0.1", "--port", &port_s],
        );
        crate::harness::clean_env(&mut cmd);
        let mut child = cmd
            .current_dir(cwd)
            .env("OPENCODE_SERVER_PASSWORD", &password)
            // Native tools ask (regression): defaults allow most
            // tools silently, so bash/edit/webfetch never reached
            // a modal. Reads stay quiet; writes/commands ask.
            .env("OPENCODE_PERMISSION",
                 r#"{"*":"ask","read":"allow","glob":"allow","grep":"allow","list":"allow","question":"allow"}"#)
            .envs(config_content.map(|c| ("OPENCODE_CONFIG_CONTENT", c)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "Could not start the embedded core ({}): {e}. Install it with: npm install -g opencode-ai",
                    program.display()
                )
            })?;
        // Drain stdout/stderr: piped-but-unread logs deadlock the
        // server once the pipe buffer fills.
        for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
                     child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>)] {
            if let Some(mut pipe) = pipe {
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while pipe.read(&mut buf).map(|n| n > 0).unwrap_or(false) {}
                });
            }
        }
        let mut core = Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
            password,
            session: std::sync::Mutex::new(None),
            permission_handler: std::sync::Mutex::new(None),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if stop_source() {
                let _ = core.child.kill();
                let _ = core.child.wait();
                return Err("Stopped by you.".into());
            }
            if http_json_auth_timeout(
                "GET",
                &format!("{}/global/health", core.base),
                None,
                Some(&core.password),
                Duration::from_secs(3),
            )
            .is_ok()
            {
                return Ok(core);
            }
            // Died early (port taken, bad flag): fail this attempt
            // fast so start() retries on another port.
            if let Ok(Some(status)) = core.child.try_wait() {
                return Err(format!(
                    "The embedded core exited ({status}) before becoming ready. Run `opencode serve` once in a terminal to see its error, then retry."
                ));
            }
            if Instant::now() > deadline {
                return Err(
                    "The embedded core did not become ready in 30 seconds. Run `opencode serve` once in a terminal to see its error, then retry.".into(),
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn prompt(
        &self,
        model: &str,
        text: &str,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<String, String> {
        self.open_session(None)?;
        let sid = self.session_id().unwrap_or_default();
        self.message(&sid, model, text, on_event)
    }

    fn new_session(&self) -> Result<String, String> {
        let session = http_json_auth_timeout("POST", &format!("{}/session", self.base), Some(&json!({})), Some(&self.password), Duration::from_secs(10))?;
        session
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "Embedded core gave no session id. Restart the app and retry.".into())
    }

    /// Open a session for this turn, reusing `prefer` when the
    /// core still knows it (regression: sessions persist in the
    /// core's own data, so history/context survive restarts
    /// server-side instead of a fresh session every turn).
    /// Returns true when reused. A stale id falls back fresh.
    pub fn open_session(&self, prefer: Option<&str>) -> Result<bool, String> {
        if let Some(sid) = prefer.filter(|s| !s.trim().is_empty()) {
            let ok = http_json_auth_timeout(
                "GET", &format!("{}/session/{}", self.base, sid),
                None, Some(&self.password), Duration::from_secs(5),
            ).map(|v| v.get("id").and_then(|i| i.as_str()) == Some(sid))
            .unwrap_or(false);
            if ok {
                *self.session.lock().unwrap() = Some(sid.to_string());
                return Ok(true);
            }
        }
        let sid = self.new_session()?;
        *self.session.lock().unwrap() = Some(sid);
        Ok(false)
    }

    pub fn session_id(&self) -> Option<String> {
        self.session.lock().unwrap().clone()
    }

    pub fn set_permission_handler(
        &self,
        handler: std::sync::Arc<dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync>,
    ) {
        *self.permission_handler.lock().unwrap() = Some(handler);
    }

    fn permission_handler(&self) -> Option<
        std::sync::Arc<dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync>> {
        self.permission_handler.lock().unwrap().clone()
    }

    /// Steer interrupts: the message runs on a worker thread while we
    /// poll the steer queue. A steer POSTs /session/{id}/abort to cut
    /// the running generation, then sends the steer as the next message
    /// in the SAME session. If abort is unsupported the steer still
    /// lands as a follow-up, never lost.
    /// Pause (person holds the tab) aborts the generation like a
    /// steer, blocks in `wait_resume` until Done/expiry, then sends
    /// a continue follow-up in the same session.
    pub fn prompt_with_steer_followups(
        &self,
        model: &str,
        text: &str,
        on_event: &mut dyn FnMut(AgentEvent),
        steer_source: &mut dyn FnMut() -> Vec<String>,
        pause_source: &mut dyn FnMut() -> Option<String>,
        wait_resume: &mut dyn FnMut() -> bool,
        stop_source: &mut dyn FnMut() -> bool,
    ) -> Result<String, String> {
        self.prompt_with_images(model, text, &[], on_event,
            steer_source, pause_source, wait_resume, stop_source)
    }

    /// Same, with image file parts on the first message.
    pub fn prompt_with_images(
        &self,
        model: &str,
        text: &str,
        images: &[ImageAttachment],
        on_event: &mut dyn FnMut(AgentEvent),
        steer_source: &mut dyn FnMut() -> Vec<String>,
        pause_source: &mut dyn FnMut() -> Option<String>,
        wait_resume: &mut dyn FnMut() -> bool,
        stop_source: &mut dyn FnMut() -> bool,
    ) -> Result<String, String> {
        if self.session_id().is_none() {
            self.open_session(None)?;
        }
        let sid = self.session_id().unwrap_or_default();
        let (tx, rx) = std::sync::mpsc::channel();
        let base = self.base.clone();
        let (sid2, model2, text2, pw2) = (sid.clone(), model.to_string(), text.to_string(), self.password.clone());
        let images2: Vec<ImageAttachment> = images.to_vec();
        let perm2 = self.permission_handler();
        std::thread::spawn(move || {
            run_message_worker(tx, &base, &sid2, &model2, &text2, &images2, Some(&pw2), perm2);
        });
        let mut coalescer = ReasoningCoalescer::default();
        let mut pending_steers: Vec<String> = Vec::new();
        let mut pause_aborted = false;
        let mut stop_aborted = false;
        let mut stop_at: Option<std::time::Instant> = None;
        let first = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(WorkerMsg::Event(ev)) => coalescer.push(ev, on_event),
                Ok(WorkerMsg::Done(r)) => break r,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    coalescer.tick(on_event);
                    if !stop_aborted && stop_source() {
                        on_event(AgentEvent::Tool("Stopped by you. Aborting the generation...".into()));
                        stop_aborted = true;
                        stop_at = Some(std::time::Instant::now());
                        let _ = http_json_auth_timeout(
                            "POST",
                            &format!("{}/session/{sid}/abort", self.base),
                            Some(&json!({})),
                            Some(&self.password),
                            Duration::from_secs(5),
                            );
                    }
                    if let Some(at) = stop_at {
                        // Abort ignored: return anyway; dropping
                        // the core kills the server process.
                        if at.elapsed() > Duration::from_secs(5) {
                            return Err("Stopped by you.".into());
                        }
                    }
                    if !pause_aborted && !stop_aborted {
                        if let Some(reason) = pause_source() {
                            on_event(AgentEvent::Tool(format!(
                                "Paused: a person took over the browser tab ({reason}). Waiting for Done."
                            )));
                            pause_aborted = true;
                            let _ = http_json_auth_timeout(
                                "POST",
                                &format!("{}/session/{sid}/abort", self.base),
                                Some(&json!({})),
                                Some(&self.password),
                                Duration::from_secs(5),
                                );
                        }
                    }
                    let steers = if pause_aborted || stop_aborted { Vec::new() } else { steer_source() };
                    if !steers.is_empty() {
                        pending_steers.extend(steers);
                        let _ = http_json_auth_timeout(
                            "POST",
                            &format!("{}/session/{sid}/abort", self.base),
                            Some(&json!({})),
                            Some(&self.password),
                            Duration::from_secs(5),
                            );
                    }
                }
                Err(_) => break Err("Embedded core worker stopped. Restart and retry.".into()),
            }
        };
        coalescer.flush(on_event);
        let mut full = String::new();
        match first {
            Ok((text, events)) => {
                for ev in events {
                    on_event(ev);
                }
                full.push_str(&text);
            }
            // Aborted generation may error or return empty; with a steer
            // or takeover waiting that is expected, not a failure.
            Err(e) if pending_steers.is_empty() && !pause_aborted => return Err(e),
            Err(_) => {}
        }
        if stop_aborted || stop_source() {
            return Err("Stopped by you.".into());
        }
        if pause_aborted || pause_source().is_some() {
            let resumed = wait_resume();
            if stop_source() {
                return Err("Stopped by you.".into());
            }
            on_event(AgentEvent::Tool(if resumed {
                "Takeover finished. Agent resuming.".into()
            } else {
                "Takeover timed out. Agent resuming.".into()
            }));
            let more = self.message_followup(
                &sid,
                model,
                "[takeover finished] The person handled the browser tab. Re-check the page state and continue the task.",
                on_event,
                pause_source,
                wait_resume,
                stop_source,
            )?;
            full.push_str(&more);
        }
        loop {
            if pending_steers.is_empty() {
                pending_steers = steer_source();
            }
            if pending_steers.is_empty() {
                break;
            }
            if stop_source() {
                return Err("Stopped by you.".into());
            }
            for steer in std::mem::take(&mut pending_steers) {
                on_event(AgentEvent::Tool(format!("Steer applied: {steer}")));
                let more = self.message_followup(
                    &sid,
                    model,
                    &format!("[steer from user] {steer}"),
                    on_event,
                    pause_source,
                    wait_resume,
                    stop_source,
                )?;
                full.push_str(&more);
            }
        }
        if full.trim().is_empty() {
            return Err(
                "The model returned no text. Free models can be overloaded; wait a moment or pick another free model, then retry."
                    .into(),
            );
        }
        Ok(full)
    }

    fn message(
        &self,
        sid: &str,
        model: &str,
        text: &str,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<String, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (base, sid2, model2, text2, pw2) = (self.base.clone(), sid.to_string(),
            model.to_string(), text.to_string(), self.password.clone());
        let perm2 = self.permission_handler();
        std::thread::spawn(move || {
            run_message_worker(tx, &base, &sid2, &model2, &text2, &[], Some(&pw2), perm2);
        });
        let mut coalescer = ReasoningCoalescer::default();
        let (full, events) = loop {
            match rx.recv() {
                Ok(WorkerMsg::Event(ev)) => coalescer.push(ev, on_event),
                Ok(WorkerMsg::Done(r)) => break r?,
                Err(_) => return Err("Embedded core worker stopped. Restart and retry.".into()),
            }
        };
        coalescer.flush(on_event);
        for ev in events {
            on_event(ev);
        }
        if full.trim().is_empty() {
            return Err(
                "The model returned no text. Free models can be overloaded; wait a moment or pick another free model, then retry."
                    .into(),
            );
        }
        Ok(full)
    }

    /// Follow-up message (steer / takeover-continue) with the
    /// same Stop and pause handling as the first message (loop
    /// 26): previously these ran synchronously, so Stop during a
    /// steer follow-up waited out the whole generation (up to
    /// the 180 s HTTP timeout). Worker thread + abort + 5 s
    /// grace; partial text from an aborted reply is still
    /// emitted so the turn can persist it. Pause aborts, waits
    /// for Done, then continues in the same session.
    fn message_followup(
        &self,
        sid: &str,
        model: &str,
        text: &str,
        on_event: &mut dyn FnMut(AgentEvent),
        pause_source: &mut dyn FnMut() -> Option<String>,
        wait_resume: &mut dyn FnMut() -> bool,
        stop_source: &mut dyn FnMut() -> bool,
    ) -> Result<String, String> {
        let mut text = text.to_string();
        let mut full = String::new();
        loop {
            if stop_source() {
                return Err("Stopped by you.".into());
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let base = self.base.clone();
            let (sid2, model2, pw2) =
                (sid.to_string(), model.to_string(), self.password.clone());
            let text2 = text.clone();
            let perm2 = self.permission_handler();
            std::thread::spawn(move || {
                run_message_worker(tx, &base, &sid2, &model2, &text2, &[], Some(&pw2), perm2);
            });
            let mut coalescer = ReasoningCoalescer::default();
            let mut pause_aborted = false;
            let mut stop_aborted = false;
            let mut stop_at: Option<Instant> = None;
            let result = loop {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(WorkerMsg::Event(ev)) => coalescer.push(ev, on_event),
                    Ok(WorkerMsg::Done(r)) => break r,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        coalescer.tick(on_event);
                        if !stop_aborted && stop_source() {
                            on_event(AgentEvent::Tool(
                                "Stopped by you. Aborting the generation...".into()));
                            stop_aborted = true;
                            stop_at = Some(Instant::now());
                            let _ = http_json_auth_timeout(
                                "POST",
                                &format!("{}/session/{sid}/abort", self.base),
                                Some(&json!({})),
                                Some(&self.password),
                                Duration::from_secs(5),
                                );
                        }
                        if let Some(at) = stop_at {
                            if at.elapsed() > Duration::from_secs(5) {
                                return Err("Stopped by you.".into());
                            }
                        }
                        if !pause_aborted && !stop_aborted {
                            if let Some(reason) = pause_source() {
                                on_event(AgentEvent::Tool(format!(
                                    "Paused: a person took over the browser tab ({reason}). Waiting for Done."
                                )));
                                pause_aborted = true;
                                let _ = http_json_auth_timeout(
                                    "POST",
                                    &format!("{}/session/{sid}/abort", self.base),
                                    Some(&json!({})),
                                    Some(&self.password),
                                    Duration::from_secs(5),
                                    );
                            }
                        }
                    }
                    Err(_) => break Err(
                        "Embedded core worker stopped. Restart and retry.".into()),
                }
            };
            coalescer.flush(on_event);
            match result {
                Ok((chunk, events)) => {
                    for ev in events {
                        on_event(ev);
                    }
                    full.push_str(&chunk);
                }
                // Aborted for pause: expected, continue below.
                Err(_) if pause_aborted && !stop_aborted => {}
                Err(e) => return Err(if stop_aborted {
                    "Stopped by you.".into()
                } else {
                    e
                }),
            }
            if stop_aborted || stop_source() {
                return Err("Stopped by you.".into());
            }
            if pause_aborted {
                let resumed = wait_resume();
                if stop_source() {
                    return Err("Stopped by you.".into());
                }
                on_event(AgentEvent::Tool(if resumed {
                    "Takeover finished. Agent resuming.".into()
                } else {
                    "Takeover timed out. Agent resuming.".into()
                }));
                text = "[takeover finished] The person handled the browser tab. Re-check the page state and continue the task.".into();
                continue;
            }
            break;
        }
        // Empty follow-up is not a turn failure: the earlier
        // answer stands (caller checks overall emptiness).
        Ok(full)
    }
}

/// Message parts: text, then image file parts as data URLs.
pub fn message_parts(text: &str, images: &[ImageAttachment]) -> Value {
    let mut parts = vec![json!({"type": "text", "text": text})];
    for img in images {
        parts.push(json!({"type": "file", "mime": img.mime,
            "url": format!("data:{};base64,{}", img.mime, img.data_base64)}));
    }
    Value::Array(parts)
}

/// Inline config carrying installed plugin MCP servers into the
/// embedded core (regression). Input is team::mcp_servers output
/// (name/command/args/env); env values ride in the config of
/// this short-lived local process only, never logged.
pub fn mcp_config_content(servers: &[Value]) -> Option<String> {
    // Always Some (regression audit): inline config is the highest
    // layer, so permission here cannot be overridden by a
    // project/global opencode.json an agent once got edit
    // permission to write. Env var alone could lose that merge.
    let permission = json!({"*": "ask", "read": "allow",
        "glob": "allow", "grep": "allow", "list": "allow",
        "question": "allow"});
    let mut mcp = serde_json::Map::new();
    for s in servers {
        let Some(name) = s.get("name").and_then(|v| v.as_str()) else { continue };
        let Some(command) = s.get("command").and_then(|v| v.as_str()) else { continue };
        let mut argv = vec![json!(command)];
        if let Some(args) = s.get("args").and_then(|v| v.as_array()) {
            argv.extend(args.iter().cloned());
        }
        let mut env = serde_json::Map::new();
        if let Some(list) = s.get("env").and_then(|v| v.as_array()) {
            for e in list {
                if let (Some(k), Some(v)) = (
                    e.get("name").and_then(|x| x.as_str()),
                    e.get("value").and_then(|x| x.as_str())) {
                    env.insert(k.to_string(), json!(v));
                }
            }
        }
        mcp.insert(name.to_string(), json!({
            "type": "local", "command": argv,
            "environment": env, "enabled": true }));
    }
    if mcp.is_empty() {
        return Some(json!({"permission": permission}).to_string());
    }
    Some(json!({"permission": permission, "mcp": mcp}).to_string())
}

/// Worker -> turn thread messages (regression): live events stream
/// as they happen; Done carries the full text plus any events
/// that were NOT already streamed (sync fallback only), so the
/// caller never double-records.
enum WorkerMsg {
    Event(AgentEvent),
    Done(Result<(String, Vec<AgentEvent>), String>),
}

/// Reasoning deltas arrive per token; recording each one would
/// bloat chat.jsonl with thousands of rows. Coalesce into one
/// event per ~400 ms / 400 chars, flushed before any other event
/// so ordering with text/tool rows stays true.
#[derive(Default)]
struct ReasoningCoalescer {
    buf: String,
    since: Option<Instant>,
}

impl ReasoningCoalescer {
    fn push(&mut self, ev: AgentEvent, on_event: &mut dyn FnMut(AgentEvent)) {
        match ev {
            AgentEvent::Reasoning(t) => {
                if self.since.is_none() {
                    self.since = Some(Instant::now());
                }
                self.buf.push_str(&t);
                if self.buf.len() >= 400 {
                    self.flush(on_event);
                }
            }
            other => {
                self.flush(on_event);
                on_event(other);
            }
        }
    }
    fn tick(&mut self, on_event: &mut dyn FnMut(AgentEvent)) {
        if self.since.map(|t| t.elapsed() > Duration::from_millis(400)).unwrap_or(false) {
            self.flush(on_event);
        }
    }
    fn flush(&mut self, on_event: &mut dyn FnMut(AgentEvent)) {
        if !self.buf.is_empty() {
            on_event(AgentEvent::Reasoning(std::mem::take(&mut self.buf)));
        }
        self.since = None;
    }
}

fn run_message_worker(
    tx: std::sync::mpsc::Sender<WorkerMsg>,
    base: &str,
    sid: &str,
    model: &str,
    text: &str,
    images: &[ImageAttachment],
    password: Option<&str>,
    permission: Option<std::sync::Arc<
        dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync>>,
) {
    let tx2 = tx.clone();
    let mut emit = move |ev: AgentEvent| {
        let _ = tx2.send(WorkerMsg::Event(ev));
    };
    let result = match stream_message(base, sid, model, text, images, password, permission.as_deref(), &mut emit) {
        Ok(full) => Ok((full, Vec::new())),
        // Streaming never accepted the prompt (no /event or no
        // prompt_async on this core build): the sync endpoint is
        // safe, nothing was sent twice.
        Err(StreamError::NotStarted) => {
            // Sync endpoint, but permission.asked would hang it
            // (regression audit): poll GET /permission and answer
            // through the same handler while it runs.
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let poller = permission.clone().map(|handler| {
                let stop2 = stop.clone();
                let (base2, sid2) = (base.to_string(), sid.to_string());
                let pw2 = password.map(str::to_string);
                let tx3 = tx.clone();
                std::thread::spawn(move || {
                    let mut seen = std::collections::HashSet::new();
                    while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                        if let Ok(list) = http_json_auth_timeout(
                            "GET", &format!("{base2}/permission"), None,
                            pw2.as_deref(), Duration::from_secs(5)) {
                            if let Some(arr) = list.as_array() {
                                for props in arr {
                                    let pid = props.get("id")
                                        .and_then(|v| v.as_str()).unwrap_or("");
                                    if pid.is_empty() || !seen.insert(pid.to_string()) {
                                        continue;
                                    }
                                    let mut emit2 = |ev: AgentEvent| {
                                        let _ = tx3.send(WorkerMsg::Event(ev));
                                    };
                                    answer_permission(&base2, &sid2,
                                        pw2.as_deref(), props,
                                        Some(handler.as_ref()), &mut emit2);
                                }
                            }
                        }
                        std::thread::sleep(Duration::from_millis(300));
                    }
                })
            });
            let result = message_raw_images(base, sid, model, text, images, password);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = poller { let _ = h.join(); }
            result
        }
        Err(StreamError::Failed(e)) => Err(e),
    };
    let _ = tx.send(WorkerMsg::Done(result));
}

enum StreamError {
    /// Prompt provably not accepted; sync fallback is safe.
    NotStarted,
    /// Prompt may have run; never resend.
    Failed(String),
}

/// Live embedded turn (regression): subscribe to the core's SSE
/// event stream first, then prompt_async, then translate
/// part/todo/session events into AgentEvents as they arrive.
/// Before this, the sync message endpoint returned everything
/// at the end: no live text, no live Todo, tool rows were bare
/// names after the fact.
fn stream_message(
    base: &str,
    sid: &str,
    model: &str,
    text: &str,
    images: &[ImageAttachment],
    password: Option<&str>,
    permission: Option<&(dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync)>,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<String, StreamError> {
    let (mut stream, leftover, chunked) = subscribe_events(base, password)
        .map_err(|_| StreamError::NotStarted)?;
    let (provider, model_id) = split_model(model);
    let body = json!({
        "model": {"providerID": provider, "modelID": model_id},
        "parts": message_parts(text, images)
    });
    match http_json_auth_timeout(
        "POST",
        &format!("{base}/session/{sid}/prompt_async"),
        Some(&body),
        password,
        Duration::from_secs(30),
    ) {
        Ok(_) => {}
        Err(e) if e.contains("HTTP 404") || e.contains("HTTP 405")
            || e.contains("HTTP 501") => {
            return Err(StreamError::NotStarted);
        }
        Err(e) => return Err(StreamError::Failed(e)),
    }
    let mut state = StreamState::new(sid);
    let mut decoder = ChunkDecoder::new(chunked);
    let mut sse = SseParser::default();
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut total: usize = 0;
    let mut pending = leftover;
    loop {
        if !pending.is_empty() {
            let decoded = decoder.feed(&pending)
                .map_err(StreamError::Failed)?;
            pending.clear();
            total += decoded.len();
            if total > MAX_BODY_BYTES {
                return Err(StreamError::Failed(
                    "Event stream from the embedded core is too large.".into()));
            }
            for payload in sse.feed(&decoded).map_err(StreamError::Failed)? {
                if let Ok(v) = serde_json::from_str::<Value>(&payload) {
                    state.handle(&v, emit, base, password, permission);
                }
            }
            if let Some(err) = state.error.take() {
                return Err(StreamError::Failed(err));
            }
            if state.finished() {
                state.reconcile(emit);
                return Ok(state.full);
            }
        }
        if Instant::now() > deadline {
            return Err(StreamError::Failed(
                "The embedded core did not finish in 10 minutes. Stop the turn or pick another model, then retry.".into()));
        }
        // Idle seen before any activity (stale idle from before
        // the prompt): give real activity a short grace, then
        // accept the idle as the finish signal.
        if state.idle_grace_expired() {
            state.reconcile(emit);
            return Ok(state.full);
        }
        let mut buf = [0u8; 8192];
        match stream.read(&mut buf) {
            Ok(0) => {
                if state.saw_activity {
                    // Stream closed mid-turn: salvage what we
                    // have rather than resending the prompt.
                    return if state.full.trim().is_empty() {
                        Err(StreamError::Failed(
                            "The embedded core event stream closed mid-turn. Retry the message.".into()))
                    } else {
                        Ok(state.full)
                    };
                }
                return Err(StreamError::Failed(
                    "The embedded core event stream closed before answering. Retry the message.".into()));
            }
            Ok(n) => pending.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => {
                return Err(StreamError::Failed(format!(
                    "Event stream from the embedded core failed: {e}. Retry the message.")));
            }
        }
    }
}

/// GET /event with headers parsed; body bytes already read past
/// the header block are returned as leftover. Any failure here
/// happens before the prompt is sent, so sync fallback is safe.
fn subscribe_events(
    base: &str,
    password: Option<&str>,
) -> Result<(TcpStream, Vec<u8>, bool), String> {
    let rest = base.strip_prefix("http://")
        .ok_or("Only loopback http is supported here.")?;
    let hostport = rest.split('/').next().unwrap_or(rest);
    let addr: std::net::SocketAddr = hostport.parse()
        .map_err(|_| format!("Bad loopback address {hostport}."))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("Could not reach {hostport}: {e}."))?;
    stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let auth = match password {
        Some(pw) => format!(
            "Authorization: Basic {}\r\n",
            base64_encode(format!("opencode:{pw}").as_bytes())),
        None => String::new(),
    };
    let req = format!(
        "GET /event HTTP/1.1\r\nHost: {hostport}\r\nAccept: text/event-stream\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf: Vec<u8> = Vec::new();
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("Event stream headers are too large.".into());
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return Err("Event stream closed before headers.".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut => {
                // Headers must arrive promptly or we fall back.
                if buf.is_empty() {
                    return Err("Event stream did not answer.".into());
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status: u16 = head.lines().next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or("Malformed event stream reply.")?;
    if status != 200 {
        return Err(format!("Event stream answered HTTP {status}."));
    }
    // A core build without SSE may answer /event with plain JSON
    // and close; that is not a stream, fall back before sending.
    if !head.to_lowercase().contains("text/event-stream") {
        return Err("Event stream is not SSE on this core build.".into());
    }
    let chunked = head.to_lowercase()
        .contains("transfer-encoding: chunked")
        || head.to_lowercase().contains("transfer-encoding:chunked");
    Ok((stream, buf[head_end..].to_vec(), chunked))
}

/// Incremental chunked-transfer decoder (identity passes through).
struct ChunkDecoder {
    chunked: bool,
    buf: Vec<u8>,
    done: bool,
}

impl ChunkDecoder {
    fn new(chunked: bool) -> Self {
        Self { chunked, buf: Vec::new(), done: false }
    }
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        if !self.chunked {
            return Ok(bytes.to_vec());
        }
        if self.done {
            return Ok(Vec::new());
        }
        self.buf.extend_from_slice(bytes);
        if self.buf.len() > MAX_BODY_BYTES {
            return Err("Event stream chunk buffer is too large.".into());
        }
        let mut out = Vec::new();
        loop {
            let Some(pos) = find_subslice(&self.buf, b"\r\n") else { break };
            if pos > 8192 {
                return Err("Malformed chunked event stream.".into());
            }
            let size_line = String::from_utf8_lossy(&self.buf[..pos]).to_string();
            let size = usize::from_str_radix(
                size_line.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| "Malformed chunked event stream.".to_string())?;
            if size == 0 {
                self.done = true;
                self.buf.clear();
                break;
            }
            if self.buf.len() < pos + 2 + size + 2 {
                break; // wait for the rest of this chunk
            }
            if &self.buf[pos + 2 + size..pos + 2 + size + 2] != b"\r\n" {
                return Err("Malformed chunked event stream.".into());
            }
            out.extend_from_slice(&self.buf[pos + 2..pos + 2 + size]);
            self.buf.drain(..pos + 2 + size + 2);
        }
        Ok(out)
    }
}

/// SSE framing: events split on a blank line, `data:` lines join.
#[derive(Default)]
struct SseParser {
    buf: String,
}

impl SseParser {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, String> {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        if self.buf.len() > 1024 * 1024 {
            return Err("One event from the embedded core is too large.".into());
        }
        let mut out = Vec::new();
        loop {
            let split = self.buf.find("\n\n")
                .map(|p| (p, 2))
                .into_iter()
                .chain(self.buf.find("\r\n\r\n").map(|p| (p, 4)))
                .min_by_key(|(p, _)| *p);
            let Some((pos, len)) = split else { break };
            let block: String = self.buf.drain(..pos + len).collect();
            let data: Vec<&str> = block.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|l| l.strip_prefix(' ').unwrap_or(l))
                .collect();
            if !data.is_empty() {
                out.push(data.join("\n"));
            }
        }
        Ok(out)
    }
}

/// Translates core SSE events for one session into AgentEvents.
/// User-message parts (the prompt echo) never emit: parts are
/// held until their message is confirmed assistant, dropped if
/// it turns out to be the user's.
struct StreamState {
    sid: String,
    full: String,
    assistant_msgs: std::collections::HashSet<String>,
    user_msgs: std::collections::HashSet<String>,
    pending_parts: Vec<Value>,
    part_text: std::collections::HashMap<String, String>,
    part_emitted: std::collections::HashMap<String, String>,
    last_plan: Vec<(String, String)>,
    tool_status: std::collections::HashMap<String, String>,
    saw_activity: bool,
    answered_permissions: std::collections::HashSet<String>,
    idle_at: Option<Instant>,
    error: Option<String>,
}

impl StreamState {
    fn new(sid: &str) -> Self {
        Self {
            sid: sid.to_string(),
            full: String::new(),
            assistant_msgs: Default::default(),
            user_msgs: Default::default(),
            pending_parts: Vec::new(),
            part_text: Default::default(),
            part_emitted: Default::default(),
            last_plan: Vec::new(),
            tool_status: Default::default(),
            saw_activity: false,
            answered_permissions: Default::default(),
            idle_at: None,
            error: None,
        }
    }

    fn finished(&self) -> bool {
        self.idle_at.is_some() && self.saw_activity
    }
    fn idle_grace_expired(&self) -> bool {
        self.idle_at.map(|t| !self.saw_activity
            && t.elapsed() > Duration::from_secs(2)).unwrap_or(false)
    }

    fn session_matches(&self, v: &Value) -> bool {
        match v.as_str() {
            Some(s) => s == self.sid,
            None => true,
        }
    }

    fn handle(&mut self, v: &Value, emit: &mut dyn FnMut(AgentEvent),
              base: &str, password: Option<&str>,
              permission: Option<&(dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync)>) {
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let props = v.get("properties").cloned().unwrap_or(Value::Null);
        match kind {
            "message.updated" => {
                let info = props.get("info").cloned().unwrap_or(Value::Null);
                if !self.session_matches(&info["sessionID"]) {
                    return;
                }
                let id = info.get("id").and_then(|i| i.as_str()).unwrap_or("");
                match info.get("role").and_then(|r| r.as_str()) {
                    Some("assistant") => {
                        self.saw_activity = true;
                        self.assistant_msgs.insert(id.to_string());
                        let pending = std::mem::take(&mut self.pending_parts);
                        for part in pending {
                            if part.get("messageID").and_then(|m| m.as_str()) == Some(id) {
                                self.handle_part(&part, None, emit);
                            } else if !self.user_msgs.contains(
                                part.get("messageID").and_then(|m| m.as_str()).unwrap_or("")) {
                                self.pending_parts.push(part);
                            }
                        }
                        if let Some(err) = info.get("error") {
                            if !err.is_null() {
                                self.error = Some(error_text(err));
                            }
                        }
                    }
                    Some("user") => {
                        self.user_msgs.insert(id.to_string());
                        self.pending_parts.retain(|p|
                            p.get("messageID").and_then(|m| m.as_str()) != Some(id));
                    }
                    _ => {}
                }
            }
            "message.part.updated" => {
                let part = props.get("part").cloned().unwrap_or(Value::Null);
                if !self.session_matches(&part["sessionID"]) {
                    return;
                }
                let mid = part.get("messageID").and_then(|m| m.as_str()).unwrap_or("");
                if self.user_msgs.contains(mid) {
                    return;
                }
                if self.assistant_msgs.contains(mid) || mid.is_empty() {
                    self.saw_activity = true;
                    let delta = props.get("delta").and_then(|d| d.as_str())
                        .map(|d| d.to_string());
                    self.handle_part(&part, delta.as_deref(), emit);
                } else if self.pending_parts.len() < 256 {
                    self.pending_parts.push(part);
                }
            }
            "todo.updated" => {
                if !self.session_matches(&props["sessionID"]) {
                    return;
                }
                self.saw_activity = true;
                if let Some(todos) = props.get("todos") {
                    self.emit_plan(plan_entries(todos), emit);
                }
            }
            "session.status" => {
                if self.session_matches(&props["sessionID"]) {
                    match props.pointer("/status/type").and_then(|t| t.as_str()) {
                        Some("idle") => { self.idle_at = Some(Instant::now()); }
                        Some("busy") => { self.saw_activity = true; }
                        Some("retry") => {
                            let msg = props.pointer("/status/message")
                                .and_then(|m| m.as_str()).unwrap_or("retrying");
                            emit(AgentEvent::Tool(format!("Retry: {}", truncate(msg, 200))));
                        }
                        _ => {}
                    }
                }
            }
            "session.idle" => {
                if self.session_matches(&props["sessionID"]) {
                    self.idle_at = Some(Instant::now());
                }
            }
            "session.error" => {
                if self.session_matches(&props["sessionID"]) {
                    if let Some(err) = props.get("error") {
                        if !err.is_null() {
                            self.error = Some(error_text(err));
                        }
                    }
                }
            }
            "permission.asked" | "permission.updated" => {
                // Child (subagent) sessions ask too: their
                // sessionID differs, dropping it hangs the core.
                // This core process serves only this turn.
                let pid = props.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if !pid.is_empty() && !self.answered_permissions.insert(pid.to_string()) {
                    return; // duplicate asked/updated: one modal
                }
                self.saw_activity = true;
                answer_permission(base, &self.sid, password, &props, permission, emit);
            }
            "permission.replied" => {}
            _ => {}
        }
    }

    fn emit_plan(&mut self, plan: Vec<(String, String)>,
                 emit: &mut dyn FnMut(AgentEvent)) {
        // todo.updated repeats; rewriting todo.json per repeat
        // is lock churn for no change.
        if plan != self.last_plan {
            self.last_plan = plan.clone();
            emit(AgentEvent::Plan(plan));
        }
    }

    /// Final snapshot reconciliation: if a delta stream missed
    /// the tail of a text part, emit the missing suffix so the
    /// saved reply is never truncated.
    fn reconcile(&mut self, emit: &mut dyn FnMut(AgentEvent)) {
        let parts: Vec<(String, String)> = self.part_text.iter()
            .map(|(k, v)| (k.clone(), v.clone())).collect();
        for (pid, snapshot) in parts {
            let emitted = self.part_emitted.get(&pid).cloned().unwrap_or_default();
            if snapshot.len() > emitted.len() && snapshot.starts_with(&emitted)
                && self.full.ends_with(&emitted) {
                let tail = snapshot[emitted.len()..].to_string();
                if !tail.is_empty() {
                    self.full.push_str(&tail);
                    emit(AgentEvent::Text(tail));
                }
            }
        }
    }

    fn handle_part(&mut self, part: &Value, delta: Option<&str>,
                   emit: &mut dyn FnMut(AgentEvent)) {
        let kind = part.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let pid = part.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
        match kind {
            "text" | "reasoning" => {
                if part.get("synthetic").and_then(|s| s.as_bool()) == Some(true)
                    || part.get("ignored").and_then(|s| s.as_bool()) == Some(true) {
                    return;
                }
                let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                let prev = self.part_text.get(&pid).cloned().unwrap_or_default();
                let chunk: String = match delta {
                    Some(d) if !d.is_empty() => d.to_string(),
                    _ if text.starts_with(&prev) => text[prev.len()..].to_string(),
                    _ => String::new(),
                };
                self.part_text.insert(pid.clone(), text.to_string());
                if chunk.is_empty() {
                    return;
                }
                self.part_emitted.entry(pid).or_default().push_str(&chunk);
                if kind == "text" {
                    self.full.push_str(&chunk);
                    emit(AgentEvent::Text(chunk));
                } else {
                    emit(AgentEvent::Reasoning(chunk));
                }
            }
            "tool" => {
                let name = part.get("tool").and_then(|t| t.as_str()).unwrap_or("tool");
                let state = part.get("state").cloned().unwrap_or(Value::Null);
                let status = state.get("status").and_then(|s| s.as_str())
                    .unwrap_or("running").to_string();
                if self.tool_status.get(&pid) == Some(&status) {
                    return; // detail already shown for this status
                }
                self.tool_status.insert(pid, status.clone());
                if name == "todowrite" || name == "todo" {
                    if let Some(todos) = state.pointer("/input/todos") {
                        self.emit_plan(plan_entries(todos), emit);
                    }
                    return;
                }
                if name == "request_takeover" || name == "request-takeover" {
                    if status == "running" || status == "pending" {
                        let reason = state.pointer("/input/reason")
                            .and_then(|r| r.as_str()).unwrap_or("manual");
                        emit(AgentEvent::TakeoverRequest(
                            crate::acp::sanitize_takeover_reason(reason)));
                    }
                    return;
                }
                emit(AgentEvent::Tool(tool_detail(name, &state)));
            }
            "retry" => {
                let msg = part.pointer("/error/data/message")
                    .or_else(|| part.pointer("/error/message"))
                    .and_then(|m| m.as_str()).unwrap_or("retrying");
                emit(AgentEvent::Tool(format!("Retry: {}", truncate(msg, 200))));
            }
            _ => {}
        }
    }
}

/// Embedded permission modal (regression): permission.asked blocks
/// the core until POST /permission/{id}/reply once|always|reject
/// (deprecated session route as fallback). The person decides via
/// the same handler as ACP: GUI modal, terminal, or background
/// decline. No handler = reject, never silent allow. Duplicate
/// asked for one id: core re-emits on reconnect; answering twice
/// is a 404 the fallback absorbs.
fn answer_permission(
    base: &str,
    sid: &str,
    password: Option<&str>,
    props: &Value,
    permission: Option<&(dyn Fn(&PermissionRequest) -> Option<String> + Send + Sync)>,
    emit: &mut dyn FnMut(AgentEvent),
) {
    let id = props.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let title = props.get("permission")
        .or_else(|| props.get("title"))
        .and_then(|t| t.as_str()).unwrap_or("tool use");
    let patterns: Vec<String> = props.get("patterns")
        .and_then(|p| p.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let command = props.pointer("/metadata/command")
        .and_then(|c| c.as_str()).unwrap_or("");
    // Detail near-whole (modal scrolls): approving a command
    // whose tail was flattened away is not informed consent.
    let raw_detail = if !command.is_empty() {
        command.to_string()
    } else {
        patterns.join("\n")
    };
    let detail = if raw_detail.chars().count() > 2000 {
        format!("{}... [truncated]", raw_detail.chars().take(2000).collect::<String>())
    } else {
        raw_detail
    };
    // Edit permissions carry metadata.diff / filepath (regression):
    // show the +/- diff, not only the pattern list.
    let mut diff = props.get("metadata")
        .map(|m| crate::acp::edit_diff(m))
        .unwrap_or_default();
    // Target path must stay visible beside the diff even when
    // metadata.diff has no ---/+++ header of its own.
    if !diff.is_empty() {
        if let Some(fp) = props.pointer("/metadata/filepath").and_then(|v| v.as_str()) {
            if !diff.contains(fp) {
                diff = format!("--- {fp}\n+++ {fp}\n{diff}");
            }
        }
    }
    let req = PermissionRequest {
        title: truncate(title, 120),
        detail: detail.clone(),
        diff,
        options: vec![
            PermissionOption { option_id: "once".into(), name: "Allow once".into(), kind: "allow_once".into() },
            PermissionOption { option_id: "reject".into(), name: "Reject".into(), kind: "reject_once".into() },
        ],
    };
    let choice = permission.and_then(|h| h(&req));
    // No "always": its persistence scope (session/project/
    // global) is unproven, and a persisted allow would defeat
    // background decline for that pattern forever.
    let reply = match choice.as_deref() {
        Some("once") => "once",
        _ => "reject",
    };
    if id.is_empty() || id.chars().any(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')) {
        emit(AgentEvent::Tool(format!(
            "Permission request for {title} had no usable id; it was not answered.")));
        return;
    }
    let body = json!({ "reply": reply });
    let modern = http_json_auth_timeout(
        "POST", &format!("{base}/permission/{id}/reply"),
        Some(&body), password, Duration::from_secs(10));
    let mut answered = modern.is_ok();
    if !answered {
        // Older core: deprecated per-session route, response field.
        let legacy = json!({ "response": reply });
        answered = http_json_auth_timeout(
            "POST", &format!("{base}/session/{sid}/permissions/{id}"),
            Some(&legacy), password, Duration::from_secs(10)).is_ok();
    }
    // Log only what actually landed (audit: emit-before-POST
    // claimed a decision the core never received).
    emit(AgentEvent::Tool(if answered {
        format!("Permission {}: {title}{}",
            if reply == "reject" { "declined" } else { "allowed" },
            if detail.is_empty() { String::new() } else { format!(" ({detail})") })
    } else {
        format!("Permission reply for {title} did not reach the embedded core; Stop the turn and retry.")
    }));
}

fn plan_entries(todos: &Value) -> Vec<(String, String)> {
    todos.as_array().map(|arr| arr.iter().filter_map(|t| {
        let text = t.get("content").or_else(|| t.get("text"))
            .and_then(|c| c.as_str())?;
        let status = t.get("status").and_then(|s| s.as_str())
            .unwrap_or("pending");
        Some((text.to_string(), status.to_string()))
    }).collect()).unwrap_or_default()
}

fn truncate(s: &str, max: usize) -> String {
    let clean: String = s.chars()
        .map(|c| if c.is_control() { ' ' } else { c }).collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        format!("{}...", clean.chars().take(max).collect::<String>())
    }
}

/// Tool row with real detail (regression): name, status, the human
/// title or the telling input field, and an output/error tail.
/// Bare tool names told the person nothing.
fn tool_detail(name: &str, state: &Value) -> String {
    let status = state.get("status").and_then(|s| s.as_str()).unwrap_or("");
    let mut out = name.to_string();
    let title = state.get("title").and_then(|t| t.as_str()).unwrap_or("");
    let input = state.get("input").cloned().unwrap_or(Value::Null);
    let telling = ["command", "filePath", "path", "pattern", "url",
                   "query", "description", "prompt"]
        .iter()
        .find_map(|k| input.get(k).and_then(|v| v.as_str()))
        .unwrap_or("");
    let detail = if !title.is_empty() { title } else { telling };
    if !detail.is_empty() {
        out.push_str(&format!(": {}", truncate(detail, 160)));
    }
    if !status.is_empty() && status != "completed" {
        out.push_str(&format!(" ({status})"));
    }
    if status == "error" {
        if let Some(err) = state.get("error").and_then(|e| e.as_str()) {
            out.push_str(&format!(" - {}", truncate(err, 200)));
        }
    } else if status == "completed" {
        if let Some(output) = state.get("output").and_then(|o| o.as_str()) {
            let tail = truncate(output, 200);
            if !tail.is_empty() {
                out.push_str(&format!(" -> {tail}"));
            }
        }
    }
    out
}

fn error_text(err: &Value) -> String {
    let name = err.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let msg = err.pointer("/data/message")
        .or_else(|| err.get("message"))
        .and_then(|m| m.as_str()).unwrap_or("");
    if name.contains("Abort") {
        return "Stopped by you.".into();
    }
    if msg.is_empty() {
        format!("Embedded core error ({name}). Pick another model or retry.")
    } else {
        format!("Embedded core error: {}", truncate(msg, 300))
    }
}


fn message_raw_images(
    base: &str,
    sid: &str,
    model: &str,
    text: &str,
    images: &[ImageAttachment],
    password: Option<&str>,
) -> Result<(String, Vec<AgentEvent>), String> {
    let (provider, model_id) = split_model(model);
    let body = json!({
        "model": {"providerID": provider, "modelID": model_id},
        "parts": message_parts(text, images)
    });
    let reply = http_json_auth("POST", &format!("{base}/session/{sid}/message"), Some(&body), password)?;
    let events = parse_parts(&reply);
    let full = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    Ok((full, events))
}

impl Drop for EmbeddedCore {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn split_model(model: &str) -> (String, String) {
    match model.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => ("opencode".to_string(), model.to_string()),
    }
}

pub fn parse_parts(reply: &Value) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    if let Some(parts) = reply.get("parts").and_then(|v| v.as_array()) {
        for part in parts {
            let kind = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        if !t.is_empty() {
                            out.push(AgentEvent::Text(t.to_string()));
                        }
                    }
                }
                "reasoning" => {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        if !t.is_empty() {
                            out.push(AgentEvent::Reasoning(t.to_string()));
                        }
                    }
                }
                "tool" => {
                    let name = part
                        .get("tool")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool");
                    if name == "request_takeover" || name == "request-takeover" {
                        let reason = part.pointer("/state/input/reason")
                            .and_then(|v| v.as_str()).unwrap_or("manual");
                        out.push(AgentEvent::TakeoverRequest(
                            crate::acp::sanitize_takeover_reason(reason)));
                    } else if name == "todowrite" || name == "todo" {
                        if let Some(todos) = part.pointer("/state/input/todos") {
                            out.push(AgentEvent::Plan(plan_entries(todos)));
                        }
                    } else {
                        let state = part.get("state").cloned().unwrap_or(Value::Null);
                        out.push(AgentEvent::Tool(tool_detail(name, &state)));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Caps so a broken or hostile loopback server cannot grow our
/// memory without bound. Model replies fit far under the body cap.
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

/// Minimal HTTP/1.1 JSON client for loopback only. No extra dependency.
pub fn http_json(method: &str, url: &str, body: Option<&Value>) -> Result<Value, String> {
    http_json_auth(method, url, body, None)
}

/// Same client with HTTP Basic auth (user "opencode", the embedded
/// core's documented default) when a password is given.
pub fn http_json_auth(
    method: &str,
    url: &str,
    body: Option<&Value>,
    password: Option<&str>,
) -> Result<Value, String> {
    http_json_auth_timeout(method, url, body, password, Duration::from_secs(180))
}

/// Same client with a caller deadline: health/abort/session-new
/// must not hold Stop for the 180 s message timeout, and connect
/// itself is timed (a silent loopback listener otherwise blocks
/// Stop inside connect/read with no poll).
pub fn http_json_auth_timeout(
    method: &str,
    url: &str,
    body: Option<&Value>,
    password: Option<&str>,
    timeout: Duration,
) -> Result<Value, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("Only loopback http is supported here.")?;
    let (hostport, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    let addr: std::net::SocketAddr = hostport.parse()
        .map_err(|_| format!("Bad loopback address {hostport}."))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(10)))
        .map_err(|e| format!("Could not reach {hostport}: {e}. Is the core running?"))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout.min(Duration::from_secs(10)))).ok();
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let auth = match password {
        Some(pw) => format!(
            "Authorization: Basic {}\r\n",
            base64_encode(format!("opencode:{pw}").as_bytes())
        ),
        None => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let (status, body_bytes) = read_http_response(&mut stream)?;
    let decoded = String::from_utf8_lossy(&body_bytes).to_string();
    if !(200..300).contains(&status) {
        return Err(format!(
            "Embedded core answered HTTP {status}: {}. Check the model name and try again.",
            decoded.chars().take(300).collect::<String>()
        ));
    }
    if decoded.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&decoded)
        .map_err(|e| format!("Embedded core sent non-JSON: {e}. Restart and retry."))
}

/// Read one HTTP response: headers (capped), then the body by
/// chunked encoding, Content-Length, or close-delimited (no length
/// headers: body runs to EOF, which our `Connection: close` request
/// guarantees the server will do). Servers that keep the socket
/// open (Chrome DevTools) always send a length or chunked body, so
/// only the close-delimited case reads to EOF.
fn read_http_response(stream: &mut impl Read) -> Result<(u16, Vec<u8>), String> {
    let mut buf: Vec<u8> = Vec::new();
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            if pos + 4 > MAX_HEADER_BYTES {
                return Err("Reply headers from the embedded core are too large.".into());
            }
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("Reply headers from the embedded core are too large.".into());
        }
        if read_more(stream, &mut buf)? == 0 {
            return Err("Malformed reply from the embedded core.".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or("Malformed reply from the embedded core.")?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect();
    let header_values = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    let mut body: Vec<u8> = buf[head_end..].to_vec();
    if status == 204 || status == 304 {
        return Ok((status, Vec::new()));
    }
    let encodings: Vec<String> = header_values("transfer-encoding")
        .iter()
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if encodings.iter().any(|t| t == "chunked") {
        if encodings.iter().any(|t| t != "chunked" && t != "identity") {
            return Err(format!(
                "Embedded core used an unsupported transfer encoding ({}). Restart and retry.",
                encodings.join(", ")
            ));
        }
        loop {
            if let Some(decoded) = parse_chunked(&body)? {
                return Ok((status, decoded));
            }
            if body.len() > MAX_BODY_BYTES + MAX_HEADER_BYTES {
                return Err("Reply from the embedded core is too large.".into());
            }
            if read_more(stream, &mut body)? == 0 {
                return Err("Reply from the embedded core ended mid-body. Restart and retry.".into());
            }
        }
    }
    let lengths = header_values("content-length");
    if !lengths.is_empty() {
        let mut len: Option<usize> = None;
        for value in lengths {
            let parsed: usize = value
                .parse()
                .map_err(|_| "Malformed reply from the embedded core.".to_string())?;
            if len.is_some_and(|l| l != parsed) {
                return Err("Malformed reply from the embedded core.".into());
            }
            len = Some(parsed);
        }
        let len = len.unwrap();
        if len > MAX_BODY_BYTES {
            return Err("Reply from the embedded core is too large.".into());
        }
        while body.len() < len {
            if read_more(stream, &mut body)? == 0 {
                return Err("Reply from the embedded core ended mid-body. Restart and retry.".into());
            }
        }
        body.truncate(len);
        return Ok((status, body));
    }
    // Close-delimited: no length headers, body is everything to EOF.
    loop {
        if body.len() > MAX_BODY_BYTES {
            return Err("Reply from the embedded core is too large.".into());
        }
        if read_more(stream, &mut body)? == 0 {
            return Ok((status, body));
        }
    }
}

fn read_more(stream: &mut impl Read, buf: &mut Vec<u8>) -> Result<usize, String> {
    let mut chunk = [0u8; 8192];
    let n = stream.read(&mut chunk).map_err(|e| e.to_string())?;
    buf.extend_from_slice(&chunk[..n]);
    Ok(n)
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parse a chunked body. Ok(Some) when the terminal chunk and its
/// trailers are complete, Ok(None) when more bytes are needed, Err
/// on malformed or over-cap input. Handles chunk extensions
/// (`a; ext=1`) and trailer headers after the zero chunk, both of
/// which real servers send and a naive `0\r\n\r\n` search hangs on.
fn parse_chunked(b: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let malformed = || "Malformed chunked reply from the embedded core.".to_string();
    let mut out: Vec<u8> = Vec::new();
    let mut rest = b;
    loop {
        let Some(pos) = find_subslice(rest, b"\r\n") else {
            if rest.len() > 8192 {
                return Err(malformed());
            }
            return Ok(None);
        };
        let size_line = String::from_utf8_lossy(&rest[..pos]);
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| malformed())?;
        if size == 0 {
            let trailers = &rest[pos + 2..];
            // No trailers: immediate empty line. With trailers: they
            // end at the first empty line (CRLF CRLF).
            if trailers.starts_with(b"\r\n") || find_subslice(trailers, b"\r\n\r\n").is_some() {
                return Ok(Some(out));
            }
            if trailers.len() > MAX_HEADER_BYTES {
                return Err(malformed());
            }
            return Ok(None);
        }
        if size > MAX_BODY_BYTES - out.len() {
            return Err("Reply from the embedded core is too large.".into());
        }
        let after = &rest[pos + 2..];
        if after.len() < size + 2 {
            // A wrong byte where the chunk-ending CRLF must start is
            // malformed now, not "wait for more".
            if after.len() == size + 1 && after[size] != b'\r' {
                return Err(malformed());
            }
            return Ok(None);
        }
        if &after[size..size + 2] != b"\r\n" {
            return Err(malformed());
        }
        out.extend_from_slice(&after[..size]);
        rest = &after[size + 2..];
    }
}

pub fn resolve_embedded() -> Option<PathBuf> {
    crate::harness::resolve("opencode")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn splits_provider_and_model() {
        assert_eq!(
            split_model("opencode/deepseek-v4.1-flash-free"),
            ("opencode".into(), "deepseek-v4.1-flash-free".into())
        );
    }

    #[test]
    fn parses_reply_parts_in_order() {
        let reply = json!({"parts":[
            {"type":"reasoning","text":"think"},
            {"type":"tool","tool":"bash"},
            {"type":"text","text":"answer"}
        ]});
        let events = parse_parts(&reply);
        assert_eq!(events.len(), 3);
        assert_eq!(events[2], AgentEvent::Text("answer".into()));
    }

    #[test]
    fn http_json_round_trip_against_local_mock() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.contains("/session/") {
                    assert!(req.contains("Authorization: Basic b3BlbmNvZGU6c2VjcmV0"), "{req}");
                } else {
                    assert!(!req.contains("Authorization:"), "{req}");
                }
                let body = if req.contains("/session/") {
                    r#"{"parts":[{"type":"text","text":"mock-answer"}]}"#
                } else {
                    r#"{"id":"ses_mock"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://127.0.0.1:{port}");
        let session = http_json("POST", &format!("{base}/session"), Some(&json!({}))).unwrap();
        assert_eq!(session["id"], "ses_mock");
        let reply = http_json_auth(
            "POST",
            &format!("{base}/session/ses_mock/message"),
            Some(&json!({"parts":[]})),
            Some("secret"),
        )
        .unwrap();
        assert_eq!(
            parse_parts(&reply),
            vec![AgentEvent::Text("mock-answer".into())]
        );
    }
    #[cfg(unix)]
    #[test]
    fn open_session_reuses_known_and_falls_back_fresh() {
        use std::process::Command;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (status, body) = if req.starts_with("GET /session/ses_old") {
                        (200, r#"{"id":"ses_old"}"#.to_string())
                    } else if req.starts_with("GET /session/") {
                        (404, r#"{"error":"gone"}"#.to_string())
                    } else {
                        (200, r#"{"id":"ses_new"}"#.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len());
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });
        let core = EmbeddedCore {
            child: Command::new("sleep").arg("10").spawn().unwrap(),
            base: format!("http://127.0.0.1:{port}"),
            password: "test-pw".into(),
            session: std::sync::Mutex::new(None),
            permission_handler: std::sync::Mutex::new(None),
        };
        assert!(core.open_session(Some("ses_old")).unwrap(), "known session reused");
        assert_eq!(core.session_id().as_deref(), Some("ses_old"));
        assert!(!core.open_session(Some("ses_gone")).unwrap(), "stale falls back");
        assert_eq!(core.session_id().as_deref(), Some("ses_new"));
    }

    #[test]
    fn http_response_framing_close_chunked_and_length() {
        // Close-delimited: no length headers, body runs to EOF.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"id\":\"x\"}";
        let (status, body) = read_http_response(&mut std::io::Cursor::new(raw.to_vec())).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, br#"{"id":"x"}"#);

        // Chunked with extensions and trailers after the zero chunk.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    5; ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: done\r\n\r\n";
        let (status, body) = read_http_response(&mut std::io::Cursor::new(raw.to_vec())).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");

        // Chunked, no trailers.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        let (_, body) = read_http_response(&mut std::io::Cursor::new(raw.to_vec())).unwrap();
        assert_eq!(body, b"ok");

        // Content-Length, extra bytes after the body ignored.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokEXTRA";
        let (_, body) = read_http_response(&mut std::io::Cursor::new(raw.to_vec())).unwrap();
        assert_eq!(body, b"ok");

        // Truncated bodies are errors, not partial JSON.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort";
        assert!(read_http_response(&mut std::io::Cursor::new(raw.to_vec())).is_err());
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel";
        assert!(read_http_response(&mut std::io::Cursor::new(raw.to_vec())).is_err());
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nhello\r\n";
        assert!(read_http_response(&mut std::io::Cursor::new(raw.to_vec())).is_err());
    }

    #[test]
    fn http_response_caps_header_and_body() {
        // Header block over the cap.
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
        raw.extend(std::iter::repeat(b'a').take(MAX_HEADER_BYTES));
        raw.extend_from_slice(b"\r\n\r\n{}");
        let err = read_http_response(&mut std::io::Cursor::new(raw)).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        // Declared Content-Length over the cap: refused up front.
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let err = read_http_response(&mut std::io::Cursor::new(raw.into_bytes())).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        // Declared chunk size over the cap: refused up front.
        let raw = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            MAX_BODY_BYTES + 1
        );
        let err = read_http_response(&mut std::io::Cursor::new(raw.into_bytes())).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn steer_aborts_running_embedded_generation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let aborted = std::sync::Arc::new(AtomicBool::new(false));
        let flag = aborted.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let flag = flag.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if req.contains("/abort") {
                        flag.store(true, Ordering::SeqCst);
                        "{}".to_string()
                    } else if req.contains("[steer") {
                        r#"{"parts":[{"type":"text","text":"steered-answer"}]}"#.into()
                    } else if req.contains("/message") {
                        // Slow generation, cut short by abort.
                        for _ in 0..100 {
                            if flag.load(Ordering::SeqCst) { break; }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        r#"{"parts":[{"type":"text","text":"old-answer"}]}"#.into()
                    } else {
                        r#"{"id":"ses_mock"}"#.into()
                    };
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });
        let core = EmbeddedCore {
            child: Command::new("sleep").arg("10").spawn().unwrap(),
            base: format!("http://127.0.0.1:{port}"),
            password: "test-pw".into(),
            session: std::sync::Mutex::new(None),
            permission_handler: std::sync::Mutex::new(None),
        };
        let start = Instant::now();
        let mut sent = false;
        let mut steer_source = || {
            if !sent && start.elapsed() > Duration::from_millis(150) {
                sent = true;
                vec!["fokus recon".to_string()]
            } else { Vec::new() }
        };
        let answer = core.prompt_with_steer_followups(
            "opencode/free", "recon semua", &mut |_| {}, &mut steer_source,
            &mut || None, &mut || true, &mut || false,
        ).unwrap();
        assert!(aborted.load(Ordering::SeqCst), "abort was called");
        assert!(answer.contains("steered-answer"), "{answer}");
        assert!(start.elapsed() < Duration::from_secs(3), "interrupt was fast: {:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn stop_aborts_embedded_followup_and_emits_partial() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let aborted = std::sync::Arc::new(AtomicBool::new(false));
        let flag = aborted.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let flag = flag.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if req.contains("/abort") {
                        flag.store(true, Ordering::SeqCst);
                        "{}".to_string()
                    } else {
                        // Slow follow-up generation, cut by abort,
                        // returning the partial text it had.
                        for _ in 0..100 {
                            if flag.load(Ordering::SeqCst) { break; }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        r#"{"parts":[{"type":"text","text":"followup-partial"}]}"#.into()
                    };
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });
        let core = EmbeddedCore {
            child: Command::new("sleep").arg("10").spawn().unwrap(),
            base: format!("http://127.0.0.1:{port}"),
            password: "test-pw".into(),
            session: std::sync::Mutex::new(None),
            permission_handler: std::sync::Mutex::new(None),
        };
        let start = Instant::now();
        let mut events: Vec<AgentEvent> = Vec::new();
        let err = core.message_followup(
            "ses_mock", "opencode/free", "[steer from user] lanjut",
            &mut |ev| events.push(ev),
            &mut || None, &mut || true,
            &mut || start.elapsed() > Duration::from_millis(200),
        ).unwrap_err();
        assert_eq!(err, "Stopped by you.");
        assert!(aborted.load(Ordering::SeqCst), "abort was called");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Text(t) if t == "followup-partial")),
            "partial emitted for persistence: {events:?}");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }
    #[cfg(unix)]
    #[test]
    fn streams_live_text_reasoning_tool_and_todo() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let prompted = std::sync::Arc::new(AtomicBool::new(false));
        let flag = prompted.clone();
        let reply_seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let reply_flag = reply_seen.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let flag = flag.clone();
                let reply_flag = reply_flag.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    if req.contains("/permission/per_1/reply") {
                        *reply_flag.lock().unwrap() = req.clone();
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntrue");
                    } else if req.starts_with("GET /event") {
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n");
                        while !flag.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        let events = [
                            r#"{"type":"message.updated","properties":{"info":{"id":"msg_u","sessionID":"ses_mock","role":"user"}}}"#,
                            r#"{"type":"message.part.updated","properties":{"part":{"id":"p_u","messageID":"msg_u","sessionID":"ses_mock","type":"text","text":"PROMPT-ECHO"}}}"#,
                            r#"{"type":"message.updated","properties":{"info":{"id":"msg_a","sessionID":"ses_mock","role":"assistant"}}}"#,
                            r#"{"type":"message.part.updated","properties":{"part":{"id":"p_r","messageID":"msg_a","sessionID":"ses_mock","type":"reasoning","text":"cek scope"},"delta":"cek scope"}}"#,
                            r#"{"type":"todo.updated","properties":{"sessionID":"ses_mock","todos":[{"content":"recon","status":"in_progress"},{"content":"report","status":"pending"}]}}"#,
                            r#"{"type":"permission.asked","properties":{"id":"per_1","sessionID":"ses_mock","permission":"bash","patterns":["curl *"],"metadata":{"command":"curl -sI example.test"}}}"#,
                            r#"{"type":"message.part.updated","properties":{"part":{"id":"p_t","messageID":"msg_a","sessionID":"ses_mock","type":"tool","tool":"bash","state":{"status":"running","input":{"command":"curl -sI example.test"}}}}}"#,
                            r#"{"type":"message.part.updated","properties":{"part":{"id":"p_t","messageID":"msg_a","sessionID":"ses_mock","type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"curl -sI example.test"},"output":"HTTP/2 200"}}}}"#,
                            r#"{"type":"message.part.updated","properties":{"part":{"id":"p_x","messageID":"msg_a","sessionID":"ses_mock","type":"text","text":"halo "},"delta":"halo "}}"#,
                            r#"{"type":"message.part.updated","properties":{"part":{"id":"p_x","messageID":"msg_a","sessionID":"ses_mock","type":"text","text":"halo dunia"},"delta":"dunia"}}"#,
                            r#"{"type":"session.idle","properties":{"sessionID":"ses_mock"}}"#,
                        ];
                        for ev in events {
                            let data = format!("data: {ev}\n\n");
                            let chunk = format!("{:x}\r\n{data}\r\n", data.len());
                            let _ = stream.write_all(chunk.as_bytes());
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let _ = stream.write_all(b"0\r\n\r\n");
                    } else if req.contains("/prompt_async") {
                        flag.store(true, Ordering::SeqCst);
                        let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    } else {
                        let body = r#"{"id":"ses_mock"}"#;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = stream.write_all(resp.as_bytes());
                    }
                });
            }
        });
        let core = EmbeddedCore {
            child: Command::new("sleep").arg("10").spawn().unwrap(),
            base: format!("http://127.0.0.1:{port}"),
            password: "secret".into(),
            session: std::sync::Mutex::new(None),
            permission_handler: std::sync::Mutex::new(None),
        };
        core.set_permission_handler(std::sync::Arc::new(|req| {
            assert_eq!(req.title, "bash");
            assert!(req.detail.contains("curl -sI"), "{}", req.detail);
            Some("once".to_string())
        }));
        let mut events: Vec<AgentEvent> = Vec::new();
        let answer = core.prompt_with_steer_followups(
            "opencode/free", "recon", &mut |ev| events.push(ev),
            &mut || Vec::new(), &mut || None, &mut || true, &mut || false,
        ).unwrap();
        assert_eq!(answer, "halo dunia");
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Text(t) if t.contains("PROMPT-ECHO"))),
            "user echo dropped: {events:?}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Reasoning(t) if t.contains("cek scope"))),
            "reasoning live: {events:?}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Plan(p) if p.len() == 2 && p[0].1 == "in_progress")),
            "todo live: {events:?}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Tool(t) if t.contains("curl -sI") && t.contains("HTTP/2 200"))),
            "tool detail with output: {events:?}");
        let reply = reply_seen.lock().unwrap().clone();
        assert!(reply.contains("\"reply\":\"once\""), "permission reply posted: {reply}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Tool(t) if t.contains("Permission allowed: bash"))),
            "decision surfaced: {events:?}");
    }

}
