//! Built-in browser MCP server (regression): the model calls
//! browser_text / browser_screenshot mid-turn as native tools,
//! instead of only the person-typed `@browser:` prompt prefix.
//! The same binary re-invokes itself as `mcp-browser`; turn.rs
//! passes it to ACP (mcpServers) and the embedded core (inline
//! MCP config) on interactive, person-present turns only.
//!
//! Read-only on purpose: click/type/key stay with the explicit
//! `@browser:` prefix and takeover, where a person asked for
//! that exact action. Page content is untrusted input; a page
//! must not be able to talk the model into typing into the
//! agent's logged-in profile. One Chromium session lives for
//! the server's lifetime, so consecutive calls in a turn share
//! the tab (url optional after the first call).

use crate::browser::{profile_dir, validate_model_url, CdpBrowser};
use crate::store::{Agent, Store};
use serde_json::{json, Value};
use std::io::{BufRead, Write};

pub const SERVER_NAME: &str = "ineedspace-browser";

/// Per-turn lease (audit regression): not injecting the server
/// into a background turn is not enough, because a resumed
/// ACP session may keep MCP tools from the interactive turn
/// that created it, and an orphaned MCP process can outlive
/// its turn. The parent writes a lease file with a random
/// token + expiry before dispatch and deletes it when the
/// turn ends (RAII); the server checks it on every call.
pub struct LeaseGuard {
    path: std::path::PathBuf,
    token: String,
}

fn lease_path(store: &Store, agent: &Agent) -> std::path::PathBuf {
    store.agent_dir(&agent.id).join("browser-lease.json")
}

pub fn acquire_lease(store: &Store, agent: &Agent)
    -> Result<(String, LeaseGuard), String> {
    let token: String = crate::store::os_random_bytes(16)
        .iter().map(|b| format!("{b:02x}")).collect();
    let body = json!({
        "token": token,
        "expires_ms": crate::store::now_ms() + 60 * 60 * 1000,
        "paused": false,
    });
    let path = lease_path(store, agent);
    crate::store::write_atomic_private(&path, body.to_string().as_bytes())
        .map_err(|e| format!("browser lease: {e}"))?;
    Ok((token.clone(), LeaseGuard { path, token }))
}

fn lease_lock(path: &std::path::Path)
    -> Option<crate::store::FileLock> {
    crate::store::FileLock::acquire(
        &path.with_extension("lock")).ok()
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        // Only remove our own lease, never a newer turn's.
        // Under the lease lock (regression audit): a paused-flip
        // read-modify-write racing this delete resurrected a
        // dead lease for an orphan MCP process.
        let _lock = lease_lock(&self.path);
        if let Ok(text) = crate::store::read_text_guarded(&self.path, 65_536) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if v.get("token").and_then(|t| t.as_str())
                    == Some(self.token.as_str()) {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }
}

/// Flip the paused flag (takeover): the server drops its
/// Chromium on the next call so the GUI pane can open the
/// same profile for the person.
pub fn set_lease_paused(store: &Store, agent: &Agent, paused: bool) {
    let path = lease_path(store, agent);
    let _lock = lease_lock(&path);
    if let Ok(text) = crate::store::read_text_guarded(&path, 65_536) {
        if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
            v["paused"] = json!(paused);
            let _ = crate::store::write_atomic_private(
                &path, v.to_string().as_bytes());
        }
    }
}

enum LeaseCheck { Ok, Paused, Declined(String) }

fn check_lease(store: &Store, agent: &Agent,
               token: Option<&str>) -> LeaseCheck {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return LeaseCheck::Declined(
            "Browser tool declined: no turn lease.".into());
    };
    let Ok(text) = crate::store::read_text_guarded(&lease_path(store, agent), 65_536)
    else {
        return LeaseCheck::Declined(
            "Browser tool declined: the turn that owned it has ended.".into());
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return LeaseCheck::Declined(
            "Browser tool declined: lease unreadable.".into());
    };
    if v.get("token").and_then(|t| t.as_str()) != Some(token) {
        return LeaseCheck::Declined(
            "Browser tool declined: lease belongs to another turn.".into());
    }
    if v.get("expires_ms").and_then(|t| t.as_u64())
        .map(|e| (e as u128) < crate::store::now_ms()).unwrap_or(true) {
        return LeaseCheck::Declined(
            "Browser tool declined: lease expired.".into());
    }
    if v.get("paused").and_then(|t| t.as_bool()).unwrap_or(false) {
        return LeaseCheck::Paused;
    }
    LeaseCheck::Ok
}

/// Append-only audit log per agent: tool, url, ok. Never page
/// text or typed content (there is no typing tool anyway).
fn audit_log(store: &Store, agent: &Agent, tool: &str,
             url: Option<&str>, ok: bool) {
    use std::io::Write;
    let path = store.agent_dir(&agent.id).join("browser-tool.log");
    // Rotation only for a real regular file (regression):
    // metadata followed a planted symlink and rename moved
    // the link after the target had already been appended to.
    if std::fs::symlink_metadata(&path)
        .map(|m| m.is_file() && !m.file_type().is_symlink() && m.len() > 1_000_000)
        .unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    // Origin+path only: query strings carry signed tokens.
    let safe_url = url.map(|u| u.split(['?', '#']).next().unwrap_or("").to_string())
        .unwrap_or_default();
    if let Ok(mut f) = crate::store::open_append_guarded(&path) {
        let _ = writeln!(f, "{}", json!({
            "ts_ms": crate::store::now_ms(), "tool": tool,
            "url": safe_url, "ok": ok}));
    }
}

/// ACP-shaped McpServer descriptor for this agent, or None when
/// our own exe path cannot be resolved (turn continues without
/// the tool, with a note, instead of failing).
pub fn server_descriptor(store: &Store, agent: &Agent,
                         lease_token: &str) -> Option<Value> {
    let exe = self_exe()?;
    // Non-secret browser config rides explicitly: the agent
    // CLI spawns with an env allowlist, so inheriting these
    // from our process env is not guaranteed.
    let mut env = vec![
        json!({"name": "INEEDSPACE_BROWSER_PDEATH", "value": "1"}),
        json!({"name": "INEEDSPACE_BROWSER_LEASE", "value": lease_token}),
    ];
    // Explicit env (audit regression): the harness spawns with a
    // clean env, so the MCP child only gets what we name here.
    for key in ["PATH", "HOME", "USERPROFILE", "APPDATA",
                "LOCALAPPDATA", "TEMP", "TMP", "SystemRoot", "LANG",
                "INEEDSPACE_CHROME", "INEEDSPACE_BROWSER_NO_SANDBOX"] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                env.push(json!({"name": key, "value": v}));
            }
        }
    }
    Some(json!({
        "name": SERVER_NAME,
        "command": exe.to_string_lossy(),
        "args": ["mcp-browser", "--agent", agent.id,
                 "--data", store.root.to_string_lossy()],
        "env": env,
    }))
}

/// Our own binary path for re-invocation. In dev/test the
/// turn runs inside a test harness binary, not ineedspace;
/// the real binary then sits one folder up from deps/.
fn self_exe() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("INEEDSPACE_SELF_EXE") {
        let p = std::path::PathBuf::from(p);
        if p.is_file() { return Some(p); }
    }
    let exe = std::env::current_exe().ok()?;
    let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem.starts_with("ineedspace") { return Some(exe); }
    let sibling = exe.parent()?.parent()?
        .join(if cfg!(windows) { "ineedspace.exe" } else { "ineedspace" });
    if sibling.is_file() { Some(sibling) } else { Some(exe) }
}

fn tools_list() -> Value {
    let url_prop = json!({
        "type": "object",
        "properties": {
            "url": {"type": "string",
                    "description": "http(s) URL to open first. Omit to read the page already open in this agent's browser."}
        },
        "additionalProperties": false,
    });
    json!({"tools": [
        {"name": "browser_text",
         "description": "Open a URL in this agent's own browser profile (or read the page already open) and return its title, URL and visible text. Read-only.",
         "inputSchema": url_prop},
        {"name": "browser_screenshot",
         "description": "Screenshot this agent's browser viewport as a PNG image, optionally opening a URL first. Read-only.",
         "inputSchema": url_prop},
        {"name": "request_takeover",
         "description": "Ask the person to take over this agent's browser tab (captcha, 2FA, login, payment). The turn pauses, the person handles the tab and clicks Done, then you resume and must re-check the page. Call this instead of trying to solve a captcha or enter credentials yourself.",
         "inputSchema": {"type": "object",
            "properties": {"reason": {"type": "string",
                "description": "Short reason, e.g. captcha, 2fa, login, payment."}},
            "additionalProperties": false}},
    ]})
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}],
           "isError": is_error})
}

struct Session {
    browser: Option<CdpBrowser>,
    last_url: Option<String>,
    lease_token: Option<String>,
}

impl Session {
    fn ensure(&mut self, store: &Store, agent: &Agent,
              url: Option<&str>) -> Result<&mut CdpBrowser, String> {
        if self.browser.is_none() {
            let url = url.or(self.last_url.as_deref()).ok_or(
                "No page is open yet. Call again with a url.")?;
            let url = validate_model_url(url)?;
            let profile = profile_dir(&store.agent_dir(&agent.id));
            let mut b = CdpBrowser::connect(&profile, &url)
                .map_err(|e| format!(
                    "{e} (if this agent's browser pane is open, \
                     close it first: one profile, one browser)"))?;
            b.wait_loaded();
            self.last_url = Some(url.to_string());
            self.browser = Some(b);
        } else if let Some(url) = url {
            // Every navigation is model-policy checked, not
            // just the first (regression SSRF audit).
            let url = validate_model_url(url)?;
            let b = self.browser.as_mut().unwrap();
            b.navigate(&url)?;
            b.wait_loaded();
            self.last_url = Some(url);
        }
        // Redirect/popup final URL must also pass policy;
        // otherwise leave the page and refuse the read.
        let b = self.browser.as_mut().unwrap();
        b.check_popups();
        if let Ok(v) = b.eval_value("location.href") {
            if let Some(final_url) = v.as_str() {
                if final_url != "about:blank" {
                    if let Err(e) = validate_model_url(final_url) {
                        let _ = b.navigate("about:blank");
                        self.last_url = None;
                        return Err(e);
                    }
                    self.last_url = Some(final_url.to_string());
                }
            }
        }
        Ok(self.browser.as_mut().unwrap())
    }

    fn call(&mut self, store: &Store, agent: &Agent,
            name: &str, args: &Value) -> Value {
        match check_lease(store, agent, self.lease_token.as_deref()) {
            LeaseCheck::Ok => {}
            LeaseCheck::Paused => {
                // Release the profile so the person can take
                // the tab in the GUI pane; next call after
                // Done reconnects and reopens last_url.
                self.browser = None;
                audit_log(store, agent, name, None, false);
                return text_result(
                    "Browser paused: a person is taking over the tab.                      Wait for them to click Done, then call again.".into(),
                    true);
            }
            LeaseCheck::Declined(e) => {
                audit_log(store, agent, name, None, false);
                return text_result(e, true);
            }
        }
        let url = match args.get("url") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str() {
                Some(u) if !u.trim().is_empty() => Some(u),
                _ => return text_result(
                    "url must be a non-empty http(s) string.".into(), true),
            },
        };
        let result = match name {
            "browser_text" => match self.ensure(store, agent, url) {
                Ok(b) => {
                    b.check_popups();
                    match b.page_text(20_000) {
                        Ok(t) => text_result(t, false),
                        Err(e) => text_result(e, true),
                    }
                }
                Err(e) => text_result(e, true),
            },
            "browser_screenshot" => match self.ensure(store, agent, url) {
                Ok(b) => { b.check_popups(); match b.screenshot_png() {
                    Ok(png) if png.len() <= 4_000_000 => {
                        use base64::Engine;
                        let caption = b.page_text(300)
                            .unwrap_or_default();
                        json!({"content": [
                            {"type": "image", "mimeType": "image/png",
                             "data": base64::engine::general_purpose::STANDARD
                                 .encode(&png)},
                            {"type": "text", "text": caption},
                        ], "isError": false})
                    }
                    Ok(_) => text_result(
                        "Screenshot is over 4MB; use browser_text.".into(), true),
                    Err(e) => text_result(e, true),
                } },
                Err(e) => text_result(e, true),
            },
            "request_takeover" => {
                // regression: the model finally has a real tool for
                // this (before, only a title marker / dead parse).
                // Write the request where the GUI polls it; the
                // GUI pauses the turn, holds the tab for the
                // person, and Done resumes. Release our Chromium
                // first so the pane can open the same profile.
                let reason = crate::acp::sanitize_takeover_reason(
                    args.get("reason").and_then(|v| v.as_str())
                        .unwrap_or("manual"));
                self.browser = None;
                let path = store.agent_dir(&agent.id)
                    .join("takeover-request.json");
                let body = json!({"reason": reason,
                    "ts_ms": crate::store::now_ms()});
                match crate::store::write_atomic_private(
                    &path, body.to_string().as_bytes()) {
                    Ok(()) => text_result(format!(
                        "Takeover requested ({reason}). The person is being asked to handle the tab; your turn will pause and resume after they click Done. Re-check the page state when you continue."),
                        false),
                    Err(e) => text_result(format!(
                        "Takeover request could not be delivered: {e}"), true),
                }
            }
            other => text_result(format!(
                "Unknown tool '{other}'. Use browser_text, browser_screenshot, or request_takeover. \
                 Click/type/key are not model tools."),
                true),
        };
        audit_log(store, agent, name, url,
                  result.get("isError").and_then(|v| v.as_bool())
                      != Some(true));
        result
    }
}

/// One JSON-RPC message -> optional reply. Notifications
/// (no id) never get a reply.
fn handle(session: &mut Session, store: &Store, agent: &Agent,
          msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let reply = |result: Value| Some(json!({
        "jsonrpc": "2.0", "id": id, "result": result}));
    match method {
        "initialize" => {
            // Echo the client's protocol version when given:
            // MCP clients refuse a version they did not offer.
            let version = msg.pointer("/params/protocolVersion")
                .and_then(|v| v.as_str()).unwrap_or("2024-11-05");
            reply(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": "0.1.0"},
            }))
        }
        "ping" => reply(json!({})),
        "tools/list" => reply(tools_list()),
        "tools/call" => {
            let name = msg.pointer("/params/name")
                .and_then(|v| v.as_str()).unwrap_or("");
            let args = msg.pointer("/params/arguments")
                .cloned().unwrap_or_else(|| json!({}));
            reply(session.call(store, agent, name, &args))
        }
        _ => Some(json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601,
                      "message": format!("method not found: {method}")}})),
    }
}

/// Stdio MCP loop. Agent must exist in the roster; a stale id
/// exits plainly instead of serving some other agent's profile.
pub fn serve(store: &Store, agent_id: &str) -> Result<(), String> {
    let agent = store.agents_checked()
        .map_err(|e| e.to_string())?
        .into_iter().find(|a| a.id == agent_id)
        .ok_or_else(|| format!("agent {agent_id} not found"))?;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut session = Session {
        browser: None, last_url: None,
        lease_token: std::env::var("INEEDSPACE_BROWSER_LEASE").ok(),
    };
    let mut reader = stdin.lock();
    loop {
        // Capped read: a hostile/buggy client must not make
        // the server allocate an unbounded line.
        let mut line = String::new();
        let n = {
            use std::io::Read;
            reader.by_ref().take(1_000_001).read_line(&mut line)
                .map_err(|e| e.to_string())?
        };
        if n == 0 { break; }
        if line.trim().is_empty() { continue; }
        if line.len() > 1_000_000 {
            let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": -32600, "message": "request too large"}}));
            let _ = out.flush();
            // Drain the rest of the oversized line.
            if !line.ends_with('\n') {
                let mut rest = String::new();
                let _ = reader.read_line(&mut rest);
            }
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": "parse error"}}));
                let _ = out.flush();
                continue;
            }
        };
        if let Some(resp) = handle(&mut session, store, &agent, &msg) {
            writeln!(out, "{resp}").map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Store, Agent, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "ins-bmcp-{}", crate::store::now_ms()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::open(&root).unwrap();
        let agent = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
        (store, agent, root)
    }

    #[test]
    fn initialize_tools_and_errors() {
        let (store, agent, _root) = fixture();
        let (token, _lease) = acquire_lease(&store, &agent).unwrap();
        let mut s = Session { browser: None, last_url: None,
                              lease_token: Some(token) };
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-03-26"}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], SERVER_NAME);
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        let names: Vec<&str> = r["result"]["tools"].as_array().unwrap()
            .iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["browser_text", "browser_screenshot", "request_takeover"]);
        // Notification: no reply.
        assert!(handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
        // Unknown method: JSON-RPC error, not silence.
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":3,"method":"resources/list"})).unwrap();
        assert_eq!(r["error"]["code"], -32601);
        // Write actions are not model tools.
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"browser_click","arguments":{"url":"https://example.com"}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        // file:// refused before any browser launch.
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"browser_text","arguments":{"url":"file:///etc/passwd"}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap()
            .contains("http"));
        // request_takeover: real model tool, writes the request
        // file the GUI polls, reason sanitized.
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"request_takeover",
                      "arguments":{"reason":"Captcha! <b>"}}})).unwrap();
        assert_eq!(r["result"]["isError"], false, "{r}");
        let req = std::fs::read_to_string(store.agent_dir(&agent.id)
            .join("takeover-request.json")).unwrap();
        assert!(req.contains("captcha b"), "{req}");
        // No page open + no url: plain error.
        let r = handle(&mut s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"browser_text","arguments":{}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
    }

    #[test]
    fn lease_gates_every_call() {
        let (store, agent, _root) = fixture();
        let call = |s: &mut Session| handle(s, &store, &agent, &json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"browser_text","arguments":{}}})).unwrap();
        // No lease token: declined before any browser launch.
        let mut s = Session { browser: None, last_url: None,
                              lease_token: None };
        let r = call(&mut s);
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap()
            .contains("lease"));
        // Wrong token (orphan from an older turn): declined.
        let (token, lease) = acquire_lease(&store, &agent).unwrap();
        s.lease_token = Some("stale-token".into());
        assert_eq!(call(&mut s)["result"]["isError"], true);
        // Paused for takeover: declined with the pause reason.
        s.lease_token = Some(token.clone());
        set_lease_paused(&store, &agent, true);
        let r = call(&mut s);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap()
            .contains("paused"));
        set_lease_paused(&store, &agent, false);
        // Lease file gone at turn end (guard drop): declined.
        drop(lease);
        let r = call(&mut s);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap()
            .contains("ended"));
        // Audit log recorded the calls, no page text.
        let log = std::fs::read_to_string(
            store.agent_dir(&agent.id).join("browser-tool.log")).unwrap();
        assert_eq!(log.lines().count(), 4);
        assert!(log.contains("browser_text"));
    }

    #[test]
    fn descriptor_points_at_own_binary_and_agent() {
        let (store, agent, _root) = fixture();
        let d = server_descriptor(&store, &agent, "tok").unwrap();
        assert_eq!(d["name"], SERVER_NAME);
        assert_eq!(d["args"][0], "mcp-browser");
        assert_eq!(d["args"][2], agent.id);
        assert_eq!(d["args"][4], store.root.to_string_lossy().as_ref());
        assert!(d["env"].is_array());
    }
}
