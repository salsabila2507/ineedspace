//! Per-agent browser state plus human takeover.
//! Takeover is a state, not an error: the agent pauses, the person takes
//! the same tab, clicks Done, the agent resumes. While held, agent input
//! tools are refused as paused; read tools stay allowed. Only the owner
//! who claimed the tab can finish it, and it times out on its own.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Handoff {
    pub reason: String,
    pub url: String,
    pub owner: String,
    pub deadline: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct BrowserState {
    pub url: String,
    pub title: String,
    pub handoff: Option<Handoff>,
}

impl BrowserState {
    pub fn start_handoff(
        &mut self,
        reason: &str,
        owner: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        // Empty owner would let finish_handoff("") succeed for
        // anyone; zero timeout creates an already-dead takeover.
        if owner.trim().is_empty() || reason.trim().is_empty() {
            return Err("Takeover needs a reason and an owner.".into());
        }
        if timeout.is_zero() || timeout > Duration::from_secs(24 * 3600) {
            return Err("Takeover timeout must be between 1 second and 24 hours.".into());
        }
        if self.handoff_active() {
            return Err("A takeover is already active for this agent.".into());
        }
        self.handoff = Some(Handoff {
            reason: reason.trim().to_string(),
            url: self.url.clone(),
            owner: owner.trim().to_string(),
            deadline: Instant::now() + timeout,
        });
        Ok(())
    }

    pub fn handoff_active(&mut self) -> bool {
        if let Some(h) = &self.handoff {
            if Instant::now() >= h.deadline {
                self.handoff = None;
                return false;
            }
            return true;
        }
        false
    }

    pub fn finish_handoff(&mut self, owner: &str) -> Result<String, String> {
        if !self.handoff_active() {
            return Err("No takeover is active.".into());
        }
        let h = self.handoff.take().unwrap();
        if h.owner != owner.trim() {
            self.handoff = Some(h);
            return Err("Only the person who claimed this tab can finish it.".into());
        }
        Ok(h.reason)
    }

    /// Seconds left before the takeover expires on its own.
    pub fn handoff_left_secs(&mut self) -> u64 {
        if !self.handoff_active() { return 0; }
        self.handoff.as_ref()
            .map(|h| h.deadline.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0)
    }

    /// Input tools (click/type/press/scroll/eval) call this first.
    pub fn guard_input(&mut self) -> Result<(), String> {
        if self.handoff_active() {
            let reason = self
                .handoff
                .as_ref()
                .map(|h| h.reason.clone())
                .unwrap_or_default();
            return Err(serde_json::json!({"paused": true, "reason": reason}).to_string());
        }
        Ok(())
    }

    /// Read tools (snapshot/text/status) are always allowed.
    pub fn guard_read(&mut self) -> Result<(), String> {
        let _ = self.handoff_active();
        Ok(())
    }
}

/// Each agent owns its browser profile folder; switching agents must
/// never show another agent's logged-in tab.
pub fn profile_dir(agent_dir: &std::path::Path) -> std::path::PathBuf {
    agent_dir.join("browser-profile")
}

/// Session lock for one agent profile, held for the whole
/// CdpBrowser lifetime: pane, @browser tool, and browser MCP in
/// any process cannot drive the same logged-in profile at once,
/// and a second connect fails plainly instead of racing the
/// Chromium singleton. Sibling of the profile folder so Chromium
/// never sees it.
pub fn profile_lock_path(profile_dir: &std::path::Path) -> std::path::PathBuf {
    match profile_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("browser.lock"),
        _ => profile_dir.join("browser.lock"),
    }
}

/// Parse Chromium's DevToolsActivePort file ("<port>\n<ws path>").
/// The port is OS-assigned at launch (port 0), so no other browser
/// can already own it. Anything but a canonical port is refused.
pub fn parse_devtools_active_port(text: &str) -> Option<u16> {
    let first = text.lines().next()?.trim();
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit())
        || (first.len() > 1 && first.starts_with('0')) {
        return None;
    }
    match first.parse::<u16>() {
        Ok(p) if p > 0 => Some(p),
        _ => None,
    }
}

/// A free loopback port. CdpBrowser::connect no longer uses this:
/// probing a port, dropping the listener, then launching Chromium
/// on it is a cross-process race (another process can take the port
/// in between and the second browser attaches to the first one's
/// profile). Connect now launches with --remote-debugging-port=0
/// and reads the OS-assigned port from DevToolsActivePort. Kept
/// for callers that need a probe port for their own listener.
pub fn free_port() -> Result<u16, String> {
    // The probe listener is dropped before Chromium binds, so two
    // agents asking in the same process could be handed the SAME
    // port and the second would attach to the first agent's browser
    // (its logged-in profile). Reserve every handed-out port for
    // the life of the process; ports are plentiful, sessions are not.
    static RESERVED: std::sync::Mutex<Option<std::collections::HashSet<u16>>> =
        std::sync::Mutex::new(None);
    for _ in 0..64 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("No free local port for the browser: {e}"))?;
        let port = listener.local_addr().map(|a| a.port()).map_err(|e| e.to_string())?;
        drop(listener);
        let mut set = RESERVED.lock().unwrap();
        if set.get_or_insert_with(Default::default).insert(port) {
            return Ok(port);
        }
    }
    Err("No free local port for the browser. Close a browser pane and retry.".into())
}

/// Kill and reap a spawned browser. Every connect error path must
/// run this: a leaked Chromium keeps the agent profile locked and
/// the next connect fails for a confusing reason.
pub fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The webSocketDebuggerUrl comes from the debug endpoint's JSON, so
/// it is data, not trust: it must be a plain ws:// URL on loopback
/// at exactly the port we launched. Anything else (another host,
/// another port, credentials, wss) is refused before connecting.
pub fn validate_cdp_ws_url(url: &str, expected_port: u16) -> Result<(), String> {
    let err = || {
        format!(
            "The browser reported an unexpected debug address ({url}). Close other copies and retry."
        )
    };
    if url.chars().any(|c| c.is_control() || c == ' ' || c == '?' || c == '#') {
        return Err(err());
    }
    let rest = url.strip_prefix("ws://").ok_or_else(err)?;
    let (authority, _path) = match rest.split_once('/') {
        Some((a, p)) => (a, p),
        None => (rest, ""),
    };
    if authority.contains('@') || authority.is_empty() {
        return Err(err());
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, tail) = v6.split_once(']').ok_or_else(err)?;
        let port = tail.strip_prefix(':').ok_or_else(err)?;
        (host, port)
    } else {
        authority.rsplit_once(':').ok_or_else(err)?
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err(err());
    }
    // Canonical decimal only: "+19333"/"019333" are not addresses
    // Chromium reports, treat them as somebody else's endpoint.
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit())
        || (port.len() > 1 && port.starts_with('0'))
        || port.parse::<u16>().ok() != Some(expected_port) {
        return Err(err());
    }
    Ok(())
}

pub fn find_chromium() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("INEEDSPACE_CHROME") {
        let p = std::path::PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
    ] {
        if let Some(p) = crate::harness::resolve(name) {
            return Some(p);
        }
    }
    for cand in ["/usr/bin/chromium", "/usr/bin/google-chrome",
                 "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                 "/Applications/Chromium.app/Contents/MacOS/Chromium",
                 "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"] {
        let p = std::path::PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    if cfg!(windows) {
        for base in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Ok(dir) = std::env::var(base) {
                let cand = std::path::PathBuf::from(&dir)
                    .join("Google")
                    .join("Chrome")
                    .join("Application")
                    .join("chrome.exe");
                if cand.is_file() {
                    return Some(cand);
                }
                // Edge ships with Windows: a machine with no
                // Chrome still has a Chromium browser for the pane.
                let cand = std::path::PathBuf::from(&dir)
                    .join("Microsoft")
                    .join("Edge")
                    .join("Application")
                    .join("msedge.exe");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Launch a dedicated Chromium profile for one agent with CDP on loopback.
pub fn launch_agent_browser(
    profile_dir: &std::path::Path,
    port: u16,
    headless: bool,
) -> Result<Child, String> {
    let exe = find_chromium().ok_or(
        "No Chromium or Chrome found. Install Chrome, then reopen the browser pane.",
    )?;
    std::fs::create_dir_all(profile_dir).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    // regression audit: Chromium inherited the whole parent env,
    // including every plugin secret and the browser lease token.
    crate::harness::clean_env(&mut cmd);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--disable-gpu")
        .arg("--disable-dev-shm-usage")
        .arg("--window-size=480,720")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if headless {
        cmd.arg("--headless=new");
    }
    // Chromium sandbox stays ON for a normal desktop user. It only
    // comes off when it cannot work at all: running as root (Linux
    // containers/CI, Chromium refuses) or the owner explicitly sets
    // INEEDSPACE_BROWSER_NO_SANDBOX=1.
    if sandbox_disabled() {
        cmd.arg("--no-sandbox");
    }
    // Die with the parent (regression): the browser MCP server
    // is killed by the agent harness at session end, and an
    // orphaned Chromium would hold the profile lock forever.
    // PR_SET_PDEATHSIG covers SIGKILL of the parent, where
    // Drop never runs. Linux only; elsewhere Drop handles it.
    // Only when the parent is a dedicated server process:
    // PDEATHSIG fires on the creating THREAD's death, and
    // the GUI connects on a worker thread that then exits.
    #[cfg(target_os = "linux")]
    if std::env::var("INEEDSPACE_BROWSER_PDEATH").ok().as_deref() == Some("1") {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                extern "C" { fn prctl(option: i32, arg2: usize) -> i32; }
                // PR_SET_PDEATHSIG = 1, SIGTERM = 15.
                prctl(1, 15);
                Ok(())
            });
        }
    }
    crate::child::no_window(&mut cmd)
        .spawn()
        .map_err(|e| format!("Could not launch the browser: {e}. Close other copies and retry."))
}

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(1).map(String::from))
            })
            .map(|uid| uid == "0")
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub fn sandbox_disabled() -> bool {
    sandbox_disabled_for(
        running_as_root(),
        std::env::var("INEEDSPACE_BROWSER_NO_SANDBOX").ok().as_deref(),
    )
}

fn sandbox_disabled_for(is_root: bool, override_env: Option<&str>) -> bool {
    is_root || override_env == Some("1")
}

pub fn cdp_version(port: u16) -> Result<serde_json::Value, String> {
    // Short probe timeout: http_json's 180 s would blow the 20 s
    // connect deadline on one stalled response (audit regression).
    crate::opencode::http_json_auth_timeout(
        "GET",
        &format!("http://127.0.0.1:{port}/json/version"),
        None, None, Duration::from_secs(2),
    )
}

/// One page target in the agent browser (main tab or popup).
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserTarget {
    pub id: String,
    pub title: String,
    pub url: String,
    pub ws_url: String,
}

/// Page targets only, from /json/list JSON. Pure for tests.
pub fn parse_targets(list: &serde_json::Value) -> Vec<BrowserTarget> {
    list.as_array().map(|a| a.iter().filter_map(|t| {
        if t.get("type").and_then(|v| v.as_str()) != Some("page") { return None; }
        Some(BrowserTarget {
            id: t.get("id").and_then(|v| v.as_str())?.to_string(),
            title: t.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            url: t.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            ws_url: t.get("webSocketDebuggerUrl").and_then(|v| v.as_str())?.to_string(),
        })
    }).collect()).unwrap_or_default()
}

fn list_targets(port: u16) -> Result<Vec<BrowserTarget>, String> {
    let list = crate::opencode::http_json_auth_timeout(
        "GET", &format!("http://127.0.0.1:{port}/json/list"),
        None, None, Duration::from_secs(2))?;
    Ok(parse_targets(&list))
}

/// Live CDP session: screencast frames in, takeover input out.
/// The pane renders `frame` (RGBA); clicks and typing are forwarded
/// only while a human holds the takeover, the agent stays paused.
/// Only plain http/https pages (or about:blank) open in the pane:
/// no file:/data:/javascript:, no embedded credentials (they would
/// sit in the pane URL and history), no whitespace/control smuggling.
pub fn validate_navigate_url(url: &str) -> Result<String, String> {
    let u = url.trim();
    if u == "about:blank" { return Ok(u.to_string()); }
    if u.chars().any(|c| c.is_control() || c == ' ') {
        return Err(format!("That address has spaces or control characters: {u}"));
    }
    let lower = u.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://").map(|_| &u[8..])
        .or_else(|| lower.strip_prefix("http://").map(|_| &u[7..]))
        .ok_or_else(|| format!("Only http/https pages can open in the pane, not: {u}"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("That address has no host or embeds credentials: {u}"));
    }
    Ok(u.to_string())
}

/// Model-tool URL policy (regression): the model must not be
/// talked into reading loopback/LAN/metadata through the
/// logged-in profile. Person-typed @browser: keeps the plain
/// validator (local hunt targets are legitimate there).
fn ip_is_private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => v.is_loopback() || v.is_private()
            || v.is_link_local() || v.is_unspecified() || v.is_broadcast()
            || v.octets()[0] == 0
            || (v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]))
            || (v.octets()[0] == 192 && v.octets()[1] == 0 && v.octets()[2] == 0)
            // 198.18/15 excluded: fake-IP DNS proxies answer
            // public names from it; it is not LAN/metadata.
            || v.octets()[0] >= 240,
        std::net::IpAddr::V6(v) => {
            if v.is_loopback() || v.is_unspecified()
                || (v.segments()[0] & 0xfe00) == 0xfc00
                || (v.segments()[0] & 0xffc0) == 0xfe80 { return true; }
            let seg = v.segments();
            // IPv4-mapped / compatible, NAT64 64:ff9b::/96,
            // 6to4 2002::/16: judge the embedded IPv4.
            let embedded = if seg[..5] == [0,0,0,0,0] && (seg[5] == 0xffff || seg[5] == 0) {
                Some((seg[6], seg[7]))
            } else if seg[..6] == [0x64,0xff9b,0,0,0,0] {
                Some((seg[6], seg[7]))
            } else if seg[0] == 0x2002 {
                Some((seg[1], seg[2]))
            } else { None };
            match embedded {
                Some((a, b)) => ip_is_private(std::net::IpAddr::V4(
                    std::net::Ipv4Addr::new((a>>8) as u8, a as u8, (b>>8) as u8, b as u8))),
                None => false,
            }
        }
    }
}

pub fn validate_model_url(url: &str) -> Result<String, String> {
    let u = validate_navigate_url(url)?;
    if u == "about:blank" { return Ok(u); }
    let rest = u.split("://").nth(1).unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split(']').next().unwrap_or("").trim_start_matches('[')
    } else { authority.split(':').next().unwrap_or(authority) };
    if host.contains('%') {
        return Err("Model browser tool cannot open a percent-encoded host.".into());
    }
    // Unicode dots are domain separators to the browser parser.
    let h = host.replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".")
        .trim_end_matches('.').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local")
        || h.ends_with(".internal") {
        return Err(format!("Model browser tool cannot open local address {host}; ask the person to open it in the pane."));
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        if ip_is_private(ip) {
            return Err(format!("Model browser tool cannot open private address {host}; ask the person to open it in the pane."));
        }
        return Ok(u);
    }
    // Fail closed: a hostname we cannot verify may resolve
    // private in the browser's resolver.
    use std::net::ToSocketAddrs;
    let addrs: Vec<_> = (h.as_str(), 80u16).to_socket_addrs()
        .map_err(|_| format!("Model browser tool cannot verify {host} resolves publicly."))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("Model browser tool cannot verify {host} resolves publicly."));
    }
    if addrs.iter().any(|a| ip_is_private(a.ip())) {
        return Err(format!("Model browser tool cannot open {host}: it resolves to a private address."));
    }
    Ok(u)
}

/// One keyboard event for the held pane (regression). `key`/`code`
/// are the DOM KeyboardEvent values, `modifiers` is the CDP
/// bitmask (Alt=1, Ctrl=2, Meta=4, Shift=8), `text` is only set
/// when the key should also insert text (Enter, Space, a plain
/// character) and never with Ctrl/Alt/Meta, so Ctrl+A selects
/// instead of typing "a".
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserKey {
    pub key: String,
    pub code: String,
    pub modifiers: u32,
    pub text: Option<String>,
    pub vk: Option<u32>,
}

impl BrowserKey {
    pub fn new(key: &str, code: &str) -> Self {
        Self { key: key.into(), code: code.into(), modifiers: 0,
               text: None, vk: None }
    }
}

/// CDP Input.dispatchKeyEvent params for one half (down/up) of a
/// key press. Pure so the mapping is unit-testable without a
/// live Chromium.
pub fn key_event_params(k: &BrowserKey, pressed: bool) -> serde_json::Value {
    let mut v = serde_json::json!({
        "type": if pressed { "keyDown" } else { "keyUp" },
        "modifiers": k.modifiers & 0xF,
        "key": k.key,
        "code": k.code,
    });
    if let Some(vk) = k.vk {
        v["windowsVirtualKeyCode"] = serde_json::json!(vk);
        v["nativeVirtualKeyCode"] = serde_json::json!(vk);
    }
    if pressed {
        if let Some(text) = &k.text {
            v["text"] = serde_json::json!(text);
            v["unmodifiedText"] = serde_json::json!(text);
        }
    }
    v
}

/// Named key (the @browser:key / Enter-button surface) as a
/// BrowserKey with the DOM code + virtual key code Chromium
/// expects; a bare name with code=name left arrows/Tab/Escape
/// half-working in pages that check `code` or keyCode.
pub fn named_key(name: &str) -> Result<BrowserKey, String> {
    if name.is_empty() || name.len() > 64
        || name.chars().any(|c| c.is_control() || c == ' ') {
        return Err(format!("Not a single key name: {name}"));
    }
    let (key, code, vk, text): (&str, &str, Option<u32>, Option<&str>) =
        match name {
            "Enter" => ("Enter", "Enter", Some(13), Some("\r")),
            "Tab" => ("Tab", "Tab", Some(9), None),
            "Escape" | "Esc" => ("Escape", "Escape", Some(27), None),
            "Backspace" => ("Backspace", "Backspace", Some(8), None),
            "Delete" => ("Delete", "Delete", Some(46), None),
            "Insert" => ("Insert", "Insert", Some(45), None),
            "Home" => ("Home", "Home", Some(36), None),
            "End" => ("End", "End", Some(35), None),
            "PageUp" => ("PageUp", "PageUp", Some(33), None),
            "PageDown" => ("PageDown", "PageDown", Some(34), None),
            "ArrowUp" => ("ArrowUp", "ArrowUp", Some(38), None),
            "ArrowDown" => ("ArrowDown", "ArrowDown", Some(40), None),
            "ArrowLeft" => ("ArrowLeft", "ArrowLeft", Some(37), None),
            "ArrowRight" => ("ArrowRight", "ArrowRight", Some(39), None),
            "Space" => (" ", "Space", Some(32), Some(" ")),
            _ => {
                if let Some(n) = name.strip_prefix('F')
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|n| (1..=12).contains(n)) {
                    return Ok(BrowserKey {
                        key: name.into(), code: name.into(), modifiers: 0,
                        text: None, vk: Some(111 + n),
                    });
                }
                let mut chars = name.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    if c.is_ascii_alphabetic() {
                        return Ok(BrowserKey {
                            key: c.to_ascii_lowercase().to_string(),
                            code: format!("Key{}", c.to_ascii_uppercase()),
                            modifiers: 0, text: Some(c.to_string()),
                            vk: Some(c.to_ascii_uppercase() as u32),
                        });
                    }
                    if c.is_ascii_digit() {
                        return Ok(BrowserKey {
                            key: c.to_string(),
                            code: format!("Digit{c}"),
                            modifiers: 0, text: Some(c.to_string()),
                            vk: Some(c as u32),
                        });
                    }
                }
                (name, name, None, None)
            }
        };
    Ok(BrowserKey {
        key: key.into(), code: code.into(), modifiers: 0,
        text: text.map(str::to_string), vk,
    })
}

pub struct CdpBrowser {
    child: Child,
    /// Held until after Drop kills the child (field drops run
    /// after Drop::drop), so the profile frees only once the
    /// browser is actually dead.
    _profile_lock: crate::store::FileLock,
    ws: tungstenite::WebSocket<std::net::TcpStream>,
    next_id: u64,
    pub frame: Option<(u32, u32, Vec<u8>)>,
    pub frames_seen: u64,
    pub viewport: (u32, u32),
    port: u16,
    target_id: String,
    targets: Vec<BrowserTarget>,
    last_target_check: Instant,
    /// Set when a popup target appeared and the pane followed it;
    /// GUI drains this into its notice.
    pub popup_notice: Option<String>,
}

impl CdpBrowser {
    pub fn connect(profile_dir: &std::path::Path, url: &str) -> Result<Self, String> {
        // Validate before spawning anything: a bad address must
        // not launch (and then kill) a whole Chromium.
        let url = &validate_navigate_url(url)?;
        std::fs::create_dir_all(profile_dir).map_err(|e| e.to_string())?;
        // One profile, one browser, across processes: fail fast
        // instead of launching a second Chromium that forwards to
        // (and then attaches us to) the first one's tab.
        let profile_lock = crate::store::FileLock::try_acquire(
            &profile_lock_path(profile_dir))
            .map_err(|_| "This agent's browser is already open in the pane or a tool. Close it first: one profile, one browser.".to_string())?;
        // Port 0: the OS assigns the debug port at bind time, so
        // there is no probe/drop/launch window for another process
        // to steal it (the old free_port race). Chromium reports
        // the chosen port in <profile>/DevToolsActivePort; remove
        // any stale file first so we cannot read a dead browser's.
        let port_file = profile_dir.join("DevToolsActivePort");
        match std::fs::remove_file(&port_file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Could not clear the stale browser port file: {e}")),
        }
        let mut child = launch_agent_browser(profile_dir, 0, true)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        // Prefer a fresh about:blank target over a restored tab:
        // navigating somebody's restored page is the wrong tab.
        let (port, target, targets) = loop {
            // Child exit first: if our Chromium died (profile
            // singleton, crash), never attach to whatever answers.
            if let Ok(Some(_status)) = child.try_wait() {
                return Err(
                    "The browser exited before opening its debug port. Close other copies and retry."
                        .into(),
                );
            }
            if let Some(port) = std::fs::read_to_string(&port_file).ok()
                .and_then(|t| parse_devtools_active_port(&t))
            {
                if let Ok(list) = list_targets(port) {
                    if !list.is_empty() {
                        let pick = list.iter()
                            .find(|t| t.url == "about:blank")
                            .unwrap_or(&list[0]).clone();
                        break (port, pick, list);
                    }
                }
            }
            if Instant::now() > deadline {
                kill_and_wait(&mut child);
                return Err(
                    "The browser did not open its debug port. Close other copies and retry."
                        .into(),
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let ws = match Self::open_ws(port, &target.ws_url) {
            Ok(ws) => ws,
            Err(e) => { kill_and_wait(&mut child); return Err(e); }
        };
        let mut me = Self {
            child,
            _profile_lock: profile_lock,
            ws,
            next_id: 1,
            frame: None,
            frames_seen: 0,
            viewport: (480, 720),
            port,
            target_id: target.id,
            targets,
            last_target_check: Instant::now(),
            popup_notice: None,
        };
        me.call("Page.enable", serde_json::json!({}))?;
        me.call(
            "Emulation.setDeviceMetricsOverride",
            serde_json::json!({"width":480,"height":720,"deviceScaleFactor":1,"mobile":false}),
        )?;
        // Screencast before navigate: starting it after load
        // on a static page can mean no paint ever happens and
        // the pane sits on "Loading page..." (regression).
        let _ = me.call("Page.bringToFront", serde_json::json!({}));
        let _ = me.call("Emulation.setFocusEmulationEnabled",
                        serde_json::json!({"enabled": true}));
        let _ = me.call("Page.setWebLifecycleState",
                        serde_json::json!({"state": "active"}));
        me.call(
            "Page.startScreencast",
            serde_json::json!({"format":"jpeg","quality":70,"maxWidth":480,"maxHeight":720,"everyNthFrame":1}),
        )?;
        me.navigate(url)?;
        Ok(me)
    }

    fn open_ws(port: u16, ws_url: &str)
        -> Result<tungstenite::WebSocket<std::net::TcpStream>, String> {
        validate_cdp_ws_url(ws_url, port)?;
        let stream = std::net::TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| format!("Could not reach the browser debug port: {e}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(16 << 20))
            .max_frame_size(Some(16 << 20));
        let (ws, _) = tungstenite::client::client_with_config(ws_url, stream, Some(config))
            .map_err(|e| format!("Could not open the browser control channel: {e}"))?;
        ws.get_ref().set_read_timeout(Some(Duration::from_millis(30))).ok();
        Ok(ws)
    }

    fn setup_page(&mut self) -> Result<(), String> {
        self.call("Page.enable", serde_json::json!({}))?;
        let _ = self.call("Page.bringToFront", serde_json::json!({}));
        let _ = self.call("Emulation.setFocusEmulationEnabled",
                          serde_json::json!({"enabled": true}));
        let (w, h) = self.viewport;
        self.call("Emulation.setDeviceMetricsOverride",
            serde_json::json!({"width":w,"height":h,"deviceScaleFactor":1,"mobile":false}))?;
        self.call("Page.startScreencast",
            serde_json::json!({"format":"jpeg","quality":70,"maxWidth":w,"maxHeight":h,"everyNthFrame":1}))
    }

    pub fn targets(&self) -> &[BrowserTarget] { &self.targets }
    pub fn current_target(&self) -> &str { &self.target_id }
    /// URL of the active target as last refreshed by the popup
    /// watch (regression): in-page navigation, redirects, SPA
    /// routes and popup follows move this; the GUI URL bar
    /// syncs from it instead of showing the typed URL forever.
    pub fn current_url(&self) -> Option<&str> {
        self.targets.iter().find(|t| t.id == self.target_id)
            .map(|t| t.url.as_str())
            .filter(|u| !u.is_empty())
    }

    /// Switch the pane/tool to another page target (popup or back
    /// to the main tab). Screencast restarts on the new target.
    pub fn switch_target(&mut self, id: &str) -> Result<(), String> {
        if id == self.target_id { return Ok(()); }
        let fresh = list_targets(self.port).unwrap_or_default();
        if !fresh.is_empty() { self.targets = fresh; }
        let target = self.targets.iter().find(|t| t.id == id).cloned()
            .ok_or("That browser tab is gone. Open the page again.")?;
        let ws = Self::open_ws(self.port, &target.ws_url)?;
        self.ws = ws;
        self.target_id = target.id;
        self.frame = None;
        self.setup_page()
    }

    /// Popup watch (regression): a page target we have never seen is
    /// a popup/window.open; follow it so OAuth/captcha popups are
    /// visible and take-over-able instead of unseen. Throttled.
    pub fn check_popups(&mut self) {
        if self.last_target_check.elapsed() < Duration::from_millis(700) {
            return;
        }
        self.last_target_check = Instant::now();
        let Ok(fresh) = list_targets(self.port) else { return };
        if fresh.is_empty() { return; }
        let known: Vec<String> = self.targets.iter().map(|t| t.id.clone()).collect();
        let popup = fresh.iter()
            .find(|t| !known.contains(&t.id) && t.id != self.target_id)
            .cloned();
        self.targets = fresh;
        if let Some(p) = popup {
            let label = if p.title.trim().is_empty() { p.url.clone() }
                else { p.title.clone() };
            if self.switch_target(&p.id).is_ok() {
                self.popup_notice = Some(format!(
                    "Popup tab opened, now showing it: {label}"));
            }
        }
    }

    fn call(&mut self, method: &str, params: serde_json::Value) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = serde_json::json!({"id":id,"method":method,"params":params});
        self.ws
            .send(tungstenite::Message::Text(msg.to_string().into()))
            .map_err(|e| format!("Browser control channel closed: {e}"))
    }

    pub fn eval(&mut self, expression: &str) -> Result<(), String> {
        if expression.len() > 1_000_000 {
            return Err("Script is over 1MB; split it before evaluating.".into());
        }
        self.call(
            "Runtime.evaluate",
            serde_json::json!({"expression": expression}),
        )
    }

    /// Call and wait for the matching response id (regression, agent
    /// browser tool). Screencast frames arriving meanwhile are
    /// acked and dropped; events are ignored. 15 s deadline.
    fn call_wait(&mut self, method: &str, params: serde_json::Value)
        -> Result<serde_json::Value, String> {
        let id = self.next_id;
        self.call(method, params)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if Instant::now() > deadline {
                return Err(format!("Browser did not answer {method} in time. Retry."));
            }
            match self.ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                        else { continue };
                    if v.get("method").and_then(|m| m.as_str())
                        == Some("Page.screencastFrame") {
                        if let Some(sid) = v.pointer("/params/sessionId")
                            .and_then(|s| s.as_i64()) {
                            let _ = self.call("Page.screencastFrameAck",
                                serde_json::json!({"sessionId": sid}));
                        }
                        continue;
                    }
                    if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                        if let Some(e) = v.get("error") {
                            return Err(format!("Browser error on {method}: {e}"));
                        }
                        return Ok(v.get("result").cloned()
                            .unwrap_or(serde_json::Value::Null));
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => return Err(format!("Browser control channel closed: {e}")),
            }
        }
    }

    /// Evaluate and return the JS value (returnByValue). An
    /// exception in the page is an error here, never silent.
    pub fn eval_value(&mut self, expression: &str)
        -> Result<serde_json::Value, String> {
        if expression.len() > 1_000_000 {
            return Err("Script is over 1MB; split it before evaluating.".into());
        }
        let r = self.call_wait("Runtime.evaluate", serde_json::json!({
            "expression": expression, "returnByValue": true,
            "awaitPromise": true }))?;
        if let Some(exc) = r.get("exceptionDetails") {
            let text = exc.pointer("/exception/description")
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("page script error");
            return Err(format!("Page script failed: {text}"));
        }
        Ok(r.pointer("/result/value").cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    /// Wait until the page reports load complete (best effort,
    /// 10 s): agent tool reads text after this, not mid-parse.
    pub fn wait_loaded(&mut self) {
        self.last_target_check = Instant::now() - Duration::from_secs(2);
        self.check_popups();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match self.eval_value("document.readyState") {
                Ok(v) if v.as_str() == Some("complete") => return,
                Ok(_) => std::thread::sleep(Duration::from_millis(200)),
                Err(_) => return,
            }
        }
    }

    /// Title, URL and visible text of the page, capped.
    pub fn page_text(&mut self, cap: usize) -> Result<String, String> {
        let expr = format!(
            "JSON.stringify({{title:document.title,url:location.href,\
             text:(document.body?document.body.innerText:'').slice(0,{})}})",
            cap.saturating_mul(2));
        let v = self.eval_value(&expr)?;
        let s = v.as_str().unwrap_or_default();
        let parsed: serde_json::Value = serde_json::from_str(s)
            .unwrap_or(serde_json::Value::Null);
        let title = parsed.get("title").and_then(|t| t.as_str()).unwrap_or("");
        let url = parsed.get("url").and_then(|t| t.as_str()).unwrap_or("");
        let text = parsed.get("text").and_then(|t| t.as_str()).unwrap_or("");
        let capped: String = text.chars().take(cap).collect();
        let trunc = if text.chars().count() > cap { "\n[truncated]" } else { "" };
        Ok(format!("{title}\n{url}\n\n{capped}{trunc}"))
    }

    /// PNG screenshot bytes of the current viewport.
    pub fn screenshot_png(&mut self) -> Result<Vec<u8>, String> {
        let r = self.call_wait("Page.captureScreenshot",
            serde_json::json!({"format": "png"}))?;
        let data = r.get("data").and_then(|d| d.as_str())
            .ok_or("Browser returned no screenshot.")?;
        if data.len() > 16_000_000 {
            return Err("Screenshot is over 12MB; not saved.".into());
        }
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(data)
            .map_err(|e| format!("Screenshot decode failed: {e}"))
    }

    pub fn navigate(&mut self, url: &str) -> Result<(), String> {
        let u = validate_navigate_url(url)?;
        let r = self.call_wait("Page.navigate", serde_json::json!({"url": u}))?;
        if let Some(err) = r.get("errorText").and_then(|v| v.as_str()) {
            if !err.is_empty() {
                return Err(format!("Page did not load ({err}): {u}"));
            }
        }
        Ok(())
    }

    /// Drain pending screencast frames. Returns true when a new frame landed.
    pub fn poll(&mut self) -> bool {
        self.check_popups();
        let mut got = false;
        // Bounded drain: an animated page can deliver frames
        // faster than the 30 ms read timeout forever, and this
        // runs on the GUI thread. Cap frames and wall time; the
        // next repaint continues draining.
        let deadline = Instant::now() + Duration::from_millis(50);
        let mut drained = 0usize;
        loop {
            drained += 1;
            if drained > 32 || Instant::now() > deadline { break; }
            match self.ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    if v.get("method").and_then(|m| m.as_str())
                        == Some("Page.screencastFrame")
                    {
                        if let Some(sid) = v.pointer("/params/sessionId").and_then(|s| s.as_i64())
                        {
                            let _ = self.call(
                                "Page.screencastFrameAck",
                                serde_json::json!({"sessionId": sid}),
                            );
                        }
                        if let Some(data) =
                            v.pointer("/params/data").and_then(|d| d.as_str())
                        {
                            if data.len() > 8_000_000 { continue; }
                            #[cfg(feature = "gui")]
                            {
                            use base64::Engine;
                            if let Ok(bytes) =
                                base64::engine::general_purpose::STANDARD.decode(data)
                            {
                                if let Ok(img) = image::load_from_memory(&bytes) {
                                    // Dimension cap before the RGBA
                                    // allocation (decompression bomb).
                                    if img.width() > 4096 || img.height() > 4096
                                        || (img.width() as u64) * (img.height() as u64) > 8_000_000 {
                                        continue;
                                    }
                                    let rgba = img.to_rgba8();
                                    let (w, h) = rgba.dimensions();
                                    self.frame = Some((w, h, rgba.into_raw()));
                                    self.frames_seen += 1;
                                    got = true;
                                }
                            }
                            }
                            #[cfg(not(feature = "gui"))]
                            { self.frames_seen += 1; got = true; }
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        got
    }

    /// Scroll the page itself (takeover wheel, regression):
    /// the pane frame is a screencast, so without this the
    /// person holding the tab cannot scroll the page at all.
    pub fn scroll_by(&mut self, dy: f32) -> Result<(), String> {
        if !dy.is_finite() { return Err("bad scroll".into()); }
        let dy = dy.clamp(-4000.0, 4000.0);
        self.eval(&format!("window.scrollBy(0,{dy})"))
    }

    /// Takeover click, coordinates as 0..1 ratios of the rendered frame.
    pub fn click_ratio(&mut self, x: f32, y: f32) -> Result<(), String> {
        if !x.is_finite() || !y.is_finite() {
            return Err("Click coordinates must be finite ratios.".into());
        }
        // Ratio 1.0 is the far edge: clamp inside the viewport,
        // pixel 480/720 would land outside a 480x720 page.
        let px = ((x.clamp(0.0, 1.0) * self.viewport.0 as f32) as i64)
            .min(self.viewport.0.saturating_sub(1) as i64).max(0);
        let py = ((y.clamp(0.0, 1.0) * self.viewport.1 as f32) as i64)
            .min(self.viewport.1.saturating_sub(1) as i64).max(0);
        for kind in ["mousePressed", "mouseReleased"] {
            self.call_wait(
                "Input.dispatchMouseEvent",
                serde_json::json!({"type":kind,"x":px,"y":py,"button":"left","clickCount":1}),
            )?;
        }
        Ok(())
    }

    pub fn type_text(&mut self, text: &str) -> Result<(), String> {
        if text.len() > 100_000 {
            return Err("Typed text is over 100KB; paste it in chunks.".into());
        }
        self.call_wait("Input.insertText", serde_json::json!({"text": text})).map(|_| ())
    }

    /// Full key press (down+up) with modifiers/code/vk/text:
    /// arrows, Tab, Escape, Ctrl/Alt/Meta combos and Shift+Tab
    /// all reach the page as real keyboard events (regression).
    pub fn dispatch_key(&mut self, k: &BrowserKey) -> Result<(), String> {
        if k.key.is_empty() || k.key.len() > 64 || k.code.len() > 64
            || k.key.chars().any(|c| c.is_control())
            || k.code.chars().any(|c| c.is_control() || c == ' ')
            || k.text.as_ref().map(|t| t.len() > 64).unwrap_or(false) {
            return Err(format!("Not a single key: {}", k.key));
        }
        for pressed in [true, false] {
            self.call_wait("Input.dispatchKeyEvent",
                key_event_params(k, pressed))?;
        }
        Ok(())
    }

    pub fn press_key(&mut self, key: &str) -> Result<(), String> {
        self.dispatch_key(&named_key(key)?)
    }

    /// Resize the emulated viewport + screencast (regression expand:
    /// 480x720 portrait slice <-> 1280x800 overlay). The page
    /// really reflows at the new size; this is not a zoomed
    /// upscale of the small frame. Click ratios follow
    /// `viewport`, so they stay correct at either size.
    pub fn set_viewport(&mut self, width: u32, height: u32)
        -> Result<(), String> {
        if !(320..=1920).contains(&width) || !(320..=1440).contains(&height) {
            return Err(format!("Browser size {width}x{height} is out of range."));
        }
        if self.viewport == (width, height) { return Ok(()); }
        self.call_wait("Emulation.setDeviceMetricsOverride",
            serde_json::json!({"width":width,"height":height,
                "deviceScaleFactor":1,"mobile":false}))?;
        self.viewport = (width, height);
        let _ = self.call("Page.stopScreencast", serde_json::json!({}));
        self.call_wait("Page.startScreencast",
            serde_json::json!({"format":"jpeg","quality":70,
                "maxWidth":width,"maxHeight":height,"everyNthFrame":1}))?;
        Ok(())
    }
}

impl Drop for CdpBrowser {
    fn drop(&mut self) {
        // Also covers the setup calls in connect() after `me` exists:
        // their `?` drops us, which kills the child.
        kill_and_wait(&mut self.child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takeover_pauses_input_allows_read_owner_finishes() {
        let mut b = BrowserState {
            url: "https://example.test/login".into(),
            ..Default::default()
        };
        b.start_handoff("captcha", "owner-1", Duration::from_secs(180))
            .unwrap();
        assert!(b.guard_input().is_err());
        assert!(b.guard_read().is_ok());
        // Second takeover refused, stranger cannot finish.
        assert!(b
            .start_handoff("2fa", "owner-2", Duration::from_secs(60))
            .is_err());
        assert!(b.finish_handoff("owner-2").is_err());
        assert_eq!(b.finish_handoff("owner-1").unwrap(), "captcha");
        assert!(b.guard_input().is_ok());
    }

    #[test]
    fn key_params_carry_code_vk_modifiers_and_text_only_on_down() {
        // Ctrl+A: modifiers bit, DOM code, vk, and NO text, so it
        // selects all instead of typing "a" into the page.
        let mut k = named_key("a").unwrap();
        k.modifiers = 2; k.text = None;
        let down = key_event_params(&k, true);
        assert_eq!(down["type"], "keyDown");
        assert_eq!(down["key"], "a");
        assert_eq!(down["code"], "KeyA");
        assert_eq!(down["modifiers"], 2);
        assert_eq!(down["windowsVirtualKeyCode"], 65);
        assert!(down.get("text").is_none());
        let up = key_event_params(&k, false);
        assert_eq!(up["type"], "keyUp");
        assert!(up.get("text").is_none());
        // Enter inserts its text on the way down only.
        let enter = named_key("Enter").unwrap();
        assert_eq!(key_event_params(&enter, true)["text"], "\r");
        assert!(key_event_params(&enter, false).get("text").is_none());
        // Modifier bits outside Alt/Ctrl/Meta/Shift never leak.
        let mut bad = named_key("Tab").unwrap();
        bad.modifiers = 0xFF;
        assert_eq!(key_event_params(&bad, true)["modifiers"], 0xF);
    }

    #[test]
    fn named_keys_map_arrows_tab_escape_and_fkeys() {
        for (name, code, vk) in [
            ("ArrowDown", "ArrowDown", 40), ("ArrowLeft", "ArrowLeft", 37),
            ("Tab", "Tab", 9), ("Escape", "Escape", 27),
            ("Backspace", "Backspace", 8), ("PageDown", "PageDown", 34),
            ("F5", "F5", 116), ("7", "Digit7", 55),
        ] {
            let k = named_key(name).unwrap();
            assert_eq!(k.code, code, "{name}");
            assert_eq!(k.vk, Some(vk), "{name}");
        }
        assert_eq!(named_key("Space").unwrap().key, " ");
        assert!(named_key("").is_err());
        assert!(named_key("a b").is_err());
        assert!(named_key("Enter\nInjected").is_err());
    }

    #[test]
    fn model_url_blocks_private_but_person_url_allows_local() {
        for bad in ["http://127.0.0.1:8080/admin","http://10.0.0.5/","http://192.168.1.1/",
                    "http://169.254.169.254/latest/meta-data/","http://[::1]/",
                    "http://localhost:3000/","http://printer.local/",
                    "http://[::ffff:127.0.0.1]/","http://[64:ff9b::a9fe:a9fe]/",
                    "http://[2002:7f00:1::]/","http://%31%32%37.0.0.1/",
                    "http://localhost\u{3002}/","http://100.64.0.1/"] {
            assert!(validate_model_url(bad).is_err(), "{bad}");
            assert!(validate_navigate_url(bad).is_ok(), "person {bad}");
        }
        assert!(validate_model_url("https://example.com/x").is_ok());
        assert!(validate_model_url("about:blank").is_ok());
    }

    #[test]
    fn cdp_ws_url_must_be_loopback_on_launched_port() {
        assert!(validate_cdp_ws_url("ws://127.0.0.1:19333/devtools/page/ABC", 19333).is_ok());
        assert!(validate_cdp_ws_url("ws://localhost:19333/devtools/page/ABC", 19333).is_ok());
        assert!(validate_cdp_ws_url("ws://[::1]:19333/devtools/page/ABC", 19333).is_ok());
        // Wrong port (another browser/app), remote host, wss,
        // credentials, and missing port are all refused.
        assert!(validate_cdp_ws_url("ws://127.0.0.1:9222/devtools/page/ABC", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://evil.example:19333/devtools/page/ABC", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://0.0.0.0:19333/devtools/page/ABC", 19333).is_err());
        assert!(validate_cdp_ws_url("wss://127.0.0.1:19333/devtools/page/ABC", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://user@127.0.0.1:19333/devtools/page/ABC", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://127.0.0.1/devtools/page/ABC", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://127.0.0.1:19333.evil.example/devtools", 19333).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn kill_and_wait_reaps_child() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        kill_and_wait(&mut child);
        assert!(child.try_wait().unwrap().is_some(), "child reaped");
    }

    #[test]
    fn per_agent_profiles_and_ports_are_distinct() {
        let a = profile_dir(std::path::Path::new("/data/agents/scout-1"));
        let b = profile_dir(std::path::Path::new("/data/agents/hunter-2"));
        assert_ne!(a, b);
        assert!(a.ends_with("scout-1/browser-profile"));
        let (p1, p2) = (free_port().unwrap(), free_port().unwrap());
        assert!(p1 > 0 && p2 > 0);
    }

    #[test]
    fn parse_targets_pages_only() {
        let list = serde_json::json!([
            {"id":"A","type":"page","title":"Main","url":"https://x.test/",
             "webSocketDebuggerUrl":"ws://127.0.0.1:9/devtools/page/A"},
            {"id":"B","type":"service_worker","url":"https://x.test/sw.js",
             "webSocketDebuggerUrl":"ws://127.0.0.1:9/devtools/page/B"},
            {"id":"C","type":"page","title":"Popup","url":"https://id.test/",
             "webSocketDebuggerUrl":"ws://127.0.0.1:9/devtools/page/C"},
            {"id":"D","type":"page","url":"about:blank"}]);
        let t = parse_targets(&list);
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].title, "Popup");
        assert!(parse_targets(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn sandbox_stays_on_for_normal_user() {
        assert!(!sandbox_disabled_for(false, None));
        assert!(!sandbox_disabled_for(false, Some("0")));
        assert!(sandbox_disabled_for(true, None), "root cannot sandbox");
        assert!(sandbox_disabled_for(false, Some("1")), "owner override");
    }

    #[test]
    fn takeover_times_out_and_input_lives_again() {
        let mut b = BrowserState::default();
        b.start_handoff("2fa", "owner-1", Duration::from_millis(1))
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert!(!b.handoff_active());
        assert!(b.guard_input().is_ok());
    }

    #[test]
    fn navigate_url_and_handoff_and_port_reservation() {
        assert!(validate_navigate_url("https://example.test/x").is_ok());
        assert!(validate_navigate_url("HTTPS://example.test/x").is_ok());
        assert!(validate_navigate_url("about:blank").is_ok());
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "data:text/html,x",
                    "https://user:pass@example.test/", "https://", "https://exa mple.test/",
                    "http://example.test/\nInjected: 1", ""] {
            assert!(validate_navigate_url(bad).is_err(), "{bad}");
        }
        assert!(validate_cdp_ws_url("ws://127.0.0.1:+19333/devtools", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://127.0.0.1:019333/devtools", 19333).is_err());
        assert!(validate_cdp_ws_url("ws://127.0.0.1:19333/devtools?x=1", 19333).is_err());
        // Reserved ports are never handed out twice in-process.
        let ports: Vec<u16> = (0..16).map(|_| free_port().unwrap()).collect();
        let mut uniq = ports.clone(); uniq.sort_unstable(); uniq.dedup();
        assert_eq!(uniq.len(), ports.len());
        // Empty owner / zero timeout takeovers are refused.
        let mut b = BrowserState::default();
        assert!(b.start_handoff("captcha", "", Duration::from_secs(60)).is_err());
        assert!(b.start_handoff("", "owner", Duration::from_secs(60)).is_err());
        assert!(b.start_handoff("captcha", "owner", Duration::ZERO).is_err());
        assert!(!b.handoff_active());
    }

    #[test]
    fn devtools_active_port_parse_and_profile_lock() {
        assert_eq!(parse_devtools_active_port("19333\n/devtools/browser/ABC\n"), Some(19333));
        assert_eq!(parse_devtools_active_port(" 9222 \n"), Some(9222));
        for bad in ["", "0\n", "019333\n", "+9222\n", "99999\n", "abc\n", "-1\n"] {
            assert_eq!(parse_devtools_active_port(bad), None, "{bad:?}");
        }
        // Profile lock: distinct per agent, exclusive while held,
        // free again after drop (session lifetime, regression).
        let base = std::env::temp_dir().join(format!(
            "ins-browser-lock-{}", crate::store::now_ms()));
        let a = profile_dir(&base.join("scout-1"));
        let b = profile_dir(&base.join("hunter-2"));
        assert_ne!(profile_lock_path(&a), profile_lock_path(&b));
        assert!(profile_lock_path(&a).ends_with("scout-1/browser.lock"));
        let held = crate::store::FileLock::try_acquire(&profile_lock_path(&a)).unwrap();
        assert!(crate::store::FileLock::try_acquire(&profile_lock_path(&a)).is_err(),
            "second connect to the same profile fails fast");
        assert!(crate::store::FileLock::try_acquire(&profile_lock_path(&b)).is_ok(),
            "another agent's profile is unaffected");
        drop(held);
        assert!(crate::store::FileLock::try_acquire(&profile_lock_path(&a)).is_ok(),
            "released with the session");
        let _ = std::fs::remove_dir_all(&base);
    }
}
