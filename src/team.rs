//! Team surface core: localhost API, plugin manifests, messaging outbox,
//! and voice command hooks. No secrets are stored here: API token lives
//! in a 0600 file, messaging adapters name an env var that holds a
//! webhook URL, voice runs a user-configured local command.

use crate::mailbox;
use crate::store::{now_ms, plugin_entry_parts, FileLock, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

// ---------- localhost API ----------

pub fn token_path(store: &Store) -> PathBuf {
    store.root.join("api-token.txt")
}

/// Create the API token file once (0600 on unix), return its path.
/// The value is never printed by the app.
pub fn ensure_token(store: &Store) -> std::io::Result<PathBuf> {
    let path = token_path(store);
    // Serialize creators/repairers across processes.
    let _lock = FileLock::acquire(&store.root.join("api-token.lock"))?;
    // A pre-existing token must look like one we minted (32 hex):
    // a planted weak value ("x") must never become the permanent
    // full-API credential. Symlinks are refused outright.
    if fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        fs::remove_file(&path)?;
    }
    if let Ok(existing) = crate::store::read_file_guarded(&path, 4096)
        .map(|b| String::from_utf8_lossy(&b).into_owned()) {
        let v = existing.trim();
        if v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
            // Repair permissions on a pre-existing token too
            // (0600 unix, owner-only DACL on Windows).
            crate::store::restrict_private(&path)?;
            return Ok(path);
        }
        // Empty/weak/foreign token file: rotate it instead of
        // serving an API with a guessable credential.
        fs::remove_file(&path)?;
    }
    let bytes = crate::store::os_random_bytes(16);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    // create_new: never clobber a token another process just made,
    // and 0600 from birth on unix (no world-readable window).
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(&path) {
        Ok(mut f) => {
            // Lock down before the token bytes land (Windows ACL;
            // unix is already 0600 from birth).
            if let Err(e) = crate::store::restrict_private(&path) {
                drop(f);
                let _ = fs::remove_file(&path);
                return Err(e);
            }
            writeln!(f, "{hex}")?;
            f.sync_data()?;
            Ok(path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another creator won: verify what landed is a real
            // minted token before calling it ready.
            let v = crate::store::read_file_guarded(&path, 4096)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let v = v.trim();
            if v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                Ok(path)
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
                    "api-token.txt holds an invalid token; remove it and restart serve"))
            }
        }
        Err(e) => Err(e),
    }
}

fn token(store: &Store) -> String {
    // Validate format on every read (regression addendum): the
    // file replaced mid-serve with "x" used to become the
    // full-API credential. Invalid = no token matches.
    let v = crate::store::read_file_guarded(&token_path(store), 4096)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let v = v.trim();
    if v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        v.to_string()
    } else {
        String::new()
    }
}

/// Per-class token buckets (regression). The old single fixed
/// window counted every client together: an unauthenticated
/// flood (or the viewer's 1 s frame poll) could starve the
/// owner's own API calls for the rest of the window, and the
/// window edge allowed a 2x burst. Now public (viewer/redeem/
/// unauthenticated), scoped-remote, and full-token traffic each
/// refill at their own rate; excess gets 429 + Retry-After.
#[derive(Clone, Copy, PartialEq, Debug)]
enum RateClass { Public = 0, Scoped = 1, Full = 2 }

#[derive(Clone)]
struct RateBuckets {
    inner: std::sync::Arc<std::sync::Mutex<[(f64, std::time::Instant); 3]>>,
}

impl RateBuckets {
    // (burst, refill per second) per class.
    const LIMITS: [(f64, f64); 3] = [
        (30.0, 2.0),    // public: redeem tries + viewer shell
        (120.0, 10.0),  // scoped: 1 s frame poll + inputs
        (300.0, 30.0),  // full token: owner's own tooling
    ];
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self { inner: std::sync::Arc::new(std::sync::Mutex::new(
            [(Self::LIMITS[0].0, now), (Self::LIMITS[1].0, now),
             (Self::LIMITS[2].0, now)])) }
    }
    /// Take one token; false = over rate (caller replies 429).
    fn take(&self, class: RateClass) -> bool {
        let (burst, refill) = Self::LIMITS[class as usize];
        let mut buckets = self.inner.lock().unwrap();
        let (tokens, last) = &mut buckets[class as usize];
        let now = std::time::Instant::now();
        *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * refill)
            .min(burst);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

fn reply_rate_limited(stream: &mut TcpStream) {
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let body = serde_json::json!({"error":"rate limit, slow down"}).to_string();
    let _ = write!(stream,
        "HTTP/1.1 429 X\r\nContent-Type: application/json\r\nRetry-After: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len());
}

/// Bind 127.0.0.1 only. Port 0 picks a free port (tests).
pub fn serve(store: Store, port: u16) -> Result<(u16, std::thread::JoinHandle<()>), String> {
    ensure_token(&store).map_err(|e| e.to_string())?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("Could not bind 127.0.0.1:{port}: {e}. Pick another port."))?;
    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let handle = std::thread::spawn(move || {
        // Abuse caps for a localhost API: bounded handler threads
        // here, per-class token buckets inside handle_conn (auth
        // class is only known after the head is read). Excess
        // gets 429 instead of unbounded thread spawning.
        const MAX_THREADS: usize = 32;
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let buckets = RateBuckets::new();
        for stream in listener.incoming() {
            if let Ok(mut s) = stream {
                if active.load(std::sync::atomic::Ordering::SeqCst) >= MAX_THREADS {
                    reply(&mut s, 429, &serde_json::json!({"error":"too many concurrent connections"}));
                    continue;
                }
                let store = match Store::open(&store.root) {
                    Ok(st) => st,
                    Err(e) => {
                        reply(&mut s, 500, &serde_json::json!({"error": format!("data folder unavailable: {e}")}));
                        continue;
                    }
                };
                active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let active = active.clone();
                let buckets = buckets.clone();
                std::thread::spawn(move || {
                    handle_conn(s, &store, &buckets);
                    active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
        }
    });
    Ok((actual, handle))
}

fn reply_html(stream: &mut TcpStream, html: &str) {
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let _ = write!(
        stream,
        "HTTP/1.1 200 X\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}

/// Remote viewer page. The page itself carries no data and no
/// token: the person pastes the 6-digit pairing code, the page
/// trades it for a scoped session token (frames/input only), and
/// the full API token never leaves the host machine.
const REMOTE_VIEWER_HTML: &str = "<!doctype html><html><head><meta charset=utf-8><title>ineedspace remote</title></head><body style='font-family:sans-serif;background:#111;color:#eee'><h2>ineedspace remote viewer</h2><p>Paste the 6-digit pairing code from the host machine (ineedspace remote pair). It trades for a scoped session token: frames only, expires with the session. The full API token never leaves the host.</p><input id=t type=password placeholder='Pairing code or session token' style='width:340px'><button id=b>Connect</button><p id=s>not connected</p><img id=f style='max-width:100%;cursor:crosshair' title='Click sends a click request; the owner approves on the host'><p><input id=ty placeholder='Type text' style='width:240px'><button id=tb>Send type</button><button id=kb>Enter key</button><button id=sb>Screenshot</button></p><p>Every input waits for owner confirmation on the host machine.</p><script>let after=0,timer=null,tok='';const send=async(body)=>{const s=document.getElementById('s');try{const r=await fetch('/remote/input',{method:'POST',headers:{'Content-Type':'application/json',Authorization:'Bearer '+tok},body:JSON.stringify(body)});const j=await r.json();s.textContent=r.ok?('queued '+j.queued+': '+j.status):(j.error||r.status)}catch(e){s.textContent=String(e)}};document.getElementById('f').onclick=(e)=>{const img=e.target,r=img.getBoundingClientRect();send({action:'click',x:Math.round((e.clientX-r.left)*img.naturalWidth/r.width),y:Math.round((e.clientY-r.top)*img.naturalHeight/r.height)})};document.getElementById('tb').onclick=()=>send({action:'type',text:document.getElementById('ty').value});document.getElementById('kb').onclick=()=>send({action:'key',key:'Enter'});document.getElementById('sb').onclick=()=>send({action:'screenshot'});document.getElementById('b').onclick=async()=>{tok=document.getElementById('t').value.trim();const s=document.getElementById('s');if(/^\\d{6}$/.test(tok)){try{const r=await fetch('/remote/redeem',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({code:tok})});const j=await r.json();if(!r.ok){s.textContent=j.error||r.status;return}tok=j.token;s.textContent='paired, scoped session token issued'}catch(e){s.textContent=String(e);return}}if(timer)clearInterval(timer);const poll=async()=>{try{const r=await fetch('/remote/frames?after='+after,{headers:{Authorization:'Bearer '+tok}});const j=await r.json();if(!r.ok){s.textContent=j.error||r.status;return}if(!j.live)after=0;s.textContent=j.live?'live':'paired, waiting for host to start streaming';for(const fr of j.frames){after=fr.seq;document.getElementById('f').src='data:image/'+fr.kind+';base64,'+fr.data}}catch(e){s.textContent=String(e)}};poll();timer=setInterval(poll,1000)};</script></body></html>";

fn reply(stream: &mut TcpStream, status: u16, body: &serde_json::Value) {
    // Write timeout (regression): reply runs under the idempotency
    // lock and in the accept loop; a client that never reads
    // must not pin either forever.
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

// ---------- idempotency (regression) ----------
// A retried POST /mail|/channel|/run carrying the same
// Idempotency-Key header (or "idempotency_key" field) must not
// deliver/post/run twice: the first success is recorded in
// api-idempotency.jsonl and replayed. Same key + different body
// is a 409, never a silent second effect. Records expire after
// 7 days and the ledger is capped, so it cannot grow forever.

fn idem_fingerprint(route: &str, json: &serde_json::Value) -> String {
    let mut body = json.clone();
    if let Some(obj) = body.as_object_mut() {
        obj.remove("idempotency_key");
    }
    let text = format!("{route}\n{body}");
    // Two FNV-1a passes with different seeds + length: a collision
    // would need both to collide on a same-length body.
    let mut out = String::new();
    for seed in [0xcbf29ce484222325u64, 0x84222325cbf29ce4u64] {
        let mut h = seed;
        for b in text.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
        out.push_str(&format!("{h:016x}"));
    }
    format!("{out}:{}", text.len())
}

fn idem_valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 128
        && key.bytes().all(|b| b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[derive(Clone, Serialize, Deserialize)]
struct IdemRecord {
    key: String,
    route: String,
    fingerprint: String,
    status: u16,
    response: serde_json::Value,
    ts_ms: u128,
}

fn idem_path(store: &Store) -> PathBuf {
    store.root.join("api-idempotency.jsonl")
}

/// Fail-closed (regression addendum): a corrupt/unreadable ledger
/// is an error, never an empty one — empty meant retry
/// re-executed and the next write discarded every record.
/// Only NotFound is empty; blank lines are skipped, a torn
/// non-blank line is damage.
fn idem_records(store: &Store) -> std::io::Result<Vec<IdemRecord>> {
    let cutoff = now_ms().saturating_sub(7 * 24 * 3600 * 1000);
    let bytes = match crate::store::read_file_guarded(&idem_path(store), 16 * 1024 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
        let rec: IdemRecord = serde_json::from_slice(line).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData,
                format!("api-idempotency.jsonl is damaged ({e}); fix or remove it"))
        })?;
        if rec.ts_ms >= cutoff { out.push(rec); }
    }
    Ok(out)
}

/// Caller holds api-idempotency.lock. Appends one record and
/// compacts (expired dropped, newest 1000 kept) when oversized.
fn idem_record(store: &Store, rec: &IdemRecord) -> std::io::Result<()> {
    let mut all = idem_records(store)?;
    all.retain(|r| !(r.key == rec.key && r.route == rec.route));
    all.push(IdemRecord {
        key: rec.key.clone(), route: rec.route.clone(),
        fingerprint: rec.fingerprint.clone(), status: rec.status,
        response: rec.response.clone(), ts_ms: rec.ts_ms,
    });
    if all.len() > 1000 {
        all.drain(..all.len() - 1000);
    }
    let text: String = all.iter()
        .map(|r| serde_json::to_string(r).unwrap_or_default() + "\n")
        .collect();
    crate::store::write_atomic(&idem_path(store), text.as_bytes())
}

/// Drop the pending record after a non-2xx reply (regression
/// addendum): errors are not final results; the same key may
/// retry once the cause (missing agent, lock) is fixed.
fn idem_remove(store: &Store, key: &str, route: &str) -> std::io::Result<()> {
    let mut all = idem_records(store)?;
    all.retain(|r| !(r.key == key && r.route == route && r.status == 0));
    let text: String = all.iter()
        .map(|r| serde_json::to_string(r).unwrap_or_default() + "\n")
        .collect();
    crate::store::write_atomic(&idem_path(store), text.as_bytes())
}

fn handle_conn(mut stream: TcpStream, store: &Store, buckets: &RateBuckets) {
    // Overall deadline, not just per-read: a client dripping one
    // byte per timeout window must not hold a handler thread (of
    // 32) indefinitely.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if std::time::Instant::now() > deadline { return; }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if buf.len() > 64 * 1024 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    // Header name and Bearer scheme are case-insensitive; the token
    // value is NOT. Lowercasing the whole line broke mixed-case tokens.
    let auth = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.trim().eq_ignore_ascii_case("authorization").then(|| value.trim().to_string())
        })
        .unwrap_or_default();
    let header = |name: &str| head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
    }).unwrap_or_default();
    // DNS-rebinding / cross-origin guard: loopback Host only, and
    // a foreign Origin never talks to this API (the viewer page is
    // same-origin loopback).
    let host = header("host").to_ascii_lowercase();
    let host_ok = host == "127.0.0.1" || host.starts_with("127.0.0.1:")
        || host == "localhost" || host.starts_with("localhost:")
        || host == "[::1]" || host.starts_with("[::1]:");
    let origin = header("origin").to_ascii_lowercase();
    // Exact authority match: a prefix check would wave through
    // http://127.0.0.1.evil.example and http://localhost.evil.example.
    let origin_authority = origin.strip_prefix("http://")
        .map(|rest| rest.split('/').next().unwrap_or(""));
    let origin_ok = origin.is_empty() || matches!(origin_authority, Some(a)
        if a == "127.0.0.1" || a.starts_with("127.0.0.1:")
            || a == "localhost" || a.starts_with("localhost:")
            || a == "[::1]" || a.starts_with("[::1]:"));
    if !host_ok || !origin_ok {
        reply(&mut stream, 403, &serde_json::json!({"error":"loopback only"}));
        return;
    }
    let expected = token(store);
    let presented = auth
        .split_once(char::is_whitespace)
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v.trim())
        .unwrap_or("");
    // Empty token file must never authenticate. Constant-time
    // compare so response timing does not oracle the token.
    let full_ok = !expected.is_empty() && presented.len() == expected.len() && {
        let mut diff = 0u8;
        for (a, b) in presented.bytes().zip(expected.bytes()) { diff |= a ^ b; }
        diff == 0
    };
    let (route0, _) = path.split_once('?').unwrap_or((&path, ""));
    let is_redeem = method == "POST" && route0 == "/remote/redeem";
    // Classify before reading the body, so an over-rate flood is
    // refused without buffering up to 1 MB per connection.
    let scoped_ok = !full_ok && !is_redeem
        && crate::extras::remote_scoped_token_ok(store, presented);
    let class = if full_ok { RateClass::Full }
        else if scoped_ok { RateClass::Scoped }
        else { RateClass::Public };
    if !buckets.take(class) {
        reply_rate_limited(&mut stream);
        return;
    }
    // Viewer shell is public on loopback; it holds no data/token.
    // Frame/input routes below still require a bearer token.
    if method == "GET" && route0 == "/remote/viewer" {
        reply_html(&mut stream, REMOTE_VIEWER_HTML);
        return;
    }
    let len_header = head.lines().find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().to_string())
    });
    let len: usize = match len_header.as_deref() {
        None => 0,
        Some(v) => match v.parse() {
            Ok(n) => n,
            Err(_) => {
                reply(&mut stream, 400, &serde_json::json!({"error":"bad Content-Length"}));
                return;
            }
        },
    };
    if len > 1024 * 1024 {
        reply(&mut stream, 413, &serde_json::json!({"error":"body too large, 1MB max"}));
        return;
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        if std::time::Instant::now() > deadline { return; }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    // Exact length: a short body is an error, extra pipelined bytes
    // are not part of this request's JSON.
    if body.len() < len {
        reply(&mut stream, 400, &serde_json::json!({"error":"incomplete body"}));
        return;
    }
    body.truncate(len);
    let json: serde_json::Value = if body.is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                reply(&mut stream, 400, &serde_json::json!({"error":"body is not valid JSON"}));
                return;
            }
        }
    };
    let (route, query) = path.split_once('?').unwrap_or((&path, ""));
    let param = |k: &str| {
        let raw = query
            .split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
            .unwrap_or("");
        // Minimal percent-decoding so agent ids with escapes resolve.
        let bytes = raw.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(v) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                    out.push(v); i += 3; continue;
                }
            }
            out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
            i += 1;
        }
        String::from_utf8_lossy(&out).to_string()
    };
    // Pairing redeem is the one public POST: the 6-digit code is
    // the credential (one-time, 10 min, 5 tries burn it) and it
    // trades for a scoped token, never the full API token.
    if method == "POST" && route == "/remote/redeem" {
        // JSON content type required: a cross-origin simple request
        // (text/plain, no preflight) must not burn pairing codes.
        if !header("content-type").to_ascii_lowercase().contains("application/json") {
            reply(&mut stream, 403, &serde_json::json!({
                "error": "redeem needs Content-Type: application/json"}));
            return;
        }
        let code = json["code"].as_str().unwrap_or("");
        match crate::extras::remote_pair_redeem_scoped(store, code) {
            Some(token) => reply(&mut stream, 200, &serde_json::json!({
                "token": token, "scope": "remote-frames-input",
                "note": "scoped session token, expires with the paired session"})),
            None => reply(&mut stream, 403, &serde_json::json!({
                "error": "pairing code wrong, expired, or already used"})),
        }
        return;
    }
    // Revalidate the scoped token after the body read (loop
    // 47 audit): scoped_ok was computed before up to 15 s of
    // body reading, so a token revoked + re-paired meanwhile
    // could read the NEW session's frames / queue into it.
    let scoped_ok = scoped_ok
        && crate::extras::remote_scoped_token_ok(store, presented);
    // Scoped remote token: frames + input only. Everything else
    // (agents, inbox, mail, channel) needs the full API token.
    if !full_ok && !scoped_ok {
        reply(&mut stream, 401, &serde_json::json!({"error":"missing or wrong Bearer token; see api-token.txt in the data folder, or redeem a pairing code at /remote/viewer"}));
        return;
    }
    if scoped_ok && !matches!((method.as_str(), route),
        ("GET", "/remote/frames") | ("POST", "/remote/input")) {
        reply(&mut stream, 403, &serde_json::json!({
            "error": "scoped remote token: frames and input only"}));
        return;
    }
    // Resolve an agent selector (id or name) to its id, so API
    // mail/run never queues for a typo nobody will ever wake.
    // Exact id wins; a name matching several agents is ambiguous
    // (409), never a silent first match (audit regression).
    let resolve_agent = |sel: &str| -> Result<String, (u16, String)> {
        store.resolve_agent(sel).map(|a| a.id).map_err(|e| {
            let status = if e.starts_with("No agent matching") { 404 }
                else if e.contains("matches") || e.contains("another agent") { 409 }
                else { 500 };
            (status, e)
        })
    };
    // Idempotency gate (regression): keyed POSTs hold one lock across
    // check + effect + record, so concurrent retries cannot both
    // deliver. Replay returns the recorded response verbatim.
    let idem_route = method == "POST"
        && matches!(route, "/mail" | "/channel" | "/run");
    let header_key = header("idempotency-key");
    if idem_route && !json["idempotency_key"].is_null()
        && json["idempotency_key"].as_str().is_none() {
        reply(&mut stream, 400, &serde_json::json!({
            "error": "idempotency_key must be a string"}));
        return;
    }
    let field_key = json["idempotency_key"].as_str().unwrap_or("").to_string();
    let idem_key = if !header_key.is_empty() { header_key.clone() }
        else { field_key.clone() };
    let mut _idem_lock: Option<FileLock> = None;
    let idem_fp = idem_fingerprint(route, &json);
    if idem_route && !idem_key.is_empty() {
        if !header_key.is_empty() && !field_key.is_empty()
            && header_key != field_key {
            reply(&mut stream, 400, &serde_json::json!({
                "error": "Idempotency-Key header and idempotency_key field differ"}));
            return;
        }
        if !idem_valid_key(&idem_key) {
            reply(&mut stream, 400, &serde_json::json!({
                "error": "idempotency key must be 1-128 chars of [A-Za-z0-9._:-]"}));
            return;
        }
        match FileLock::acquire(&store.root.join("api-idempotency.lock")) {
            Ok(lock) => _idem_lock = Some(lock),
            Err(e) => {
                reply(&mut stream, 500, &serde_json::json!({
                    "error": format!("idempotency lock unavailable: {e}")}));
                return;
            }
        }
        let existing = match idem_records(store) {
            // Prefer a completed record over a pending twin
            // (regression audit): a legacy/hand-edited duplicate
            // with pending first blocked the key for 7 days
            // even though the outcome was recorded.
            Ok(all) => {
                let matches: Vec<_> = all.into_iter()
                    .filter(|r| r.key == idem_key && r.route == route)
                    .collect();
                matches.iter().find(|r| r.status != 0).cloned()
                    .or_else(|| matches.into_iter().next())
            }
            Err(e) => {
                reply(&mut stream, 500, &serde_json::json!({
                    "error": format!("idempotency ledger unavailable: {e}")}));
                return;
            }
        };
        if let Some(rec) = existing {
            if rec.status == 0 {
                // Pending = a previous attempt crashed after the
                // effect may have landed. Never re-execute blind.
                reply(&mut stream, 409, &serde_json::json!({
                    "error": "idempotency key in progress or crashed mid-request; check /deliveries before retrying with a new key"}));
                return;
            }
            if rec.fingerprint != idem_fp {
                reply(&mut stream, 409, &serde_json::json!({
                    "error": "idempotency key already used with a different body"}));
            } else {
                let mut body = rec.response.clone();
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("idempotent_replay".into(),
                        serde_json::json!(true));
                }
                reply(&mut stream, rec.status, &body);
            }
            return;
        }
        // Pending record BEFORE the effect: if the ledger cannot
        // be written, refuse instead of executing unrecorded.
        if let Err(e) = idem_record(store, &IdemRecord {
            key: idem_key.clone(), route: route.to_string(),
            fingerprint: idem_fp.clone(), status: 0,
            response: serde_json::json!({}), ts_ms: now_ms(),
        }) {
            reply(&mut stream, 500, &serde_json::json!({
                "error": format!("idempotency ledger unavailable: {e}")}));
            return;
        }
    }
    // Record-then-reply for keyed successes; unkeyed = plain reply.
    macro_rules! reply_idem {
        ($status:expr, $body:expr) => {{
            let body = $body;
            if idem_route && !idem_key.is_empty() && !(200..300).contains(&$status) {
                // Error reply: clear pending, key stays reusable.
                // A failed clear must surface (regression audit):
                // swallowed, the promised retry got 409 crashed.
                match idem_remove(store, &idem_key, route) {
                    Ok(()) => reply(&mut stream, $status, &body),
                    Err(e) => reply(&mut stream, 500, &serde_json::json!({
                        "error": format!("request failed and idempotency pending could not be cleared ({e}); this key may answer 409 until it expires")})),
                }
            } else if idem_route && !idem_key.is_empty() {
                match idem_record(store, &IdemRecord {
                    key: idem_key.clone(), route: route.to_string(),
                    fingerprint: idem_fp.clone(), status: $status,
                    response: body.clone(), ts_ms: now_ms(),
                }) {
                    Ok(()) => reply(&mut stream, $status, &body),
                    Err(e) => reply(&mut stream, 500, &serde_json::json!({
                        "error": format!("effect landed but idempotency record failed ({e}); do not retry with this key")})),
                }
            } else {
                reply(&mut stream, $status, &body);
            }
        }};
    }
    match (method.as_str(), route) {
        ("GET", "/health") => reply(&mut stream, 200, &serde_json::json!({"ok":true,"app":"ineedspace"})),
        ("GET", "/agents") => {
            let roster = match store.agents_checked() {
                Ok(a) => a,
                Err(e) => {
                    reply(&mut stream, 500, &serde_json::json!({"error": format!("agent roster damaged: {e}")}));
                    return;
                }
            };
            let agents: Vec<_> = roster
                .iter()
                .map(|a| serde_json::json!({"id":a.id,"name":a.name,"harness":a.harness,"model":a.model}))
                .collect();
            reply(&mut stream, 200, &serde_json::json!({"agents":agents}));
        }
        ("GET", "/inbox") => {
            let sel = param("agent");
            let agent_id = match resolve_agent(&sel) {
                Ok(id) => id,
                Err((status, msg)) => {
                    reply(&mut stream, status, &serde_json::json!({"error":msg}));
                    return;
                }
            };
            let inbox = match mailbox::inbox_checked(store, &agent_id) {
                Ok(v) => v,
                Err(e) => {
                    reply(&mut stream, 500, &serde_json::json!({"error": format!("event log damaged: {e}")}));
                    return;
                }
            };
            let items: Vec<_> = inbox
                .iter()
                .map(|e| serde_json::json!({"id":e.id.to_string(),"from":e.from,"text":e.text}))
                .collect();
            reply(&mut stream, 200, &serde_json::json!({"inbox":items}));
        }
        ("POST", "/mail") => {
            // Sender forced (audit regression): a token holder must
            // not mail while claiming to be another agent.
            let from = "api";
            let to = json["to"].as_str().unwrap_or("");
            let text = json["text"].as_str().unwrap_or("");
            if to.trim().is_empty() || text.trim().is_empty() {
                reply_idem!( 400, serde_json::json!({"error":"to and text are required"}));
                return;
            }
            if text.len() > 65_536 {
                reply_idem!( 413, serde_json::json!({"error":"mail text is over 64KB"}));
                return;
            }
            let to_id = match resolve_agent(to) {
                Ok(id) => id,
                Err((status, msg)) => {
                    reply_idem!(status, serde_json::json!({"error":msg}));
                    return;
                }
            };
            match mailbox::deliver(store, from, &to_id, text) {
                Ok(ev) => reply_idem!(200, serde_json::json!({"delivered":ev.id.to_string(),"to":to_id,"status":"queued"})),
                Err(e) => reply_idem!( 500, serde_json::json!({"error":e.to_string()})),
            }
        }
        ("POST", "/channel") => {
            let from = "api";
            let ch = json["channel"].as_str().unwrap_or("hunt");
            let text = json["text"].as_str().unwrap_or("");
            if text.trim().is_empty() {
                reply_idem!( 400, serde_json::json!({"error":"text is required"}));
                return;
            }
            match mailbox::channel_post_waking(store, from, ch, text) {
                Ok((post, deliveries)) => reply_idem!(200, serde_json::json!({
                    "posted":ch, "id":post.id.to_string(),
                    "waking": deliveries.iter().map(|d| d.to.clone()).collect::<Vec<_>>(),
                    "deliveries": deliveries.iter().map(|d| d.id.to_string()).collect::<Vec<_>>() })),
                Err(e) => reply_idem!( 500, serde_json::json!({"error":e.to_string()})),
            }
        }
        // Run an agent (regression): queues a delivery the wake
        // poller (serve/background/GUI) executes as a background
        // turn, permissions declined. 202 + delivery id; poll
        // GET /delivery?id=N for queued/waking/acked/dead.
        ("POST", "/run") => {
            // Sender is forced: a token holder must not run an
            // agent while claiming to be another agent/owner.
            let from = "api";
            let sel = json["agent"].as_str().or_else(|| json["to"].as_str()).unwrap_or("");
            let text = json["text"].as_str().unwrap_or("");
            if sel.trim().is_empty() || text.trim().is_empty() {
                reply_idem!( 400, serde_json::json!({"error":"agent and text are required"}));
                return;
            }
            if text.len() > 65_536 {
                reply_idem!( 413, serde_json::json!({"error":"run text is over 64KB"}));
                return;
            }
            let agent_id = match resolve_agent(sel) {
                Ok(id) => id,
                Err((status, msg)) => {
                    reply_idem!(status, serde_json::json!({"error":msg}));
                    return;
                }
            };
            match mailbox::deliver(store, from, &agent_id, text) {
                Ok(ev) => reply_idem!(202, serde_json::json!({
                    "delivery": ev.id.to_string(), "agent": agent_id,
                    "status": "queued",
                    "note": "runs as a background turn while serve, background, or the GUI poller is up; poll /delivery?id=" })),
                Err(e) => reply_idem!( 500, serde_json::json!({"error":e.to_string()})),
            }
        }
        ("GET", "/delivery") => {
            let id: u128 = param("id").parse().unwrap_or(0);
            match mailbox::delivery_status_checked(store, id) {
                Ok(Some(d)) => reply_idem!( 200, serde_json::json!({
                    "id": d.id.to_string(), "from": d.from, "to": d.to,
                    "status": d.state, "claims": d.claims,
                    "ts_ms": d.ts_ms.to_string() })),
                Ok(None) => reply_idem!( 404, serde_json::json!({"error":"no such delivery"})),
                Err(e) => reply_idem!( 500, serde_json::json!({"error": format!("event log damaged: {e}")})),
            }
        }
        ("GET", "/deliveries") => {
            let sel = param("agent");
            let agent_id = match resolve_agent(&sel) {
                Ok(id) => id,
                Err((status, msg)) => {
                    reply(&mut stream, status, &serde_json::json!({"error":msg}));
                    return;
                }
            };
            let deliveries = match mailbox::deliveries_for_checked(store, &agent_id, 50) {
                Ok(v) => v,
                Err(e) => {
                    reply(&mut stream, 500, &serde_json::json!({"error": format!("event log damaged: {e}")}));
                    return;
                }
            };
            let items: Vec<_> = deliveries
                .iter().map(|d| serde_json::json!({
                    "id": d.id.to_string(), "from": d.from, "to": d.to,
                    "status": d.state, "claims": d.claims,
                    "ts_ms": d.ts_ms.to_string() })).collect();
            reply(&mut stream, 200, &serde_json::json!({"deliveries": items}));
        }
        ("GET", "/remote/frames") => {
            let after: u64 = param("after").parse().unwrap_or(0);
            let live = crate::extras::remote_stream_live(store)
                && crate::extras::remote_paired(store);
            // Frames only while the session is live+paired: after
            // expiry/revocation the queue must not stay readable.
            // after > newest seq means the viewer is from a previous
            // session (seq restarted): resend from the start.
            // regression: newest-seq probe + since-filtered read,
            // not a full parse of every retained frame per poll.
            let all = if live { crate::extras::remote_frames_poll(store, after) } else { Vec::new() };
            let frames: Vec<_> = all.iter()
                .map(|f| serde_json::json!({"seq":f.seq,"ts_ms":f.ts_ms.to_string(),"kind":f.kind,"data":f.data}))
                .collect();
            reply(&mut stream, 200, &serde_json::json!({
                "live": live,
                "frames": frames,
            }));
        }
        ("POST", "/remote/input") => {
            // Remote input is queued, never self-confirmed: every
            // action needs the owner decision on this machine, so
            // a stolen token alone cannot drive the desktop.
            let coord = |k: &str| json[k].as_i64()
                .filter(|v| (0..=100_000).contains(v)).map(|v| v as i32);
            let action = match json["action"].as_str().unwrap_or("") {
                "screenshot" => crate::extras::CuaAction::Screenshot,
                "click" => match (coord("x"), coord("y")) {
                    (Some(x), Some(y)) => crate::extras::CuaAction::Click { x, y },
                    _ => {
                        reply(&mut stream, 400, &serde_json::json!({"error":"click needs integer x and y in 0..=100000"}));
                        return;
                    }
                },
                "type" => crate::extras::CuaAction::Type {
                    text: json["text"].as_str().unwrap_or("").to_string(),
                },
                "key" => crate::extras::CuaAction::Key {
                    key: json["key"].as_str().unwrap_or("").to_string(),
                },
                _ => {
                    reply(&mut stream, 400, &serde_json::json!({"error":"action must be screenshot, click, type, or key"}));
                    return;
                }
            };
            if let Err(e) = action.validate() {
                reply(&mut stream, 400, &serde_json::json!({"error": e}));
                return;
            }
            // Queue only: the owner approves/rejects on this
            // machine (GUI modal or `remote approve <id>`). The
            // reply carries the id + label, never typed text.
            match crate::extras::remote_input_queue(store, &action) {
                Ok(id) => reply(&mut stream, 200, &serde_json::json!({
                    "queued": action.label(), "id": id,
                    "status": "pending owner confirmation on the host",
                })),
                Err(e) => reply(&mut stream, 403, &serde_json::json!({"error": e})),
            }
        }
        _ => reply(&mut stream, 404, &serde_json::json!({"error":"routes: GET /health /agents /inbox?agent=ID /delivery?id=N /deliveries?agent=ID /remote/viewer /remote/frames?after=N, POST /mail /channel /run /remote/redeem /remote/input"})),
    }
}

// ---------- plugins (MCP manifests) ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// Words in a prompt that auto-select this plugin (auto tool choice).
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Preferred tool; empty means discover via tools/list.
    #[serde(default)]
    pub tool: String,
    /// Env var(s) the user sets themselves, comma-separated when a
    /// server needs several (regression); app never stores values.
    #[serde(default)]
    pub needs_env: String,
}

/// Parsed needs_env list. Our own internal secrets are never
/// plugin env (regression): a planted manifest naming
/// INEEDSPACE_WEBHOOK_* would otherwise be handed the webhook
/// secret and could echo it back through a tool result.
pub fn needs_env_list(raw: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let name = part.trim();
        if name.is_empty() { continue; }
        let valid = name.chars().next()
            .map(|c| c.is_ascii_uppercase() || c == '_').unwrap_or(false)
            && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if !valid {
            return Err(format!("needs_env '{name}' must be an ENV_VAR name"));
        }
        if name.starts_with("INEEDSPACE_")
            || matches!(name, "OPENCODE_SERVER_PASSWORD" | "OPENCODE_PERMISSION") {
            return Err(format!("needs_env '{name}' is an internal app secret, never plugin env"));
        }
        if !out.iter().any(|x| x == name) {
            out.push(name.to_string());
        }
    }
    if out.len() > 8 {
        return Err("needs_env lists over 8 vars".into());
    }
    Ok(out)
}

/// SHA-256 (FIPS 180-4), own implementation: consent binding
/// needs a collision-resistant hash and the crate list stays
/// dependency-light/offline. Verified against the standard
/// test vectors in the unit tests below.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
        0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
        0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
        0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
        0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
        0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
        0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
        0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2];
    let mut h: [u32; 8] = [0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,
                           0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(
                [chunk[4*i], chunk[4*i+1], chunk[4*i+2], chunk[4*i+3]]);
        }
        for i in 16..64 {
            let s0 = w[i-15].rotate_right(7) ^ w[i-15].rotate_right(18) ^ (w[i-15] >> 3);
            let s1 = w[i-2].rotate_right(17) ^ w[i-2].rotate_right(19) ^ (w[i-2] >> 10);
            w[i] = w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch)
                .wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

/// Hash of everything in a manifest that consent covers
/// (regression): name, command, args, needs_env, tool, keywords,
/// description. Canonical JSON of the parsed fields, so
/// whitespace/key-order/unknown-field edits (pinned_version,
/// verified) do not break consent, while any change to what
/// runs, what secrets it gets, or what the owner read does.
pub fn manifest_hash(pl: &Plugin) -> String {
    // Order-insensitive where order carries no meaning, so a
    // harmless reorder does not force a blind re-tick; an
    // unparseable needs_env hashes as itself, never as empty.
    let env = match needs_env_list(&pl.needs_env) {
        Ok(mut list) => { list.sort(); list.join(",") }
        Err(_) => format!("invalid:{}", pl.needs_env),
    };
    let mut keywords: Vec<String> = pl.keywords.iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty()).collect();
    keywords.sort();
    keywords.dedup();
    let canonical = serde_json::json!([
        "ineedspace-plugin-consent-v1",
        pl.name.to_ascii_lowercase(), pl.command, pl.args, env,
        pl.tool, keywords, pl.description,
    ]).to_string();
    sha256_hex(canonical.as_bytes())
}

/// Discover `plugins/*.json` manifests in the data folder. A manifest
/// names a local MCP server command; nothing runs until an agent turn
/// asks for it, and invalid manifests are reported, not hidden.
pub fn plugins(store: &Store) -> (Vec<Plugin>, Vec<String>) {
    let dir = store.root.join("plugins");
    let mut ok: Vec<(Plugin, PathBuf)> = Vec::new();
    let mut bad = Vec::new();
    // Tombstones (regression addendum): a THIRD manifest with a
    // duplicated name found no duplicate in `ok` (both were
    // removed) and ran. Remember every duplicated name.
    let mut dup_names: Vec<String> = Vec::new();
    // Sorted: read_dir order is filesystem-defined, and with
    // duplicate names the first enumerated used to win, so a
    // planted aaa.json could shadow the real manifest.
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .map(|entries| entries.flatten().map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
            .collect())
        .unwrap_or_default();
    paths.sort();
    for p in paths {
        let read = fs::metadata(&p).map_err(|e| e.to_string()).and_then(|m| {
            if m.len() > 256 * 1024 {
                Err("manifest is over 256KB".to_string())
            } else {
                fs::read_to_string(&p).map_err(|e| e.to_string())
            }
        });
        match read.and_then(|t| serde_json::from_str::<Plugin>(&t).map_err(|e| e.to_string()))
        {
            Ok(pl) if valid_plugin(&pl) => {
                if dup_names.iter().any(|n| n.eq_ignore_ascii_case(&pl.name)) {
                    bad.push(format!(
                        "{}: duplicate plugin name '{}'; none of them runs, delete the extras",
                        p.display(), pl.name));
                } else if let Some(pos) = ok.iter()
                    .position(|(x, _)| x.name.eq_ignore_ascii_case(&pl.name)) {
                    // Duplicate name: BOTH are bad, neither
                    // runs. First-wins let a planted manifest
                    // shadow the real one and bait a re-tick.
                    let (first, first_path) = ok.remove(pos);
                    dup_names.push(first.name.clone());
                    bad.push(format!(
                        "{}: duplicate plugin name '{}' (also in {}); neither runs, delete one",
                        first_path.display(), first.name, p.display()));
                    bad.push(format!(
                        "{}: duplicate plugin name '{}' (also in {}); neither runs, delete one",
                        p.display(), pl.name, first_path.display()));
                } else if let Err(e) = needs_env_list(&pl.needs_env) {
                    bad.push(format!("{}: {e}", p.display()));
                } else {
                    ok.push((pl, p));
                }
            }
            Ok(_) => bad.push(format!("{}: name ([A-Za-z0-9._-] 1-128, not reserved), command, and bounded fields are required", p.display())),
            Err(e) => bad.push(format!("{}: {e}", p.display())),
        }
    }
    let mut ok: Vec<Plugin> = ok.into_iter().map(|(pl, _)| pl).collect();
    ok.sort_by(|a, b| a.name.cmp(&b.name));
    (ok, bad)
}

/// Manifest shape the consent surface can honestly show:
/// plain-ASCII name (no homoglyph twins), bounded fields.
fn valid_plugin(pl: &Plugin) -> bool {
    !pl.name.is_empty() && pl.name.len() <= 128
        && pl.name.bytes().all(|b| b.is_ascii_alphanumeric()
            || matches!(b, b'.' | b'_' | b'-'))
        && !pl.name.eq_ignore_ascii_case(crate::browser_mcp::SERVER_NAME)
        && !pl.command.trim().is_empty() && pl.command.len() <= 512
        && !pl.command.chars().any(|c| c.is_control())
        && pl.args.len() <= 64
        && pl.args.iter().all(|a| a.len() <= 4096
            && !a.chars().any(|c| c.is_control()))
        && pl.description.len() <= 2000
        && pl.tool.len() <= 128
        && pl.keywords.len() <= 32
        && pl.keywords.iter().all(|k| k.len() <= 128)
}

/// Why a ticked plugin may not run for an agent, in words the
/// owner can act on. Consent is hash-bound (regression): the tick
/// covers the manifest as it hashed when ticked, nothing else.
pub fn consent_refusal(pl: &Plugin, entry: Option<&str>) -> Option<String> {
    match entry.map(plugin_entry_parts) {
        None => Some(format!(
            "{} (not enabled for this agent; tick it in Settings > Plugins)",
            pl.name)),
        Some((_, None)) => Some(format!(
            "{} (enabled before consent was bound to the manifest; re-tick it in Settings > Plugins)",
            pl.name)),
        Some((_, Some(bound))) if !bound.eq_ignore_ascii_case(&manifest_hash(pl)) =>
            Some(format!(
                "{} (manifest changed since it was enabled; review it and re-tick in Settings > Plugins)",
                pl.name)),
        _ => None,
    }
}

/// The installed plugin an agent may actually run under its
/// consent entries, or the plain refusal reason. Used by the
/// explicit @plugin:tool turn path, which must check the same
/// binding as the MCP-server path, not just the name.
pub fn consented_plugin(store: &Store, allowed: &[String], name: &str)
    -> Result<Plugin, String> {
    let (found, _bad) = plugins(store);
    let pl = found.into_iter()
        .find(|pl| pl.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| format!(
            "No installed plugin '{name}'. Install it, then tick it in Settings > Plugins."))?;
    let entry = allowed.iter()
        .find(|e| plugin_entry_parts(e).0.eq_ignore_ascii_case(&pl.name))
        .map(|e| e.as_str());
    match consent_refusal(&pl, entry) {
        Some(reason) => Err(reason),
        None => Ok(pl),
    }
}

/// Consented plugins as ACP McpServer objects (regression opt-in,
/// regression hash-bound), so an ACP agent gets them as tools in
/// session/new and session/load. Only entries in `allowed`
/// (the agent's consent list) whose bound hash still matches
/// the installed manifest are handed out: an installed
/// manifest alone grants nothing, a changed manifest grants
/// nothing, and env secrets never reach another agent's
/// harness config. Refusals are skipped and named with the
/// re-tick step. Env values come from our own process env at
/// turn time; the app never stores them.
pub fn mcp_servers_for(store: &Store, allowed: &[String])
    -> (Vec<serde_json::Value>, Vec<String>) {
    if allowed.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let (found, bad) = plugins(store);
    let mut skipped: Vec<String> = bad.iter().map(|b| format!("bad manifest: {b}")).collect();
    let mut servers = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for entry in allowed {
        let (name, _) = plugin_entry_parts(entry);
        // Hand-edited roster with two entries for one plugin:
        // first decides, never a duplicate server + refusal.
        if seen.iter().any(|n| n.eq_ignore_ascii_case(name)) { continue; }
        seen.push(name.to_string());
        let Some(pl) = found.iter()
            .find(|pl| pl.name.eq_ignore_ascii_case(name)) else {
            skipped.push(format!("{name} (enabled for this agent but not installed)"));
            continue;
        };
        if let Some(reason) = consent_refusal(pl, Some(entry)) {
            skipped.push(reason);
            continue;
        }
        let mut env = Vec::new();
        let mut missing = false;
        for var in needs_env_list(&pl.needs_env).unwrap_or_default() {
            match std::env::var(&var) {
                Ok(v) if !v.is_empty() => {
                    env.push(serde_json::json!({"name": var, "value": v}));
                }
                _ => { missing = true; break; }
            }
        }
        if missing {
            skipped.push(format!("{} (env not set)", pl.name));
            continue;
        }
        servers.push(serde_json::json!({
            "name": pl.name, "command": pl.command, "args": pl.args, "env": env,
        }));
    }
    (servers, skipped)
}

// ---------- messaging outbox ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OutboxItem {
    /// Stable receiver dedupe id (regression): minted at queue
    /// time, sent as payload `id` + `Idempotency-Key` header
    /// on every attempt, so a retry after a crash mid-POST
    /// carries the SAME id and the receiver can drop the
    /// duplicate. Empty on pre-53 lines; the first send
    /// assigns and persists ids before any POST.
    #[serde(default)]
    pub id: String,
    pub adapter: String, // telegram | whatsapp | discord | slack | webhook
    pub to: String,
    pub text: String,
    pub ts_ms: u128,
    pub status: String, // queued | sending | sent | failed: reason | dead: reason
    /// Real POST attempts (regression). Config failures (missing
    /// env, bad scheme) do not count: fixing the config must
    /// allow an immediate retry, not a backoff wait. Serde
    /// default so pre-47 queue files still parse.
    #[serde(default)]
    pub attempts: u32,
    /// Earliest next automatic retry (ms epoch, 0 = due now).
    #[serde(default)]
    pub next_retry_ms: u128,
    /// When delivery succeeded (0 = legacy/unknown; retention
    /// falls back to ts_ms, which is <= the real send time).
    #[serde(default)]
    pub sent_ms: u128,
}

/// Backoff after the n-th failed POST (regression): 30 s doubling
/// to a 1 h cap. No jitter: one sender process at a time, so
/// there is no thundering herd to spread.
pub fn outbox_backoff_ms(attempts: u32) -> u128 {
    let shift = attempts.saturating_sub(1).min(7);
    (30_000u128 << shift).min(3_600_000)
}

/// Sent retention (regression): delivered items are a receipt,
/// not an archive. Keep 30 days and at most the newest 200;
/// queued/failed/raw lines are never pruned (undelivered).
const OUTBOX_SENT_KEEP_MS: u128 = 30 * 24 * 3600 * 1000;
const OUTBOX_SENT_KEEP_MAX: usize = 200;

/// Dead-letter (regression): after this many real POST attempts
/// an item stops retrying on its own (plain and --force send
/// both skip it). `outbox retry <id>` is the person's
/// explicit revive; it resets the attempt count.
pub const OUTBOX_MAX_ATTEMPTS: u32 = 10;
/// Queue cap (regression): undelivered + damaged lines. Text is
/// capped at 100 KB, so an uncapped queue could grow past
/// the 64 MB checked-read cap and wedge every later send.
pub const OUTBOX_QUEUE_MAX: usize = 1000;
/// Byte cap (regression audit): half the 64 MB checked-read
/// cap, counting serialized items + damaged lines, so a
/// queue of 100 KB texts cannot grow past readability.
pub const OUTBOX_MAX_BYTES: usize = 32 * 1024 * 1024;

fn valid_outbox_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn new_outbox_id(taken: &std::collections::HashSet<String>) -> String {
    loop {
        let id: String = crate::store::os_random_bytes(16)
            .iter().map(|b| format!("{b:02x}")).collect();
        if !taken.contains(&id) { return id; }
    }
}

/// Assign ids where missing/invalid/duplicated (regression).
/// First occurrence of a valid id keeps it (a receiver may
/// already have seen it); later duplicates get fresh ids so
/// two messages never share a dedupe key. Returns changed.
fn normalize_outbox_ids(items: &mut [OutboxItem]) -> bool {
    let mut seen: std::collections::HashSet<String> = items.iter()
        .map(|i| i.id.clone()).filter(|id| valid_outbox_id(id)).collect();
    let mut kept: std::collections::HashSet<String> = Default::default();
    let mut changed = false;
    for item in items.iter_mut() {
        if valid_outbox_id(&item.id) && kept.insert(item.id.clone()) {
            continue;
        }
        item.id = new_outbox_id(&seen);
        seen.insert(item.id.clone());
        kept.insert(item.id.clone());
        changed = true;
    }
    changed
}

fn write_outbox(store: &Store, items: &[OutboxItem], raw: &[String])
    -> std::io::Result<()> {
    let mut text: String = items.iter()
        .map(|i| serde_json::to_string(i).unwrap() + "\n").collect();
    for line in raw {
        text.push_str(line);
        text.push('\n');
    }
    crate::store::write_atomic(&store.root.join("outbox.jsonl"), text.as_bytes())
}

/// Persist ONE item's state by id (regression), under the queue
/// lock, raw damaged lines preserved. The stored record must
/// still be the same message (adapter/to/text/ts): if it was
/// edited or deleted mid-send, refuse instead of marking a
/// different text sent.
fn persist_outbox_item(store: &Store, item: &OutboxItem) -> std::io::Result<()> {
    let _lock = FileLock::acquire(&store.root.join("outbox.lock"))?;
    let (mut items, raw) = outbox_checked(store)?;
    let slot = items.iter_mut().find(|m| m.id == item.id)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound,
            format!("outbox item {} no longer in queue", item.id)))?;
    if slot.adapter != item.adapter || slot.to != item.to
        || slot.text != item.text || slot.ts_ms != item.ts_ms {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
            format!("outbox item {} changed in queue during send", item.id)));
    }
    slot.status = item.status.clone();
    slot.attempts = item.attempts;
    slot.next_retry_ms = item.next_retry_ms;
    slot.sent_ms = item.sent_ms;
    write_outbox(store, &items, &raw)
}

fn prune_sent(items: &mut Vec<OutboxItem>, now: u128) {
    let stamp = |i: &OutboxItem| if i.sent_ms > 0 { i.sent_ms } else { i.ts_ms };
    let mut sent_idx: Vec<usize> = items.iter().enumerate()
        .filter(|(_, i)| i.status == "sent").map(|(n, _)| n).collect();
    sent_idx.sort_by_key(|&n| std::cmp::Reverse(stamp(&items[n])));
    let mut drop = vec![false; items.len()];
    for (rank, &n) in sent_idx.iter().enumerate() {
        if rank >= OUTBOX_SENT_KEEP_MAX
            || now.saturating_sub(stamp(&items[n])) > OUTBOX_SENT_KEEP_MS {
            drop[n] = true;
        }
    }
    let mut n = 0;
    items.retain(|_| { let keep = !drop[n]; n += 1; keep });
}

/// Queue an outbound message. Sending needs the adapter webhook URL in
/// env `INEEDSPACE_WEBHOOK_<ADAPTER>`; without it the item stays queued
/// with a plain reason instead of pretending it sent.
fn normalize_adapter(adapter: &str) -> Option<String> {
    let a = adapter.trim().to_ascii_lowercase();
    (!a.is_empty() && a.len() <= 32
        && a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .then_some(a)
}

pub fn outbox_queue(store: &Store, adapter: &str, to: &str, text: &str) -> std::io::Result<OutboxItem> {
    let invalid = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, m.to_string());
    let adapter = normalize_adapter(adapter)
        .ok_or_else(|| invalid("adapter must be a plain name like telegram or webhook"))?;
    if to.trim().is_empty() || to.len() > 256 {
        return Err(invalid("outbox recipient is empty or over 256 chars"));
    }
    if text.trim().is_empty() || text.len() > 100_000 {
        return Err(invalid("outbox text is empty or over 100KB"));
    }
    // Same lock as outbox_send's rewrites, so a queued item can
    // never be appended mid-rewrite and lost. Checked read
    // first (regression): queue cap + id uniqueness need the
    // current queue, and an unreadable queue fails closed
    // instead of appending blind.
    let _lock = FileLock::acquire(&store.root.join("outbox.lock"))?;
    let (items, raw) = outbox_checked(store)?;
    let undelivered = items.iter()
        .filter(|i| i.status != "sent").count() + raw.len();
    if undelivered >= OUTBOX_QUEUE_MAX {
        return Err(invalid(&format!(
            "outbox queue is full ({undelivered} undelivered, cap {OUTBOX_QUEUE_MAX}); send or retry dead items first")));
    }
    let queued_bytes: usize = items.iter()
        .map(|i| serde_json::to_string(i).map(|t| t.len() + 1).unwrap_or(0))
        .sum::<usize>()
        + raw.iter().map(|l| l.len() + 1).sum::<usize>();
    if queued_bytes + text.len() > OUTBOX_MAX_BYTES {
        return Err(invalid(&format!(
            "outbox queue is full ({queued_bytes} bytes, cap {OUTBOX_MAX_BYTES}); send first to free space")));
    }
    let taken: std::collections::HashSet<String> =
        items.iter().map(|i| i.id.clone()).collect();
    let item = OutboxItem {
        id: new_outbox_id(&taken),
        adapter,
        to: to.trim().to_string(),
        text: text.to_string(),
        ts_ms: now_ms(),
        status: "queued".into(),
        attempts: 0,
        next_retry_ms: 0,
        sent_ms: 0,
    };
    let path = store.root.join("outbox.jsonl");
    let mut f = crate::store::open_append_guarded(&path)?;
    // Torn tail (regression): truncate under outbox.lock, never
    // terminate into a damaged middle line.
    crate::store::truncate_torn_tail(&mut f)?;
    writeln!(f, "{}", serde_json::to_string(&item).unwrap())?;
    f.sync_data()?;
    Ok(item)
}

/// Revive one failed/dead item by id or unique id prefix
/// (regression). Dead items get a fresh attempt count; failed
/// items keep theirs but become due now. Refuses while a
/// send is running: the sender's per-item persist would
/// overwrite the revive with its own outcome.
pub fn outbox_retry(store: &Store, id_prefix: &str) -> std::io::Result<OutboxItem> {
    let invalid = |m: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, m);
    let prefix = id_prefix.trim();
    if prefix.len() < 8 || prefix.len() > 128
        || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(invalid("outbox retry needs an id or unique id prefix (8+ chars, see outbox list)".into()));
    }
    let _send_lock = FileLock::try_acquire(&store.root.join("outbox-send.lock"))
        .map_err(|_| invalid("an outbox send is running; retry after it finishes".into()))?;
    let _lock = FileLock::acquire(&store.root.join("outbox.lock"))?;
    let (mut items, raw) = outbox_checked(store)?;
    let matches: Vec<usize> = items.iter().enumerate()
        .filter(|(_, i)| i.id == prefix || i.id.starts_with(prefix))
        .map(|(n, _)| n).collect();
    let idx = match matches.len() {
        0 => return Err(invalid(format!("no outbox item with id starting '{prefix}'"))),
        1 => matches[0],
        n => return Err(invalid(format!("id prefix '{prefix}' matches {n} items; use more of the id"))),
    };
    let item = &mut items[idx];
    if item.status == "sent" {
        return Err(invalid(format!("outbox item {} is already sent", item.id)));
    }
    if item.status == "queued" {
        return Err(invalid(format!("outbox item {} is already queued", item.id)));
    }
    if item.status.starts_with("dead") || item.attempts >= OUTBOX_MAX_ATTEMPTS {
        item.attempts = 0;
    }
    item.status = "queued".into();
    item.next_retry_ms = 0;
    let out = item.clone();
    write_outbox(store, &items, &raw)?;
    Ok(out)
}

/// Checked outbox read (regression): only NotFound is an empty
/// outbox. Any other read error is reported, never treated as
/// empty -- outbox_send rewrites the file, so an unreadable
/// queue read as empty would be wiped by the rewrite. Lines
/// that do not parse (torn append, hand edit) come back raw so
/// the rewrite preserves them verbatim instead of silently
/// dropping a queued message a person could still recover.
fn outbox_checked(store: &Store) -> std::io::Result<(Vec<OutboxItem>, Vec<String>)> {
    let bytes = match crate::store::read_file_guarded(
        &store.root.join("outbox.jsonl"), 64 * 1024 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(e),
    };
    let mut items = Vec::new();
    let mut raw = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
        // Lossy per line: one bad byte must not hide the rest.
        let text = String::from_utf8_lossy(line).into_owned();
        match serde_json::from_str::<OutboxItem>(&text) {
            Ok(item) => items.push(item),
            Err(_) => raw.push(text),
        }
    }
    Ok((items, raw))
}

pub fn outbox(store: &Store) -> Vec<OutboxItem> {
    outbox_checked(store).map(|(items, _)| items).unwrap_or_default()
}

/// Checked list for CLI (regression audit): an unreadable or
/// over-cap queue must surface as an error, never as an
/// empty clean list.
pub fn outbox_list_checked(store: &Store)
    -> std::io::Result<(Vec<OutboxItem>, Vec<String>)> {
    outbox_checked(store)
}

/// Damaged/unparseable queue lines (regression): preserved
/// verbatim by rewrites since regression, but invisible in
/// `outbox list`, so a torn message looked simply gone.
/// Callers surface these so a person can recover the text.
pub fn outbox_raw_lines(store: &Store) -> Vec<String> {
    outbox_checked(store).map(|(_, raw)| raw).unwrap_or_default()
}

/// Env var holding an adapter webhook URL. Hyphens map to
/// underscores (regression): `INEEDSPACE_WEBHOOK_MY-ADAPTER` cannot
/// be set from a shell, so a hyphenated adapter queued forever.
fn webhook_env_name(adapter: &str) -> String {
    format!("INEEDSPACE_WEBHOOK_{}",
        adapter.to_uppercase().replace('-', "_"))
}

pub fn adapter_ready(adapter: &str) -> bool {
    let Some(adapter) = normalize_adapter(adapter) else { return false };
    std::env::var(webhook_env_name(&adapter))
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}


/// Send every queued outbox item to its adapter webhook
/// (`INEEDSPACE_WEBHOOK_<ADAPTER>`). http:// posts directly; https://
/// posts through the system curl (TLS + cert verification by curl,
/// payload on stdin so it never lands in argv/ps). No curl = plain
/// failure, never faked. Status rewritten: sent, or failed + reason.
/// Items inside their backoff window are skipped (regression);
/// `outbox_send_force` is the person's explicit override.
pub fn outbox_send(store: &Store) -> Vec<OutboxItem> {
    outbox_send_inner(store, false)
}

pub fn outbox_send_force(store: &Store) -> Vec<OutboxItem> {
    outbox_send_inner(store, true)
}

fn outbox_send_inner(store: &Store, force: bool) -> Vec<OutboxItem> {
    // One sender at a time across processes (send lock held for the
    // whole run): two concurrent sends must never POST twice. The
    // queue lock stays separate so queueing is not blocked.
    let synthetic = |status: String| vec![OutboxItem {
        id: String::new(), adapter: "outbox".into(), to: String::new(),
        text: String::new(), ts_ms: now_ms(),
        attempts: 0, next_retry_ms: 0, sent_ms: 0, status,
    }];
    let _send_lock = match FileLock::acquire(&store.root.join("outbox-send.lock")) {
        Ok(l) => l,
        Err(e) => return synthetic(format!(
            "failed: another outbox send holds the lock ({e}); nothing sent by this run")),
    };
    // Initial checked read + id migration (regression): legacy,
    // invalid, and duplicated ids are assigned fresh stable
    // ids and persisted BEFORE any POST, so every attempt
    // carries a dedupe id the receiver can trust. Exhausted
    // failed items become dead here too. An unreadable queue
    // is never sent-from or rewritten as empty (regression).
    let mut items = {
        let _lock = match FileLock::acquire(&store.root.join("outbox.lock")) {
            Ok(l) => l,
            Err(e) => return synthetic(format!(
                "failed: outbox lock unavailable ({e}); nothing sent")),
        };
        let (mut items, raw) = match outbox_checked(store) {
            Ok(pair) => pair,
            Err(e) => return synthetic(format!(
                "failed: outbox could not be read ({e}); nothing sent, queue left untouched")),
        };
        let mut changed = normalize_outbox_ids(&mut items);
        for item in items.iter_mut() {
            if item.status.starts_with("failed")
                && !item.status.contains("(Retry-After")
                && item.attempts >= OUTBOX_MAX_ATTEMPTS {
                item.status = format!(
                    "dead: {} after {} attempts; outbox retry {} to try again",
                    item.status.trim_start_matches("failed: "),
                    item.attempts, item.id);
                item.next_retry_ms = 0;
                changed = true;
            }
        }
        if changed {
            if let Err(e) = write_outbox(store, &items, &raw) {
                return synthetic(format!(
                    "failed: outbox ids could not be saved ({e}); nothing sent"));
            }
        }
        items
    };
    let now = now_ms();
    // Due: queued, failed, or a crashed claim left in
    // "sending" (the send lock proves no live sender owns
    // it). Dead never retries on its own, --force included;
    // only `outbox retry <id>` revives it (regression).
    let due = |i: &OutboxItem| (i.status == "queued"
        || i.status == "sending"
        || i.status.starts_with("failed"))
        && (force || i.next_retry_ms <= now);
    for n in 0..items.len() {
        if !due(&items[n]) { continue; }
        let mut item = items[n].clone();
        let env = webhook_env_name(&item.adapter);
        let url = match std::env::var(&env) {
            Ok(u) if !u.is_empty() => u,
            // Config failure: no attempt counted, no backoff,
            // so setting the env retries immediately.
            _ => {
                item.status = format!("failed: set {env} to the adapter webhook URL");
                item.next_retry_ms = 0;
                match persist_outbox_item(store, &item) {
                    Ok(()) => { items[n] = item; continue; }
                    Err(e) => {
                        item.status = format!("{} (status could not be saved: {e})", item.status);
                        items[n] = item;
                        break;
                    }
                }
            }
        };
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            item.status = "failed: webhook URL must start with http:// or https://".into();
            item.next_retry_ms = 0;
            match persist_outbox_item(store, &item) {
                Ok(()) => { items[n] = item; continue; }
                Err(e) => {
                    item.status = format!("{} (status could not be saved: {e})", item.status);
                    items[n] = item;
                    break;
                }
            }
        }
        // Claim before POST (regression): attempts+1 and status
        // "sending" hit disk first. A crash during the POST
        // leaves a sending record with the same dedupe id;
        // the next send retries it and the receiver can drop
        // the duplicate by Idempotency-Key.
        item.attempts = item.attempts.saturating_add(1);
        item.status = "sending".into();
        item.next_retry_ms = 0;
        if let Err(e) = persist_outbox_item(store, &item) {
            item.attempts = item.attempts.saturating_sub(1);
            item.status = format!(
                "failed: claim could not be saved ({e}); not sent");
            items[n] = item;
            break;
        }
        let outcome = post_webhook(&url, &item);
        let mut stop = false;
        match outcome {
            Ok(out) if (200..300).contains(&out.code) => {
                item.sent_ms = now_ms();
                item.next_retry_ms = 0;
                item.status = "sent".into();
            }
            Ok(out) => {
                let backoff = outbox_backoff_ms(item.attempts)
                    .max(out.retry_after_ms.unwrap_or(0));
                item.next_retry_ms = now_ms() + backoff;
                let retry_note = out.retry_after_ms
                    .map(|ms| format!(" (Retry-After {}s)", ms.div_ceil(1000)))
                    .unwrap_or_default();
                // A server-requested wait (429/503 +
                // Retry-After) is not poison: it does not
                // dead-letter (regression audit).
                let server_wait = out.retry_after_ms.is_some()
                    && matches!(out.code, 429 | 503);
                item.status = if item.attempts >= OUTBOX_MAX_ATTEMPTS
                    && !server_wait {
                    item.next_retry_ms = 0;
                    format!("dead: webhook answered HTTP {}{retry_note} after {} attempts; outbox retry {} to try again",
                        out.code, item.attempts, item.id)
                } else {
                    format!("failed: webhook answered HTTP {}{retry_note}", out.code)
                };
            }
            // Config error: not an attempt, no backoff. Roll
            // the claim's attempt count back.
            Err(PostErr::Config(e)) => {
                item.attempts = item.attempts.saturating_sub(1);
                item.next_retry_ms = 0;
                item.status = format!("failed: {e}");
            }
            Err(PostErr::Failed(e)) => {
                item.next_retry_ms = now_ms() + outbox_backoff_ms(item.attempts);
                item.status = if item.attempts >= OUTBOX_MAX_ATTEMPTS {
                    item.next_retry_ms = 0;
                    format!("dead: {e} after {} attempts; outbox retry {} to try again",
                        item.attempts, item.id)
                } else {
                    format!("failed: {e}")
                };
            }
        }
        // Persist THIS item before touching the next (loop
        // 53): a crash mid-batch no longer loses earlier
        // sent statuses and re-POSTs them. A persist failure
        // stops the batch: more POSTs would pile up more
        // unsaved outcomes.
        if let Err(e) = persist_outbox_item(store, &item) {
            if item.status == "sent" {
                item.status = format!(
                    "failed: sent but status could not be saved ({e}); may resend with same id {}",
                    item.id);
            } else {
                item.status = format!("{} (status could not be saved: {e})", item.status);
            }
            stop = true;
        }
        items[n] = item;
        if stop { break; }
    }
    // Retention (regression) on a fresh checked read, so items
    // queued during the send ride through and sent receipts
    // cannot pile up forever. Outcomes are already persisted
    // per item; a prune-write failure does not unsave them,
    // so return the fresh records either way.
    let _lock = match FileLock::acquire(&store.root.join("outbox.lock")) {
        Ok(l) => l,
        Err(_) => return items,
    };
    match outbox_checked(store) {
        Ok((mut merged, raw)) => {
            // Items queued mid-send may still lack ids only
            // if hand-written; normalize so list/retry can
            // name them, without touching their status.
            normalize_outbox_ids(&mut merged);
            prune_sent(&mut merged, now_ms());
            let _ = write_outbox(store, &merged, &raw);
            merged
        }
        Err(_) => items,
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Status code from a (possibly partial) HTTP response head.
/// Only a complete status line counts, so a code split across
/// reads is never misread.
fn webhook_status(resp: &[u8]) -> Option<u16> {
    // LF-only servers count too (regression audit): requiring
    // CRLF turned their 200 into a timeout + duplicate retry.
    let line_end = resp.iter().position(|b| *b == b'\n')?;
    let line = String::from_utf8_lossy(&resp[..line_end]);
    let mut parts = line.split_whitespace();
    if !parts.next()?.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

/// Config errors (bad URL, missing curl, curl config) are
/// not POST attempts (regression audit): fixing the config must
/// retry immediately, not after up to 1 h of backoff.
enum PostErr {
    Config(String),
    Failed(String),
}

/// One webhook answer (regression): status plus the receiver's
/// Retry-After (delta-seconds form) when it sent one, so a
/// 429/503 backoff honors the receiver instead of guessing.
struct PostOutcome {
    code: u16,
    retry_after_ms: Option<u128>,
}

/// Retry-After from a response head, capped at 24 h: both
/// delta-seconds and HTTP-date (IMF-fixdate, regression).
/// Last head wins, so interim 1xx heads cannot plant a
/// value for the final answer.
fn retry_after_ms(head: &[u8]) -> Option<u128> {
    retry_after_ms_at(head, now_ms())
}

fn retry_after_ms_at(head: &[u8], now: u128) -> Option<u128> {
    let text = String::from_utf8_lossy(head);
    let mut found = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("HTTP/") {
            found = None;
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("retry-after") {
                let value = value.trim();
                if let Ok(secs) = value.parse::<u64>() {
                    found = Some((secs.min(86_400) as u128) * 1000);
                } else if let Some(at) = http_date_ms(value) {
                    found = Some(at.saturating_sub(now).min(86_400_000));
                }
            }
        }
    }
    found
}

/// IMF-fixdate ("Wed, 21 Oct 2015 07:28:00 GMT") to epoch
/// ms. Weekday name is not cross-checked (receivers send
/// it, nothing depends on it); GMT only, per RFC 9110.
fn http_date_ms(v: &str) -> Option<u128> {
    let (_, rest) = v.split_once(", ")?;
    let mut it = rest.split_whitespace();
    let day: u32 = it.next()?.parse().ok()?;
    let month = match it.next()? {
        "Jan" => 1, "Feb" => 2, "Mar" => 3, "Apr" => 4,
        "May" => 5, "Jun" => 6, "Jul" => 7, "Aug" => 8,
        "Sep" => 9, "Oct" => 10, "Nov" => 11, "Dec" => 12,
        _ => return None,
    };
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':');
    let (h, m, sec): (u32, u32, u32) = (
        hms.next()?.parse().ok()?,
        hms.next()?.parse().ok()?,
        hms.next()?.parse().ok()?);
    if it.next()? != "GMT" || it.next().is_some()
        || !(1..=31).contains(&day) || h > 23 || m > 59 || sec > 60
        || !(1970..=9999).contains(&year) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = ((month + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    if days < 0 { return None; }
    Some((days as u128 * 86_400 + h as u128 * 3600
        + m as u128 * 60 + sec.min(59) as u128) * 1000)
}

fn webhook_body(item: &OutboxItem) -> String {
    serde_json::json!({
        "id": item.id, "adapter": item.adapter,
        "to": item.to, "text": item.text,
    }).to_string()
}

fn post_webhook(url: &str, item: &OutboxItem) -> Result<PostOutcome, PostErr> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return post_webhook_https(url, item);
    }
    if !lower.starts_with("http://") {
        return Err(PostErr::Config(
            "webhook URL must start with http:// or https://".into()));
    }
    let rest = &url[7..];
    // Fragment is client-side only; never send it to the server.
    let rest = rest.split('#').next().unwrap_or(rest);
    let (hostport, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    if path.contains(['\r', '\n', ' ']) || hostport.contains(['\r', '\n', ' ', '@']) {
        return Err(PostErr::Config("webhook URL has invalid characters".into()));
    }
    // Default port 80, and try every resolved address (loop
    // 46 audit): localhost resolving to ::1 first must not
    // strand a server listening on 127.0.0.1.
    let resolve_target = if hostport.rsplit(':').next()
        .map(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false) && hostport.contains(':')
    {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    };
    let addrs: Vec<std::net::SocketAddr> = {
        use std::net::ToSocketAddrs;
        resolve_target.to_socket_addrs().map(|a| a.collect())
            .unwrap_or_default()
    };
    if addrs.is_empty() {
        return Err(PostErr::Failed(format!("webhook {hostport} cannot be resolved")));
    }
    let mut stream = None;
    let mut last_err = String::new();
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, Duration::from_secs(5)) {
            Ok(s) => { stream = Some(s); break; }
            Err(e) => last_err = e.to_string(),
        }
    }
    let mut stream = stream.ok_or_else(||
        PostErr::Failed(format!("webhook {hostport} unreachable: {last_err}")))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let body = webhook_body(item);
    write!(stream, "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nIdempotency-Key: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", item.id, body.len())
        .map_err(|e| PostErr::Failed(e.to_string()))?;
    // Read headers only, never the body (regression): a keep-alive
    // webhook that ignores `Connection: close` used to hold
    // read_to_end until the 10 s timeout, so a delivered 200
    // read as failure and the retry POSTed a duplicate. The
    // status line is the whole answer we need; interim 1xx
    // heads are skipped. Bytes, not String: a non-UTF8 body
    // must not turn a 200 into a resend either.
    let mut resp: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut status_since: Option<std::time::Instant> = None;
    loop {
        let remaining = header_deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            // A status already in hand beats the deadline:
            // the POST landed, only its head dripped.
            if let Some(code) = webhook_status(&resp)
                .filter(|c| !(100..200).contains(c)) {
                return Ok(PostOutcome {
                    code, retry_after_ms: retry_after_ms(&resp) });
            }
            return Err(PostErr::Failed("webhook response timed out".into()));
        }
        let read_cap = match status_since {
            Some(t) => remaining.min(
                Duration::from_secs(2).saturating_sub(t.elapsed())
                    .max(Duration::from_millis(50))),
            None => remaining.min(Duration::from_secs(10)),
        };
        stream.set_read_timeout(Some(read_cap)).ok();
        if let Some(code) = webhook_status(&resp) {
            if !(100..200).contains(&code) || code == 101 {
                // Wait for the full head (regression) so a
                // Retry-After header is not missed by
                // returning on the status line alone. The
                // deadline/EOF paths below still return the
                // code if the head never completes.
                if find_subslice(&resp, b"\r\n\r\n").is_some()
                    || find_subslice(&resp, b"\n\n").is_some() {
                    return Ok(PostOutcome {
                        code, retry_after_ms: retry_after_ms(&resp) });
                }
                // Cap the head wait at 2 s after the status
                // line: a server that never finishes its
                // head must not hold the batch for 15 s.
                let since = *status_since
                    .get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= Duration::from_secs(2) {
                    return Ok(PostOutcome {
                        code, retry_after_ms: retry_after_ms(&resp) });
                }
            }
            // Interim head complete? Drop it and read the final.
            if let Some(end) = find_subslice(&resp, b"\r\n\r\n") {
                resp.drain(..end + 4);
                continue;
            }
            if let Some(end) = find_subslice(&resp, b"\n\n") {
                resp.drain(..end + 2);
                continue;
            }
        }
        if resp.len() > 65_536 {
            return Err(PostErr::Failed("webhook response headers too large".into()));
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => resp.extend_from_slice(&chunk[..n]),
            Err(e) => {
                // A status already in hand beats a late read error.
                if let Some(code) = webhook_status(&resp) {
                    if !(100..200).contains(&code) {
                        return Ok(PostOutcome {
                            code, retry_after_ms: retry_after_ms(&resp) });
                    }
                }
                return Err(PostErr::Failed(e.to_string()));
            }
        }
    }
    webhook_status(&resp)
        .filter(|c| !(100..200).contains(c))
        .map(|code| PostOutcome { code, retry_after_ms: retry_after_ms(&resp) })
        .ok_or_else(|| PostErr::Failed("webhook sent no HTTP status".into()))
}

/// https via system curl: payload on stdin (--data-binary @-), status
/// code printed by curl. INEEDSPACE_CURL overrides the binary (tests).
fn post_webhook_https(url: &str, item: &OutboxItem) -> Result<PostOutcome, PostErr> {
    if url.contains(['\n', '\r']) {
        return Err(PostErr::Config("webhook URL contains a newline".into()));
    }
    let curl = std::env::var("INEEDSPACE_CURL").unwrap_or_else(|_| "curl".into());
    let body = webhook_body(item);
    // URL (which can carry a secret path) goes in a 0600 curl config
    // file, never argv where any local user can read it from ps.
    // Payload stays on stdin. The guard removes it on EVERY exit
    // (regression audit): early returns used to leak the secret URL
    // into the shared temp dir indefinitely.
    struct CfgGuard(PathBuf);
    impl Drop for CfgGuard {
        fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
    }
    let nonce: String = crate::store::os_random_bytes(6).iter().map(|b| format!("{b:02x}")).collect();
    let cfg_path = std::env::temp_dir().join(format!(
        "ineedspace-curl-{}-{nonce}.cfg", std::process::id()));
    let guard = CfgGuard(cfg_path.clone());
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&cfg_path)
            .map_err(|e| PostErr::Config(format!("curl config: {e}")))?;
        // Secret URL inside: owner-only before writing it.
        crate::store::restrict_private(&cfg_path)
            .map_err(|e| PostErr::Config(format!("curl config permissions: {e}")))?;
        let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
        writeln!(f, "url = \"{escaped}\"")
            .map_err(|e| PostErr::Config(e.to_string()))?;
    }
    let cfg_arg = cfg_path.to_string_lossy().to_string();
    // curl --max-time bounds the transfer; run_output bounds the
    // process itself (a wrapper named curl could hang forever).
    let mut curl_cmd = std::process::Command::new(&curl);
    crate::harness::clean_env(&mut curl_cmd);
    // -D - dumps response headers to stdout before the -w
    // code (regression), so Retry-After survives the curl path.
    // The dedupe id is not a secret; it rides argv as a
    // header, unlike the webhook URL in the config file.
    let idem_header = format!("Idempotency-Key: {}", item.id);
    curl_cmd.args(["-q", "-sS", "--max-time", "15", "-D", "-",
                   "-o", if cfg!(windows) { "NUL" } else { "/dev/null" },
                   "-w", "%{http_code}",
                   "-X", "POST", "-H", "Content-Type: application/json",
                   "-H", &idem_header,
                   "--data-binary", "@-", "-K", &cfg_arg]);
    let run = crate::child::run_output(
        &mut curl_cmd,
        &format!("https webhook curl '{curl}'"),
        Some(body.as_bytes()), Duration::from_secs(20), 64 * 1024);
    // Remove explicitly so failure surfaces (Windows: a still-
    // open cfg silently left the secret behind, send reported
    // fine). The guard remains as the early-return backstop.
    let removed = fs::remove_file(&cfg_path);
    std::mem::forget(guard);
    if let Err(e) = removed {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(PostErr::Failed(format!(
                "curl config {} could not be removed ({e}); delete it, it holds the webhook URL",
                cfg_path.display())));
        }
    }
    let out = run.map_err(|e| {
        // Missing/unrunnable curl is config, not a POST attempt.
        if e.contains("failed to start") { PostErr::Config(e) }
        else { PostErr::Failed(e) }
    })?;
    if !out.status.success() {
        return Err(PostErr::Failed(format!("https webhook curl failed: {}",
            String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>())));
    }
    // Stdout is headers then the bare -w code on its own
    // tail; a mock/old curl printing only the code parses too.
    let text = String::from_utf8_lossy(&out.stdout);
    let code = text.trim_end().lines().last()
        .and_then(|l| l.trim().parse::<u16>().ok())
        .ok_or_else(|| PostErr::Failed("https webhook sent no HTTP status".into()))?;
    Ok(PostOutcome { code, retry_after_ms: retry_after_ms(&out.stdout) })
}

// ---------- plugin execution (MCP over stdio) ----------

/// Sandbox cwd for plugin processes: a dedicated folder inside the
/// data dir, so a plugin's relative-path writes land there instead of
/// wherever ineedspace happened to be launched from.
fn plugin_sandbox(store: Option<&Store>) -> PathBuf {
    let dir = match store {
        Some(st) => st.root.join("plugin-sandbox"),
        None => std::env::temp_dir().join("ineedspace-plugin-sandbox"),
    };
    let _ = fs::create_dir_all(&dir);
    dir
}

/// One MCP stdio session: initialize, then one request, return result.
fn plugin_request_in(plugin: &Plugin, method: &str, params: serde_json::Value, store: Option<&Store>) -> Result<serde_json::Value, String> {
    let env_names = needs_env_list(&plugin.needs_env)
        .map_err(|e| format!("Plugin '{}': {e}", plugin.name))?;
    let missing: Vec<&str> = env_names.iter().map(|s| s.as_str())
        .filter(|n| std::env::var(n).map(|v| v.is_empty()).unwrap_or(true))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Plugin '{}' needs {} set in your environment first. The app never stores it; set it, restart ineedspace, then retry.",
            plugin.name, missing.join(", ")
        ));
    }
    // Resolve + command_for, like ACP: on Windows npx is
    // npx.cmd and CreateProcess cannot run a .cmd directly,
    // so the raw spawn broke every npx catalog plugin there.
    // Unresolved keeps the raw command so the spawn error
    // still names exactly what was configured.
    let arg_refs: Vec<&str> = plugin.args.iter().map(|a| a.as_str()).collect();
    let mut cmd = match crate::harness::resolve(&plugin.command) {
        Some(program) => crate::harness::command_for(&program, &arg_refs),
        None => {
            let mut c = std::process::Command::new(&plugin.command);
            c.args(&plugin.args);
            c
        }
    };
    crate::harness::clean_env(&mut cmd);
    for name in &env_names {
        if let Ok(v)=std::env::var(name){ cmd.env(name,v); }
    }
    let mut child = crate::child::no_window(&mut cmd)
        .current_dir(plugin_sandbox(store))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Plugin '{}' command '{}' failed to start: {e}", plugin.name, plugin.command))?;
    let mut stdin = child.stdin.take().ok_or("plugin stdin closed")?;
    // Writer thread + bounded queue: a plugin that never reads
    // stdin must not block us inside write() on a large tool
    // argument, past every deadline below.
    let (stdin_tx, stdin_rx) = std::sync::mpsc::sync_channel::<String>(4);
    std::thread::spawn(move || {
        while let Ok(line) = stdin_rx.recv() {
            if writeln!(stdin, "{line}").is_err() || stdin.flush().is_err() { break; }
        }
    });
    let stdout = child.stdout.take().ok_or("plugin stdout closed")?;
    // Bounded channel + per-line cap: a flooding/hung plugin must
    // not grow our memory without bound while we wait for one id.
    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(64);
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        let mut reader = std::io::BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            match reader.by_ref().take(1_000_001).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line.len() > 1_000_000 { break; } // oversized line: drop session
                    if tx.send(String::from_utf8_lossy(&line).to_string()).is_err() { break; }
                }
            }
        }
    });
    let send = |v: serde_json::Value| -> Result<(), String> {
        let mut line = v.to_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            match stdin_tx.try_send(line) {
                Ok(()) => return Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(back)) => {
                    line = back;
                    if std::time::Instant::now() >= deadline {
                        return Err("plugin is not reading its input (timed out after 15s)".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) =>
                    return Err("plugin closed its input".into()),
            }
        }
    };
    let wait_id = |rx: &std::sync::mpsc::Receiver<String>, id: u64| -> Result<serde_json::Value, String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() { return Err("plugin timed out after 15s".into()); }
            let line = rx.recv_timeout(left).map_err(|_| "plugin closed or timed out".to_string())?;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if v.get("id").and_then(|i| i.as_u64()) == Some(id) { return Ok(v); }
            }
        }
    };
    let result = (|| -> Result<serde_json::Value, String> {
        send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"ineedspace","version":"0.1.0"}}}))?;
        let init = wait_id(&rx, 1)?;
        if let Some(err) = init.get("error") {
            return Err(format!("plugin initialize error: {err}"));
        }
        send(serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        send(serde_json::json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}))?;
        let resp = wait_id(&rx, 2)?;
        if let Some(err) = resp.get("error") {
            return Err(format!("plugin {method} error: {err}"));
        }
        Ok(resp.pointer("/result").cloned().unwrap_or(serde_json::Value::Null))
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Run one MCP tool on a plugin server, return the text content.
pub fn plugin_call(plugin: &Plugin, tool: &str, arguments: serde_json::Value) -> Result<String, String> {
    plugin_call_in(plugin, tool, arguments, None)
}

pub fn plugin_call_in(plugin: &Plugin, tool: &str, arguments: serde_json::Value, store: Option<&Store>) -> Result<String, String> {
    let result = plugin_request_in(plugin, "tools/call", serde_json::json!({"name":tool,"arguments":arguments}), store)?;
    let texts: Vec<String> = result.pointer("/content")
        .and_then(|c| c.as_array())
        .map(|a| a.iter().filter_map(|i| i.get("text").and_then(|t| t.as_str()).map(String::from)).collect())
        .unwrap_or_default();
    // MCP tool-level failure: result.isError, not a JSON-RPC error.
    // Surface it as an error, never as a successful tool output.
    if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
        let msg = if texts.is_empty() { result.to_string() } else { texts.join("\n") };
        return Err(format!("plugin '{}' tool '{tool}' failed: {msg}", plugin.name));
    }
    if texts.is_empty() { Ok(result.to_string()) } else { Ok(texts.join("\n")) }
}

/// Discover a plugin's tools via tools/list: (name, description).
pub fn plugin_list_tools(plugin: &Plugin) -> Result<Vec<(String, String)>, String> {
    plugin_list_tools_in(plugin, None)
}

fn plugin_list_tools_in(plugin: &Plugin, store: Option<&Store>) -> Result<Vec<(String, String)>, String> {
    let result = plugin_request_in(plugin, "tools/list", serde_json::json!({}), store)?;
    Ok(result.pointer("/tools").and_then(|t| t.as_array()).map(|a| {
        a.iter().filter_map(|t| {
            let name = t.get("name")?.as_str()?.to_string();
            let desc = t.get("description").and_then(|d| d.as_str()).unwrap_or("").to_string();
            Some((name, desc))
        }).collect()
    }).unwrap_or_default())
}

/// Find a plugin by name and call a tool on it.
pub fn plugin_call_named(store: &Store, name: &str, tool: &str, arguments: serde_json::Value) -> Result<String, String> {
    let (ok, _bad) = plugins(store);
    let pl = ok.iter().find(|p| p.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| format!("No plugin named '{name}'. Drop its manifest into the plugins folder, then retry."))?;
    plugin_call_in(pl, tool, arguments, Some(store))
}

// ---------- voice hooks ----------

/// Transcribe with the user's local command (`INEEDSPACE_STT_CMD`,
/// receives the audio path as last argument, prints text). No command
/// configured is a plain, actionable error, never a fake transcript.
pub fn transcribe(audio: &std::path::Path) -> Result<String, String> {
    run_voice_cmd("INEEDSPACE_STT_CMD", audio.to_str().unwrap_or(""))
        .map(|s| s.trim().to_string())
}

/// Speak with the user's local command (`INEEDSPACE_TTS_CMD`, receives
/// the text as last argument).
pub fn speak(text: &str) -> Result<String, String> {
    run_voice_cmd("INEEDSPACE_TTS_CMD", text)
}

fn run_voice_cmd(env: &str, arg: &str) -> Result<String, String> {
    let cmd = std::env::var(env).map_err(|_| {
        format!("Voice is not set up yet. Set {env} to your local voice command (for example a whisper or piper wrapper), then retry.")
    })?;
    run_voice_cmd_with(&cmd, arg)
}

pub fn run_voice_cmd_with(cmd: &str, arg: &str) -> Result<String, String> {
    let mut parts = cmd.split_whitespace();
    let program = parts.next().unwrap_or("");
    if program.is_empty() {
        return Err("Voice command is empty. Set it to your local voice command, then retry.".into());
    }
    let args: Vec<String> = parts.map(|s| s.to_string()).collect();
    // Clean env (regression): the voice wrapper must not inherit
    // webhook URLs / API keys sitting in the app environment.
    let mut voice_cmd = std::process::Command::new(program);
    crate::harness::clean_env(&mut voice_cmd);
    voice_cmd.args(&args).arg(arg);
    let out = crate::child::run_output(
        &mut voice_cmd,
        &format!("Voice command '{program}'"), None,
        Duration::from_secs(120), 1024 * 1024)?;
    if !out.status.success() {
        return Err(format!(
            "Voice command '{program}' exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_http_date_form() {
        // 2015-10-21T07:28:00Z == 1445412480 epoch s.
        assert_eq!(http_date_ms("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480_000));
        assert_eq!(http_date_ms("Wed, 21 Oct 2015 07:28:00 PST"), None);
        assert_eq!(http_date_ms("garbage"), None);
        let head = b"HTTP/1.1 429 X\r\nRetry-After: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\n";
        // 60 s before the date: wait 60 s. Past date: 0.
        assert_eq!(retry_after_ms_at(head, 1_445_412_420_000), Some(60_000));
        assert_eq!(retry_after_ms_at(head, 1_445_412_480_000), Some(0));
        // Far future caps at 24 h; delta-seconds still wins as-is.
        assert_eq!(retry_after_ms_at(head, 0), Some(86_400_000));
        let head2 = b"HTTP/1.1 503 X\r\nRetry-After: 5\r\n\r\n";
        assert_eq!(retry_after_ms_at(head2, 0), Some(5_000));
    }

    fn tmp_store() -> Store {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("ins-team-{}-{}", now_ms(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&p);
        Store::open(p).unwrap()
    }

    fn req(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        (out.split_whitespace().nth(1).unwrap().parse().unwrap(), out)
    }

    fn req_idem(port: u16, path: &str, token: &str, key: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        (out.split_whitespace().nth(1).unwrap().parse().unwrap(), out)
    }

        #[test]
    fn remote_viewer_frames_and_input_gate() {
        let store = tmp_store();
        let (port, _h) = serve(Store::open(&store.root).unwrap(), 0).unwrap();
        // Viewer shell needs no token and carries none.
        let (code, body) = req(port, "GET", "/remote/viewer", None, "");
        assert_eq!(code, 200);
        assert!(body.contains("remote viewer"), "{body}");
        assert!(!body.contains(&token(&store)), "token leaked into viewer");
        // Frames need the token.
        let (code, _) = req(port, "GET", "/remote/frames?after=0", None, "");
        assert_eq!(code, 401);
        let tok = token(&store);
        let (code, body) = req(port, "GET", "/remote/frames?after=0", Some(&tok), "");
        assert_eq!(code, 200);
        assert!(body.contains("\"live\":false"), "{body}");
        // Pair + stream + push a frame: viewer transport sees it.
        let pair = crate::extras::remote_pair_create(&store).unwrap();
        assert!(crate::extras::remote_pair_redeem(&store, &pair.code));
        crate::extras::remote_stream_start(&store).unwrap();
        crate::extras::remote_push_frame(&store, "png", "aGk=").unwrap();
        let (code, body) = req(port, "GET", "/remote/frames?after=0", Some(&tok), "");
        assert_eq!(code, 200);
        assert!(body.contains("\"live\":true") && body.contains("aGk="), "{body}");
        let (code, body) = req(port, "GET", "/remote/frames?after=1", Some(&tok), "");
        assert_eq!(code, 200);
        assert!(!body.contains("aGk="), "after-seq filters: {body}");
        // Remote click cannot self-confirm: it queues pending
        // owner confirmation, executes nothing by itself.
        let (code, body) = req(port, "POST", "/remote/input", Some(&tok),
            "{\"action\":\"click\",\"x\":1,\"y\":2}");
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("owner confirmation"), "{body}");
        let pending = crate::extras::remote_pending_inputs(&store);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].label, "click 1,2");
        crate::extras::remote_input_decide(&store, &pending[0].id, false).unwrap();
        let (code, _) = req(port, "POST", "/remote/input", Some(&tok),
            "{\"action\":\"screenshot\"}");
        assert_eq!(code, 200);
        crate::extras::remote_stream_stop(&store).unwrap();
        // Scoped token: redeem the pairing code over the API, use
        // frames, and prove the full API stays shut.
        let pair = crate::extras::remote_pair_create(&store).unwrap();
        let (code, body) = req(port, "POST", "/remote/redeem", None,
            &format!("{{\"code\":\"{}\"}}", pair.code));
        assert_eq!(code, 200, "{body}");
        let scoped = body.split("\"token\":\"").nth(1)
            .and_then(|s| s.split('"').next()).unwrap().to_string();
        assert!(scoped.starts_with("remote-"), "{scoped}");
        assert_ne!(scoped, tok);
        // Code is one-time.
        assert_eq!(req(port, "POST", "/remote/redeem", None,
            &format!("{{\"code\":\"{}\"}}", pair.code)).0, 403);
        crate::extras::remote_stream_start(&store).unwrap();
        crate::extras::remote_push_frame(&store, "png", "aGk=").unwrap();
        let (code, body) = req(port, "GET", "/remote/frames?after=0", Some(&scoped), "");
        assert_eq!(code, 200);
        assert!(body.contains("aGk="), "{body}");
        assert_eq!(req(port, "GET", "/agents", Some(&scoped), "").0, 403);
        assert_eq!(req(port, "GET", "/health", Some(&scoped), "").0, 403);
        assert_eq!(req(port, "POST", "/mail", Some(&scoped),
            "{\"from\":\"api\",\"to\":\"x\",\"text\":\"hi\"}").0, 403);
        // Stop revokes the scoped token; full token still works.
        crate::extras::remote_stream_stop(&store).unwrap();
        assert_eq!(req(port, "GET", "/remote/frames?after=0", Some(&scoped), "").0, 401);
        assert_eq!(req(port, "GET", "/health", Some(&tok), "").0, 200);
    }

#[test]
    fn localhost_api_requires_token_and_delivers_mail() {
        let store = tmp_store();
        store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
        let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
        let (port, _h) = serve(Store::open(&store.root).unwrap(), 0).unwrap();
        assert_eq!(req(port, "GET", "/health", None, "").0, 401);
        let tok = token(&store);
        assert!(!tok.is_empty());
        let (code, body) = req(port, "GET", "/agents", Some(&tok), "");
        assert_eq!(code, 200);
        assert!(body.contains("Scout"), "{body}");
        let (code, _) = req(port, "POST", "/mail", Some(&tok), r#"{"from":"api","to":"hunter","text":"cek scope"}"#);
        assert_eq!(code, 200);
        assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(token_path(&store)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn idempotency_key_replays_without_double_delivery() {
        let store = tmp_store();
        store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
        let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
        let (port, _h) = serve(Store::open(&store.root).unwrap(), 0).unwrap();
        let tok = token(&store);
        let body = r#"{"agent":"hunter","text":"run once"}"#;
        let (c1, b1) = req_idem(port, "/run", &tok, "run-1", body);
        let (c2, b2) = req_idem(port, "/run", &tok, "run-1", body);
        assert_eq!((c1, c2), (202, 202), "{b1} {b2}");
        assert!(b2.contains("idempotent_replay"), "{b2}");
        let id = |b: &str| b.split("\"delivery\":\"").nth(1)
            .and_then(|x| x.split('"').next()).unwrap().to_string();
        assert_eq!(id(&b1), id(&b2), "same delivery replayed");
        assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 1, "no double run");
        // Same key, different body = 409, still one delivery.
        let (c3, _) = req_idem(port, "/run", &tok, "run-1",
            r#"{"agent":"hunter","text":"different"}"#);
        assert_eq!(c3, 409);
        assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 1);
        // Field form works too; bad key rejected; unkeyed still delivers.
        let (c4, _) = req(port, "POST", "/mail", Some(&tok),
            r#"{"from":"api","to":"hunter","text":"hi","idempotency_key":"m-1"}"#);
        let (c5, b5) = req(port, "POST", "/mail", Some(&tok),
            r#"{"from":"api","to":"hunter","text":"hi","idempotency_key":"m-1"}"#);
        assert_eq!((c4, c5), (200, 200));
        assert!(b5.contains("idempotent_replay"), "{b5}");
        assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 2);
        assert_eq!(req_idem(port, "/run", &tok, "bad key!", body).0, 400);
        // Same key on another route is a different record.
        let (c6, _) = req_idem(port, "/mail", &tok, "run-1",
            r#"{"from":"api","to":"hunter","text":"other route"}"#);
        assert_eq!(c6, 200);
        assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 3);
    }

    #[test]
    fn sha256_standard_vectors() {
        assert_eq!(sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn plugins_discovered_and_bad_manifest_reported() {
        let store = tmp_store();
        let dir = store.root.join("plugins");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.json"), r#"{"name":"recon","command":"recon-mcp","args":["--stdio"]}"#).unwrap();
        fs::write(dir.join("b.json"), r#"{"name":"","command":""}"#).unwrap();
        fs::write(dir.join("c.json"), "not json").unwrap();
        let (ok, bad) = plugins(&store);
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].name, "recon");
        assert_eq!(bad.len(), 2);
    }

    #[test]
    fn mcp_servers_skip_unset_env() {
        let store = tmp_store();
        let dir = store.root.join("plugins");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.json"), r#"{"name":"fetch","command":"uvx","args":["mcp-server-fetch"]}"#).unwrap();
        fs::write(dir.join("b.json"), r#"{"name":"needskey","command":"x","needs_env":"UNSET_TEST_KEY_XYZ"}"#).unwrap();
        std::env::remove_var("UNSET_TEST_KEY_XYZ");
        // Consent entries bind the manifest hash (regression).
        let (found, _) = plugins(&store);
        let entry = |name: &str| {
            let pl = found.iter().find(|p| p.name == name).unwrap();
            format!("{}@{}", pl.name, manifest_hash(pl))
        };
        let (servers, skipped) = mcp_servers_for(&store,
            &[entry("fetch"), entry("needskey"), "ghost".into()]);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "fetch");
        assert_eq!(servers[0]["command"], "uvx");
        assert_eq!(skipped, vec!["needskey (env not set)".to_string(), "ghost (enabled for this agent but not installed)".to_string()]);
        // No opt-in = nothing handed out, secrets included.
        let (none, none_skipped) = mcp_servers_for(&store, &[]);
        assert!(none.is_empty() && none_skipped.is_empty());
        // A bare pre-43 name consents to nothing.
        let (legacy, legacy_skipped) =
            mcp_servers_for(&store, &["fetch".into()]);
        assert!(legacy.is_empty());
        assert!(legacy_skipped[0].contains("re-tick"), "{legacy_skipped:?}");
        // Case in the entry name still matches the manifest.
        let upper = entry("fetch").replacen("fetch", "FETCH", 1);
        let (only, _) = mcp_servers_for(&store, &[upper]);
        assert_eq!(only.len(), 1);
    }

    #[test]
    fn outbox_sends_to_local_webhook_mock() {
        let store = tmp_store();
        // Local webhook mock: capture one POST, answer 200.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            data.extend_from_slice(&buf[..n]);
                            let text = String::from_utf8_lossy(&data).to_string();
                            if text.contains("finding baru") { break; }
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&data).to_string());
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            }
        });
        std::env::set_var("INEEDSPACE_WEBHOOK_TELEGRAM", format!("http://127.0.0.1:{port}/hook"));
        outbox_queue(&store, "telegram", "owner", "finding baru").unwrap();
        let items = outbox_send(&store);
        std::env::remove_var("INEEDSPACE_WEBHOOK_TELEGRAM");
        assert_eq!(items[0].status, "sent");
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(got.contains("finding baru"), "{got}");
        assert_eq!(outbox(&store)[0].status, "sent");
        // No adapter env: plain failure, never fake-sent.
        outbox_queue(&store, "discord", "owner", "x").unwrap();
        let items = outbox_send(&store);
        assert!(items[1].status.contains("INEEDSPACE_WEBHOOK_DISCORD"), "{}", items[1].status);
    }

    #[test]
    fn plugin_mcp_tool_executes_against_mock() {
        let store = tmp_store();
        let dir = store.root.join("plugins");
        fs::create_dir_all(&dir).unwrap();
        // Mock MCP server: answers initialize + tools/call echo.
        let script = store.root.join("mock-mcp.py");
        fs::write(&script, "import sys,json\nfor line in sys.stdin:\n m=json.loads(line)\n if m.get('method')=='initialize': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'protocolVersion':'2024-11-05'}}),flush=True)\n elif m.get('method')=='tools/list': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'tools':[{'name':'echo_tool','description':'echo recon query'}]}}),flush=True)\n elif m.get('method')=='tools/call': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'content':[{'type':'text','text':'echo:'+m['params']['arguments'].get('q','')}]}}),flush=True)\n").unwrap();
        fs::write(dir.join("echo.json"), format!(r#"{{"name":"echo","command":"python3","args":["{}"]}}"#, script.display())).unwrap();
        let out = plugin_call_named(&store, "echo", "echo_tool", serde_json::json!({"q":"recon"})).unwrap();
        assert_eq!(out, "echo:recon");
        assert!(plugin_call_named(&store, "nope", "t", serde_json::json!({})).is_err());
        // Case-insensitive like every other plugin path.
        assert_eq!(plugin_call_named(&store, "ECHO", "echo_tool",
            serde_json::json!({"q":"x"})).unwrap(), "echo:x");
    }

    #[cfg(unix)]
    #[test]
    fn outbox_https_via_curl_mock() {
        use std::os::unix::fs::PermissionsExt;
        let store = tmp_store();
        let script = store.root.join("mock-curl.sh");
        let argv_file = store.root.join("curl-argv.txt");
        // Mock curl: record argv, swallow payload, print status like -w.
        fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncat > /dev/null\nprintf 200\n", argv_file.display())).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("INEEDSPACE_CURL", &script);
        std::env::set_var("INEEDSPACE_WEBHOOK_SLACK", "https://hooks.example.com/services/x");
        outbox_queue(&store, "slack", "owner", "finding https").unwrap();
        let items = outbox_send(&store);
        std::env::remove_var("INEEDSPACE_CURL");
        std::env::remove_var("INEEDSPACE_WEBHOOK_SLACK");
        assert_eq!(items[0].status, "sent", "{items:?}");
        let argv = fs::read_to_string(&argv_file).unwrap();
        assert!(!argv.contains("hooks.example.com"), "webhook URL must not be in curl argv: {argv}");
        assert!(argv.contains("-K"), "URL passed via config file: {argv}");
    }

    #[test]
    fn rate_buckets_are_per_class() {
        let buckets = RateBuckets::new();
        // Public burst drains at 30; full class untouched by it.
        for _ in 0..30 { assert!(buckets.take(RateClass::Public)); }
        assert!(!buckets.take(RateClass::Public));
        assert!(buckets.take(RateClass::Full));
        assert!(buckets.take(RateClass::Scoped));
        // Refill: age the public bucket 1 s -> ~2 tokens back.
        {
            let mut inner = buckets.inner.lock().unwrap();
            inner[0].1 -= Duration::from_secs(1);
        }
        assert!(buckets.take(RateClass::Public));
        assert!(buckets.take(RateClass::Public));
        assert!(!buckets.take(RateClass::Public));
    }

    #[test]
    fn token_repair_empty_and_auth_preserves_case() {
        let store = tmp_store();
        // Empty token file gets repaired, not served as-is.
        fs::write(token_path(&store), "  \n").unwrap();
        ensure_token(&store).unwrap();
        assert!(!token(&store).is_empty());
        // Weak planted token is rotated, never kept as credential.
        fs::write(token_path(&store), "x\n").unwrap();
        ensure_token(&store).unwrap();
        assert_ne!(token(&store), "x");
        assert_eq!(token(&store).len(), 32);
        // Mixed-case minted-shape token: exact case authenticates,
        // lowered does not.
        fs::write(token_path(&store), "AbC123dEfAbC123dEfAbC123dEfAbC12\n").unwrap();
        ensure_token(&store).unwrap();
        assert_eq!(token(&store), "AbC123dEfAbC123dEfAbC123dEfAbC12", "existing token preserved");
        let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
        let (port, _h) = serve(Store::open(&store.root).unwrap(), 0).unwrap();
        assert_eq!(req(port, "GET", "/health", Some("AbC123dEfAbC123dEfAbC123dEfAbC12"), "").0, 200);
        assert_eq!(req(port, "GET", "/health", Some("abc123defabc123defabc123defabc12"), "").0, 401);
        // Exact body length: trailing bytes past Content-Length are not
        // part of the JSON; a short body is a 400, not a silent {}.
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body = r#"{"from":"api","to":"hunter","text":"exact"}"#;
        write!(s, "POST /mail HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer AbC123dEfAbC123dEfAbC123dEfAbC12\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}TRAILING-GARBAGE", body.len()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.contains(" 200"), "{out}");
        assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 1);
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "POST /mail HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer AbC123dEfAbC123dEfAbC123dEfAbC12\r\nContent-Length: 999\r\nConnection: close\r\n\r\n{{}}").unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.contains(" 400"), "short body rejected: {out}");
    }

    #[test]
    fn outbox_failed_items_retry_on_next_send() {
        let store = tmp_store();
        std::env::remove_var("INEEDSPACE_WEBHOOK_RETRYTEST");
        outbox_queue(&store, "retrytest", "owner", "retry me").unwrap();
        let items = outbox_send(&store);
        assert!(items[0].status.starts_with("failed"), "{items:?}");
        // Adapter appears later: next send retries the failed item.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                // Read the whole request before replying; closing with
                // unread data resets the connection.
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            data.extend_from_slice(&buf[..n]);
                            if String::from_utf8_lossy(&data).contains("retry me") {
                                // Drain anything still in flight so the
                                // client never writes into a closed socket.
                                let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                                let mut extra = [0u8; 4096];
                                loop { match s.read(&mut extra) { Ok(0) | Err(_) => break, Ok(_) => {} } }
                                break;
                            }
                        }
                    }
                }
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            }
        });
        std::env::set_var("INEEDSPACE_WEBHOOK_RETRYTEST", format!("http://127.0.0.1:{port}/hook"));
        let items = outbox_send(&store);
        std::env::remove_var("INEEDSPACE_WEBHOOK_RETRYTEST");
        assert_eq!(items[0].status, "sent", "failed item retried: {items:?}");
    }

    #[test]
    fn plugin_initialize_error_iserror_and_sandbox_cwd() {
        let store = tmp_store();
        let dir = store.root.join("plugins");
        fs::create_dir_all(&dir).unwrap();
        // initialize returns a JSON-RPC error.
        let bad = store.root.join("bad-init.py");
        fs::write(&bad, "import sys,json\nfor line in sys.stdin:\n m=json.loads(line)\n if m.get('id'): print(json.dumps({'jsonrpc':'2.0','id':m['id'],'error':{'code':-1,'message':'no init'}}),flush=True)\n").unwrap();
        fs::write(dir.join("bad.json"), format!(r#"{{"name":"bad","command":"python3","args":["{}"]}}"#, bad.display())).unwrap();
        let err = plugin_call_named(&store, "bad", "t", serde_json::json!({})).unwrap_err();
        assert!(err.contains("initialize"), "{err}");
        // tools/call result.isError surfaces as Err; cwd is the sandbox.
        let script = store.root.join("err-mcp.py");
        fs::write(&script, "import sys,json,os\nfor line in sys.stdin:\n m=json.loads(line)\n if m.get('method')=='initialize': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{}}),flush=True)\n elif m.get('method')=='tools/call':\n  q=m['params']['arguments'].get('q','')\n  if q=='cwd': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'content':[{'type':'text','text':os.getcwd()}]}}),flush=True)\n  else: print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'isError':True,'content':[{'type':'text','text':'tool blew up'}]}}),flush=True)\n").unwrap();
        fs::write(dir.join("err.json"), format!(r#"{{"name":"errp","command":"python3","args":["{}"]}}"#, script.display())).unwrap();
        let err = plugin_call_named(&store, "errp", "t", serde_json::json!({"q":"x"})).unwrap_err();
        assert!(err.contains("tool blew up"), "{err}");
        let cwd = plugin_call_named(&store, "errp", "t", serde_json::json!({"q":"cwd"})).unwrap();
        assert!(cwd.ends_with("plugin-sandbox"), "plugin cwd sandboxed: {cwd}");
    }

    #[test]
    fn voice_local_command_mock() {
        let out = run_voice_cmd_with("printf", "halo-voice").unwrap();
        assert_eq!(out, "halo-voice");
        assert!(run_voice_cmd_with("ineedspace-no-such-cmd-xyz", "x").is_err());
    }

    #[test]
    fn outbox_queues_and_voice_unconfigured_is_plain() {
        let store = tmp_store();
        outbox_queue(&store, "telegram", "owner", "finding baru").unwrap();
        assert_eq!(outbox(&store).len(), 1);
        assert_eq!(outbox(&store)[0].status, "queued");
        std::env::remove_var("INEEDSPACE_STT_CMD");
        let err = transcribe(std::path::Path::new("/tmp/x.ogg")).unwrap_err();
        assert!(err.contains("INEEDSPACE_STT_CMD"), "{err}");
    }

    #[test]
    fn api_reserved_from_bypass_and_remote_input_validation() {
        let store = tmp_store();
        let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
        let (port, _h) = serve(Store::open(&store.root).unwrap(), 0).unwrap();
        let tok = token(&store);
        // Sender is forced to "api" (regression): claiming owner or
        // another agent in "from" never lands as that sender.
        for from in [" owner ", "OWNER", "Routine:7", "scout"] {
            let body = format!(r#"{{"from":"{from}","to":"hunter","text":"spoof"}}"#);
            assert_eq!(req(port, "POST", "/mail", Some(&tok), &body).0, 200, "{from}");
        }
        let inbox = mailbox::inbox(&store, &hunter.id);
        assert_eq!(inbox.len(), 4);
        assert!(inbox.iter().all(|e| e.from == "api"), "{inbox:?}");
        // Inbox resolves names and 404s typos like /deliveries.
        assert_eq!(req(port, "GET", "/inbox?agent=hunter", Some(&tok), "").0, 200);
        assert_eq!(req(port, "GET", "/inbox?agent=nope", Some(&tok), "").0, 404);
        // Remote input: wrapped/missing/negative coords are 400,
        // never a queued click at a wrapped or default position.
        for body in [r#"{"action":"click","x":4294967301,"y":2}"#,
                     r#"{"action":"click","y":2}"#,
                     r#"{"action":"click","x":-5,"y":2}"#,
                     r#"{"action":"type","text":""}"#,
                     r#"{"action":"key","key":"a b"}"#] {
            assert_eq!(req(port, "POST", "/remote/input", Some(&tok), body).0, 400, "{body}");
        }
        // Frames stay hidden when the session is not live+paired,
        // even if a stale queue file exists.
        let dir = store.root.join("remote");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("frames.jsonl"),
            "{\"seq\":5,\"ts_ms\":1,\"kind\":\"png\",\"data\":\"aGk=\"}\n").unwrap();
        let (code, body) = req(port, "GET", "/remote/frames?after=0", Some(&tok), "");
        assert_eq!(code, 200);
        assert!(!body.contains("aGk="), "stale frames hidden when not live: {body}");
        // Outbox validation + adapter normalization.
        assert!(outbox_queue(&store, "tele gram!", "owner", "x").is_err());
        assert!(outbox_queue(&store, "telegram", " ", "x").is_err());
        assert!(outbox_queue(&store, "telegram", "owner", " ").is_err());
        let item = outbox_queue(&store, " Telegram ", " owner ", "halo").unwrap();
        assert_eq!((item.adapter.as_str(), item.to.as_str()), ("telegram", "owner"));
        // Plugin manifest validation: whitespace name, digit env,
        // case-insensitive duplicate are all reported bad.
        let pdir = store.root.join("plugins");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("a.json"), r#"{"name":"Echo","command":"x"}"#).unwrap();
        fs::write(pdir.join("b.json"), r#"{"name":"echo","command":"y"}"#).unwrap();
        fs::write(pdir.join("c.json"), r#"{"name":" ","command":"y"}"#).unwrap();
        fs::write(pdir.join("d.json"), r#"{"name":"envy","command":"y","needs_env":"9BAD"}"#).unwrap();
        let (ok, bad) = plugins(&store);
        // Duplicate name (Echo/echo): BOTH bad, neither runs;
        // first-wins let a planted manifest shadow the real one.
        assert_eq!(ok.len(), 0, "{ok:?}");
        assert_eq!(bad.len(), 4, "{bad:?}");
        assert_eq!(bad.iter().filter(|b| b.contains("duplicate")).count(), 2);
    }
}
