//! One agent turn: dispatch by harness, stream events, persist history.
//! Steer exists only while a turn is running; at idle the button is Send.

use crate::acp::{AcpClient, AgentEvent, ImageAttachment, PermissionRequest};
use crate::harness::{self, HarnessKind};
use crate::opencode::EmbeddedCore;
use crate::store::{now_ms, Agent, Message, Store, TodoItem};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TurnState {
    Idle,
    Running,
}

/// Where a permission request waits for a person.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PermissionSurface {
    /// No person attached: decline (routines, tests, headless).
    Decline,
    /// GUI modal: block the turn until Approve/Deny is clicked.
    Ui,
    /// Terminal prompt: block until the person types a choice.
    Terminal,
}

/// Who started the turn. Background turns (routine, workflow,
/// mailbox wake) must never pop a permission modal or hold a tab:
/// nobody asked for them in this moment, so permission declines
/// and the agent is told, instead of blocking on a person.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TurnOrigin {
    Interactive,
    Background,
}

struct PendingPermission {
    id: u64,
    /// Global arrival order (regression audit): cross-agent queue
    /// sorts by this, so a later request from an earlier-roster
    /// agent cannot jump the modal mid-read.
    seq: u64,
    request: PermissionRequest,
    reply: std::sync::mpsc::Sender<Option<String>>,
}

/// A human holds an agent's browser tab: that agent's turn must
/// pause at the next generation boundary and resume only when the
/// person clicks Done (or the takeover expires). One pause at a
/// time, matching the single turn slot.
#[derive(Clone, Debug, PartialEq)]
pub struct PauseInfo {
    pub agent_id: String,
    pub reason: String,
}

fn next_perm_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::SeqCst)
}

pub const STOPPED_BY_USER: &str = "Stopped by you.";
pub const STOPPED_BY_WATCHDOG: &str =
    "Stopped by watchdog: background turn exceeded its time budget.";

pub struct TurnControl {
    running: Arc<AtomicBool>,
    /// Which agent owns the running turn (GUI, routine, workflow,
    /// CLI-in-process alike): roster status keys on this, so a
    /// background routine turn no longer shows every agent idle.
    active_agent: Arc<std::sync::Mutex<Option<String>>>,
    accepting_steer: Arc<AtomicBool>,
    steer_queue: Arc<std::sync::Mutex<Vec<String>>>,
    surface: Arc<std::sync::Mutex<PermissionSurface>>,
    pending: Arc<std::sync::Mutex<std::collections::VecDeque<PendingPermission>>>,
    next_perm: Arc<std::sync::atomic::AtomicU64>,
    pause: Arc<(std::sync::Mutex<Option<PauseInfo>>, std::sync::Condvar)>,
    origin: Arc<std::sync::Mutex<TurnOrigin>>,
    stop: Arc<AtomicBool>,
    stop_reason: Arc<std::sync::Mutex<Option<String>>>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}

impl TurnControl {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            active_agent: Arc::new(std::sync::Mutex::new(None)),
            accepting_steer: Arc::new(AtomicBool::new(false)),
            steer_queue: Arc::new(std::sync::Mutex::new(Vec::new())),
            surface: Arc::new(std::sync::Mutex::new(PermissionSurface::Decline)),
            pending: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            next_perm: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            pause: Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new())),
            origin: Arc::new(std::sync::Mutex::new(TurnOrigin::Interactive)),
            stop: Arc::new(AtomicBool::new(false)),
            stop_reason: Arc::new(std::sync::Mutex::new(None)),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }
    pub fn active_agent(&self) -> Option<String> {
        self.active_agent.lock().unwrap().clone()
    }
    pub fn origin(&self) -> TurnOrigin {
        *self.origin.lock().unwrap()
    }
    /// Person clicked Stop: cut the running turn at the next
    /// generation boundary (ACP session/cancel, embedded abort).
    /// False at idle, so a stray click cannot poison the next turn.
    /// Also wakes a paused turn and declines a waiting permission,
    /// otherwise Stop would hang behind Done/modal.
    pub fn request_stop(&self) -> bool {
        self.request_stop_reason(STOPPED_BY_USER)
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    pub fn request_stop_reason(&self, reason: &str) -> bool {
        self.request_stop_reason_gen(None, reason)
    }
    /// Generation-bound stop (regression audit): a watcher from
    /// turn A descheduled past A's end must not stop turn B
    /// on a reused control. Reason precedence: watchdog
    /// never overwrites an existing reason; a person stop
    /// upgrades a watchdog stop (explicit intent wins).
    pub fn request_stop_reason_gen(&self, gen: Option<u64>, reason: &str) -> bool {
        // Hold the queue lock begin()/end() use: a Stop preempted
        // between the Running check and the store could otherwise
        // land on the NEXT turn and stop it by itself.
        let _queue = self.steer_queue.lock().unwrap();
        if self.state() != TurnState::Running { return false; }
        if let Some(g) = gen {
            if g != self.generation.load(Ordering::SeqCst) { return false; }
        }
        if self.stop.load(Ordering::SeqCst)
            && reason == STOPPED_BY_WATCHDOG { return false; }
        *self.stop_reason.lock().unwrap() = Some(reason.to_string());
        self.stop.store(true, Ordering::SeqCst);
        // Decline every queued permission, not just the front:
        // a second agent/tool waiting behind must not hang.
        let ids: Vec<u64> = self.pending_permissions().iter().map(|(id, _)| *id).collect();
        for id in ids { self.decide_permission(id, None); }
        let (lock, cv) = &*self.pause;
        let mut slot = lock.lock().unwrap();
        *slot = None;
        cv.notify_all();
        true
    }
    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
    pub fn stop_reason(&self) -> Option<String> {
        self.stop_reason.lock().unwrap().clone()
    }
    pub fn state(&self) -> TurnState {
        if self.running.load(Ordering::SeqCst) {
            TurnState::Running
        } else {
            TurnState::Idle
        }
    }
    /// Steer is accepted only while running. At idle this is an error,
    /// so the UI can never show Steer at the start of a chat.
    pub fn steer(&self, text: &str) -> Result<(), String> {
        // Hold the queue lock across the running check + push so
        // begin()/end() (which clear under the same lock) can never
        // wipe a steer that was just accepted, or accept one into a
        // turn that just ended.
        let mut queue = self.steer_queue.lock().unwrap();
        if self.stop_requested() {
            return Err("That turn is stopping. Send a new message instead.".into());
        }
        if self.state() != TurnState::Running || !self.accepting_steer.load(Ordering::SeqCst) {
            return Err("That turn is already finishing. Send a new message instead.".into());
        }
        queue.push(text.to_string());
        Ok(())
    }
    pub fn drain_steer(&self) -> Vec<String> {
        std::mem::take(&mut *self.steer_queue.lock().unwrap())
    }
    pub fn set_permission_surface(&self, surface: PermissionSurface) {
        *self.surface.lock().unwrap() = surface;
    }
    pub fn permission_surface(&self) -> PermissionSurface {
        *self.surface.lock().unwrap()
    }
    /// Surface this turn actually gets: background turns decline
    /// even when a GUI modal surface is attached to the control.
    pub fn effective_permission_surface(&self) -> PermissionSurface {
        if self.origin() == TurnOrigin::Background {
            PermissionSurface::Decline
        } else {
            self.permission_surface()
        }
    }
    /// The request currently waiting for a person, for the modal,
    /// with its generation id: a late click for a timed-out request
    /// must never decide the next request.
    pub fn pending_permission(&self) -> Option<(u64, PermissionRequest)> {
        self.pending.lock().unwrap().front().map(|p| (p.id, p.request.clone()))
    }
    /// Whole permission queue, front first (regression): the modal
    /// shows who else is waiting instead of hiding agent two
    /// behind agent one until the first decision lands.
    pub fn pending_permissions(&self) -> Vec<(u64, PermissionRequest)> {
        self.pending.lock().unwrap().iter()
            .map(|p| (p.id, p.request.clone())).collect()
    }
    pub fn pending_permissions_seq(&self) -> Vec<(u64, u64, PermissionRequest)> {
        self.pending.lock().unwrap().iter()
            .map(|p| (p.seq, p.id, p.request.clone())).collect()
    }
    /// Person clicked an option (Some) or Deny/cancel (None) for
    /// exactly this generation. False when it already timed out or
    /// a different request is waiting now.
    pub fn decide_permission(&self, id: u64, option_id: Option<String>) -> bool {
        let mut queue = self.pending.lock().unwrap();
        let Some(pos) = queue.iter().position(|p| p.id == id) else {
            return false;
        };
        match queue.remove(pos) {
            Some(p) => p.reply.send(option_id).is_ok(),
            None => false,
        }
    }
    /// Demo/testing: seed a waiting request with no turn behind it,
    /// so the modal can be screenshot-proven. Never overwrites a
    /// real waiting request.
    /// Demo/testing: claim the turn slot for an agent with no
    /// worker behind it, so Stop/Steer can be screenshot-proven.
    pub fn seed_demo_running(&self, agent_id: &str) {
        let _ = self.begin_for_origin(agent_id, TurnOrigin::Interactive);
    }
    pub fn seed_demo_permission(&self, request: PermissionRequest) {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut queue = self.pending.lock().unwrap();
        let id = self.next_perm.fetch_add(1, Ordering::SeqCst);
        queue.push_back(PendingPermission { id, seq: next_perm_seq(), request, reply: tx });
    }
    /// Pause this agent's turn. False when another agent's tab is
    /// already held: one pause slot, never overwritten.
    pub fn pause_for(&self, agent_id: &str, reason: &str) -> bool {
        if self.stop_requested() { return false; }
        let (lock, _cv) = &*self.pause;
        let mut slot = lock.lock().unwrap();
        if let Some(p) = &*slot {
            if p.agent_id != agent_id {
                return false;
            }
        }
        *slot = Some(PauseInfo {
            agent_id: agent_id.to_string(),
            reason: reason.to_string(),
        });
        true
    }
    /// Person clicked Done (or the takeover expired): resume.
    /// Returns false when this agent was not paused.
    pub fn resume_for(&self, agent_id: &str) -> bool {
        let (lock, cv) = &*self.pause;
        let mut slot = lock.lock().unwrap();
        if slot.as_ref().map(|p| p.agent_id.as_str()) != Some(agent_id) {
            return false;
        }
        *slot = None;
        cv.notify_all();
        true
    }
    pub fn pause_info(&self) -> Option<PauseInfo> {
        self.pause.0.lock().unwrap().clone()
    }
    pub fn is_paused_for(&self, agent_id: &str) -> Option<String> {
        self.pause_info()
            .filter(|p| p.agent_id == agent_id)
            .map(|p| p.reason)
    }
    /// Block while this agent is paused, up to `max`. True when
    /// resumed (or never paused), false on timeout: the turn then
    /// continues anyway rather than hanging forever.
    pub fn wait_while_paused(&self, agent_id: &str, max: Duration) -> bool {
        let (lock, cv) = &*self.pause;
        let deadline = std::time::Instant::now() + max;
        let mut slot = lock.lock().unwrap();
        loop {
            if self.stop_requested() {
                return true;
            }
            if slot.as_ref().map(|p| p.agent_id.as_str()) != Some(agent_id) {
                return true;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                // Timeout clears our own slot: leaving it set made
                // the core re-pause forever after every timeout
                // when no GUI expiry ran.
                if slot.as_ref().map(|p| p.agent_id.as_str()) == Some(agent_id) {
                    *slot = None;
                    cv.notify_all();
                }
                return false;
            }
            let (next, _timeout) = cv.wait_timeout(slot, left.min(Duration::from_millis(200))).unwrap();
            slot = next;
        }
    }
    /// Block the agent turn until a person decides. Timeout or no
    /// surface returns None, which the ACP layer turns into a decline.
    pub fn request_permission(&self, request: &PermissionRequest) -> Option<String> {
        match self.effective_permission_surface() {
            PermissionSurface::Decline => None,
            PermissionSurface::Terminal => self.terminal_permission(request),
            PermissionSurface::Ui => {
                let (tx, rx) = std::sync::mpsc::channel();
                let id = self.next_perm.fetch_add(1, Ordering::SeqCst);
                {
                    // Queue, visible in the modal (regression): a
                    // parallel tool/agent asking second used to be
                    // declined unseen. Cap bounds a runaway agent.
                    let mut queue = self.pending.lock().unwrap();
                    if queue.len() >= 16 {
                        eprintln!("Permission queue full (16); declining: {}", request.title);
                        return None;
                    }
                    queue.push_back(PendingPermission { id, seq: next_perm_seq(), request: request.clone(), reply: tx });
                }
                // Poll so Stop declines promptly instead of
                // waiting out the 5-minute modal timeout.
                // 5 minutes from becoming front of queue, not
                // from enqueue: a queued request must not expire
                // unseen behind a long deliberation. 30m overall.
                let overall = std::time::Instant::now() + Duration::from_secs(1800);
                let mut deadline = std::time::Instant::now() + Duration::from_secs(300);
                let mut decided = None;
                loop {
                    if self.stop_requested() { break; }
                    if self.pending.lock().unwrap().front().map(|p| p.id) != Some(id) {
                        deadline = std::time::Instant::now() + Duration::from_secs(300);
                    }
                    if std::time::Instant::now() >= overall { break; }
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() { break; }
                    match rx.recv_timeout(left.min(Duration::from_millis(100))) {
                        Ok(v) => { decided = v; break; }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                // Clear only our generation if we timed out.
                let mut queue = self.pending.lock().unwrap();
                if let Some(pos) = queue.iter().position(|p| p.id == id) {
                    queue.remove(pos);
                }
                decided
            }
        }
    }
    /// Cheap handle sharing the same running/steer/permission state,
    /// for the ACP permission handler closure on the turn thread.
    pub fn clone_handle(&self) -> TurnControl {
        TurnControl {
            running: self.running.clone(),
            active_agent: self.active_agent.clone(),
            accepting_steer: self.accepting_steer.clone(),
            steer_queue: self.steer_queue.clone(),
            surface: self.surface.clone(),
            pending: self.pending.clone(),
            next_perm: self.next_perm.clone(),
            pause: self.pause.clone(),
            origin: self.origin.clone(),
            stop: self.stop.clone(),
            stop_reason: self.stop_reason.clone(),
            generation: self.generation.clone(),
        }
    }
    /// Claim the single turn slot. False when a turn already runs:
    /// two turns must never share steer/permission state.
    #[cfg(test)]
    fn begin(&self) -> bool { self.begin_for("") }
    #[cfg(test)]
    fn begin_for(&self, agent_id: &str) -> bool {
        self.begin_for_origin(agent_id, TurnOrigin::Interactive)
    }
    fn begin_for_origin(&self, agent_id: &str, origin: TurnOrigin) -> bool {
        // Orphaned/demo permission entries never front a real
        // turn. Only when idle: a failed begin during a live
        // turn must not decline its waiting permissions.
        if self.state() != TurnState::Running {
            for p in self.pending.lock().unwrap().drain(..) {
                let _ = p.reply.send(None);
            }
        }
        let mut queue = self.steer_queue.lock().unwrap();
        if self.running.swap(true, Ordering::SeqCst) { return false; }
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.origin.lock().unwrap() = origin;
        *self.stop_reason.lock().unwrap() = None;
        self.stop.store(false, Ordering::SeqCst);
        *self.active_agent.lock().unwrap() =
            if agent_id.is_empty() { None } else { Some(agent_id.to_string()) };
        self.accepting_steer.store(true, Ordering::SeqCst);
        queue.clear();
        true
    }
    fn end(&self) {
        // A finished turn must not leave its own pause gate shut
        // for the next turn, and must not clear another agent's.
        {
            let owner = self.active_agent.lock().unwrap().clone();
            let (lock, cv) = &*self.pause;
            let mut slot = lock.lock().unwrap();
            if owner.is_none()
                || slot.as_ref().map(|p| p.agent_id.as_str()) == owner.as_deref() {
                *slot = None;
                cv.notify_all();
            }
        }
        let mut queue = self.steer_queue.lock().unwrap();
        self.accepting_steer.store(false, Ordering::SeqCst);
        self.stop.store(false, Ordering::SeqCst);
        *self.stop_reason.lock().unwrap() = None;
        *self.origin.lock().unwrap() = TurnOrigin::Interactive;
        self.running.store(false, Ordering::SeqCst);
        *self.active_agent.lock().unwrap() = None;
        queue.clear();
    }
    /// Close steer intake before persisting the reply: a steer
    /// accepted after the prompt finished would be wiped by end()
    /// and silently lost. Returns any late queue for reporting.
    fn close_steer(&self) -> Vec<String> {
        let mut queue = self.steer_queue.lock().unwrap();
        self.accepting_steer.store(false, Ordering::SeqCst);
        std::mem::take(&mut *queue)
    }
}

impl Default for TurnControl {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnControl {
    /// Terminal prompt that honours Stop (regression): the blocking
    /// stdin read lives on a broker thread, this wait polls Stop
    /// and the same 5-minute deadline as the GUI modal. Before,
    /// read_line held the turn and Stop could never land.
    fn terminal_permission(&self, request: &PermissionRequest) -> Option<String> {
        use std::io::Write;
        // Lock first, then print: parallel prompts must not
        // interleave, and the typed number must answer the
        // prompt actually on screen.
        let rx = stdin_lines();
        let rx = rx.lock().unwrap();
        eprintln!("\nAgent asks permission: {}", request.title);
        if !request.diff.is_empty() {
            eprintln!("{}", request.diff);
        } else if !request.detail.is_empty() {
            eprintln!("{}", request.detail);
        }
        for (i, o) in request.options.iter().enumerate() {
            eprintln!("  {} = {} ({})", i + 1, o.name, o.kind);
        }
        eprint!("Type a number, or Enter to decline: ");
        let _ = std::io::stderr().flush();
        // Drain lines typed before this prompt (or left over from
        // a stopped prompt): a stale "1" must never approve a
        // later, different request.
        while rx.try_recv().is_ok() {}
        terminal_permission_wait(request, &rx, &|| self.stop_requested(),
            Duration::from_secs(300))
    }
}

/// One process-wide stdin line broker: a single reader thread
/// feeds a channel, so a stopped/timed-out prompt never leaves
/// competing read_line callers stealing each other's input.
fn stdin_lines() -> &'static std::sync::Mutex<std::sync::mpsc::Receiver<String>> {
    static LINES: std::sync::OnceLock<
        std::sync::Mutex<std::sync::mpsc::Receiver<String>>> =
        std::sync::OnceLock::new();
    LINES.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) => { if tx.send(l).is_err() { break; } }
                    Err(_) => break,
                }
            }
        });
        std::sync::Mutex::new(rx)
    })
}

/// Wait for one typed choice, polling Stop. Timeout, Stop, EOF,
/// Enter, or a bad number all decline (None).
fn terminal_permission_wait(
    request: &PermissionRequest,
    rx: &std::sync::mpsc::Receiver<String>,
    stop: &dyn Fn() -> bool,
    max: Duration,
) -> Option<String> {
    let deadline = std::time::Instant::now() + max;
    loop {
        if stop() { return None; }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() { return None; }
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(line) => {
                let n: usize = line.trim().parse().ok()?;
                return request.options.get(n.checked_sub(1)?)
                    .map(|o| o.option_id.clone());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// True when another process/window holds this agent's turn lock
/// (roster: "running (other window)"). This probes the OS fd lock
/// itself, so a leftover file from a crashed process reads as not
/// running and a quiet-but-live long turn still reads as running
/// (the old mtime heartbeat could get both wrong).
pub fn turn_running_elsewhere(store: &Store, agent_id: &str) -> bool {
    crate::store::FileLock::is_locked(&store.agent_dir(agent_id).join("turn.lock"))
}


/// Live turn state on disk (regression): lets another process
/// (CLI `stop`, a second GUI window) see and stop a turn it
/// does not own. Bound to a unique turn_id so a stale stop
/// request can never poison the next turn.
#[derive(Clone, Debug)]
pub struct TurnStateInfo {
    pub turn_id: String,
    pub agent_id: String,
    pub origin: String,
    pub pid: u64,
    pub started_ms: u128,
    pub deadline_ms: u128,
    pub heartbeat_ms: u128,
}

fn turn_state_path(store: &Store, agent_id: &str) -> PathBuf {
    store.agent_dir(agent_id).join("turn-state.json")
}
fn turn_stop_path(store: &Store, agent_id: &str) -> PathBuf {
    store.agent_dir(agent_id).join("turn-stop.json")
}

pub fn read_turn_state(store: &Store, agent_id: &str) -> Option<TurnStateInfo> {
    let text = crate::store::read_text_guarded(
        &turn_state_path(store, agent_id), 4096).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(TurnStateInfo {
        turn_id: v.get("turn_id")?.as_str()?.to_string(),
        agent_id: v.get("agent_id")?.as_str()?.to_string(),
        origin: v.get("origin").and_then(|x| x.as_str()).unwrap_or("").into(),
        pid: v.get("pid").and_then(|x| x.as_u64()).unwrap_or(0),
        started_ms: v.get("started_ms").and_then(|x| x.as_u64()).unwrap_or(0) as u128,
        deadline_ms: v.get("deadline_ms").and_then(|x| x.as_u64()).unwrap_or(0) as u128,
        heartbeat_ms: v.get("heartbeat_ms").and_then(|x| x.as_u64()).unwrap_or(0) as u128,
    })
}

fn write_turn_state(store: &Store, info: &TurnStateInfo) {
    let v = serde_json::json!({
        "turn_id": info.turn_id, "agent_id": info.agent_id,
        "origin": info.origin, "pid": info.pid,
        "started_ms": info.started_ms as u64,
        "deadline_ms": info.deadline_ms as u64,
        "heartbeat_ms": info.heartbeat_ms as u64,
    });
    let _ = crate::store::write_atomic_private(
        &turn_state_path(store, &info.agent_id), v.to_string().as_bytes());
}

/// Ask a turn owned by another process/window to stop (loop
/// 54). Verifies the turn lock is really held; a state file
/// with a free lock is stale (crashed holder) and is cleaned
/// up instead of reported as running. Returns the turn_id
/// the stop was bound to.
pub fn request_turn_stop(store: &Store, agent: &Agent) -> Result<String, String> {
    if !turn_running_elsewhere(store, &agent.id) {
        // Never delete here (regression audit): the next turn
        // may have just acquired the lock and written state;
        // the holder cleans stale files under its own lock.
        return Err(format!("No turn is running for {}.", agent.name));
    }
    let Some(info) = read_turn_state(store, &agent.id)
        .filter(|i| i.agent_id == agent.id) else {
        return Err(format!(
            "{} is running but left no turn state (older version?); \
             stop it from its own window, or end that process.",
            agent.name));
    };
    let v = serde_json::json!({
        "turn_id": info.turn_id, "reason": STOPPED_BY_USER,
        "requested_ms": now_ms() as u64,
    });
    crate::store::write_atomic_private(
        &turn_stop_path(store, &agent.id), v.to_string().as_bytes())
        .map_err(|e| format!("Could not write the stop request: {e}"))?;
    // Turn may have ended/changed between read and write:
    // a stop bound to a dead id must not linger or mislead.
    let still = turn_running_elsewhere(store, &agent.id)
        && read_turn_state(store, &agent.id)
            .map(|i| i.turn_id == info.turn_id).unwrap_or(false);
    if !still {
        if let Ok(text) = crate::store::read_text_guarded(
            &turn_stop_path(store, &agent.id), 4096) {
            if serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|v| v.get("turn_id")
                    .and_then(|t| t.as_str()).map(|t| t == info.turn_id))
                .unwrap_or(false) {
                let _ = fs::remove_file(turn_stop_path(store, &agent.id));
            }
        }
        return Err(format!(
            "{}'s turn just ended or changed; nothing stopped. Retry if a new turn is running.",
            agent.name));
    }
    Ok(info.turn_id)
}

/// Background total budget (regression watchdog): per-phase
/// timeouts never bounded a whole background turn, so one
/// wedged routine blocked the serial pass. Interactive
/// turns have a person watching and get no budget.
/// Env override seconds; 0 disables.
fn background_budget() -> Option<Duration> {
    match std::env::var("INEEDSPACE_BG_TURN_TIMEOUT_SECS") {
        Ok(v) => match v.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(n) => Some(Duration::from_secs(n.min(7 * 86_400))),
            Err(_) => {
                eprintln!("INEEDSPACE_BG_TURN_TIMEOUT_SECS={v:?} is not seconds; using 1200. Set 0 to disable the background budget.");
                Some(Duration::from_secs(1200))
            }
        },
        Err(_) => Some(Duration::from_secs(1200)),
    }
}

struct TurnStateGuard {
    store_root: PathBuf,
    agent_id: String,
    turn_id: String,
    done: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
}
impl Drop for TurnStateGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        // Join before file cleanup (regression audit): a watcher
        // descheduled past the done check must not act on, or
        // rewrite state under, the next turn. 200 ms loop.
        if let Some(h) = self.watcher.take() { let _ = h.join(); }
        let store = Store { root: self.store_root.clone() };
        if read_turn_state(&store, &self.agent_id)
            .map(|i| i.turn_id == self.turn_id).unwrap_or(false) {
            let _ = fs::remove_file(turn_state_path(&store, &self.agent_id));
        }
        if let Ok(text) = crate::store::read_text_guarded(
            &turn_stop_path(&store, &self.agent_id), 4096) {
            if serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|v| v.get("turn_id")
                    .and_then(|t| t.as_str()).map(|t| t == self.turn_id))
                .unwrap_or(false) {
                let _ = fs::remove_file(turn_stop_path(&store, &self.agent_id));
            }
        }
    }
}

/// Write turn state and spawn the watcher: poll the stop
/// file (headless Stop), refresh heartbeat, enforce the
/// background budget. Called once the turn lock is held.
fn start_turn_watchdog(
    store: &Store, agent: &Agent, origin: TurnOrigin,
    control: &TurnControl,
) -> TurnStateGuard {
    let turn_id: String = crate::store::os_random_bytes(8)
        .iter().map(|b| format!("{b:02x}")).collect();
    let started = now_ms();
    let budget = if origin == TurnOrigin::Background {
        background_budget()
    } else { None };
    let info = TurnStateInfo {
        turn_id: turn_id.clone(),
        agent_id: agent.id.clone(),
        origin: match origin {
            TurnOrigin::Background => "background".into(),
            TurnOrigin::Interactive => "interactive".into(),
        },
        pid: std::process::id() as u64,
        started_ms: started,
        deadline_ms: budget.map(|b| started + b.as_millis()).unwrap_or(0),
        heartbeat_ms: started,
    };
    // Holding turn.lock proves any pre-existing state/stop
    // files are stale (crashed holder or orphan stop): clear
    // them here, never in request_turn_stop (regression audit).
    let _ = fs::remove_file(turn_state_path(store, &agent.id));
    let _ = fs::remove_file(turn_stop_path(store, &agent.id));
    // State is write-once: liveness is the fd lock, heartbeat
    // rewrites only added IO + a resurrection race.
    write_turn_state(store, &info);
    let done = Arc::new(AtomicBool::new(false));
    let gen = control.generation();
    let watcher = {
        let done = done.clone();
        let ctl = control.clone_handle();
        let root = store.root.clone();
        let agent_id = agent.id.clone();
        let tid = turn_id.clone();
        let deadline = budget.and_then(|b| std::time::Instant::now().checked_add(b));
        std::thread::Builder::new().name("turn-watchdog".into()).spawn(move || {
            let store = Store { root };
            loop {
                if done.load(Ordering::SeqCst) { break; }
                if let Ok(text) = crate::store::read_text_guarded(
                    &turn_stop_path(&store, &agent_id), 4096) {
                    let hit = serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|v| v.get("turn_id")
                            .and_then(|t| t.as_str()).map(|t| t == tid))
                        .unwrap_or(false);
                    if hit {
                        ctl.request_stop_reason_gen(Some(gen), STOPPED_BY_USER);
                        break;
                    }
                }
                if let Some(d) = deadline {
                    if std::time::Instant::now() >= d {
                        ctl.request_stop_reason_gen(Some(gen), STOPPED_BY_WATCHDOG);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }).ok()
    };
    if watcher.is_none() {
        eprintln!("Could not start the turn watchdog; headless Stop and the background budget are off for this turn.");
    }
    TurnStateGuard {
        store_root: store.root.clone(),
        agent_id: agent.id.clone(),
        turn_id,
        done,
        watcher,
    }
}

pub fn run_turn(
    store: &Store,
    agent: &Agent,
    prompt: &str,
    control: &TurnControl,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<String, String> {
    run_turn_as(store, agent, prompt, control, TurnOrigin::Interactive, on_event)
}

/// Routine/workflow/mailbox-wake turn: permission declines (no
/// modal), takeover is unavailable, plugin tools do not execute.
pub fn run_turn_background(
    store: &Store,
    agent: &Agent,
    prompt: &str,
    control: &TurnControl,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<String, String> {
    run_turn_as(store, agent, prompt, control, TurnOrigin::Background, on_event)
}

/// One background pass without the GUI (regression): fire due
/// routines, then wake mailbox recipients, both as background
/// turns (permission declines, no modal). Used by
/// `ineedspace background` and the `serve` poller, so mail and
/// routines no longer wait for a GUI window. Returns human
/// notes; empty when nothing was due. Claims are atomic across
/// processes in mailbox, so GUI + background cannot double-run.
pub fn background_pass(store: &Store, _control: &TurnControl) -> Vec<String> {
    // Fresh control per background turn (regression): routines and
    // mailbox wake run in parallel with interactive turns and
    // each other across passes; same-agent collisions fail on
    // the cross-process turn.lock, never share steer state.
    let declined = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let d1 = declined.clone();
    let mut runner = |agent_id: &str, text: &str| -> Result<String, String> {
        // Legacy name-addressed mail/routines still resolve, but a
        // duplicate name fails instead of waking the first match.
        let agent = store.resolve_agent(agent_id)
            .map_err(|e| format!("{e}; mail stays unread"))?;
        let d = d1.clone();
        let mut sink = move |ev: AgentEvent| {
            if let AgentEvent::Tool(t) = ev {
                if t.starts_with("Permission declined")
                    || t.starts_with("Permission cancelled") {
                    d.fetch_add(1, Ordering::SeqCst);
                }
            }
        };
        run_turn_background(store, &agent, text, &TurnControl::new(), &mut sink)
    };
    let fired = crate::mailbox::run_due_routines(store, now_ms(), &mut runner);
    let woken = crate::mailbox::wake_recipients(store, &mut runner);
    let mut notes = Vec::new();
    for (e, r) in &fired {
        notes.push(match r {
            Ok(_) => format!("Routine ran: {}", e.text),
            Err(err) => format!("Routine failed: {} ({err})", e.text),
        });
    }
    for (e, r) in &woken {
        notes.push(match r {
            Ok(_) => format!("Mailbox woke: {} (from {})", e.to, e.from),
            Err(err) => format!("Mailbox wake failed: {} ({err}); mail stays unread", e.to),
        });
    }
    let n = declined.load(Ordering::SeqCst);
    if n > 0 {
        notes.push(format!("{n} permission(s) declined (background, no modal)."));
    }
    notes
}

/// Agent context injected into every turn (regression): AGENTS.md
/// (who it is), MEMORY.md (what it remembers), and the bundled/
/// owner skills. Capped per file; symlink-refused via
/// read_agent_file / skills::context_block. Not saved to chat
/// history: history keeps the person's exact message.
pub fn agent_context(store: &Store, agent: &Agent) -> (String, Option<String>) {
    let seed_err = crate::skills::seed_skills(&store.root).err()
        .map(|e| format!("Bundled skills could not be seeded: {e}"));
    let mut out = String::new();
    for (label, file) in [("agent instructions (AGENTS.md)", "AGENTS.md"),
                          ("agent memory (MEMORY.md)", "MEMORY.md")] {
        // MEMORY keeps its tail (newest), AGENTS its head.
        let body = if file == "MEMORY.md" {
            store.read_agent_file_tail(&agent.id, file, 65_536)
        } else {
            store.read_agent_file_head(&agent.id, file, 65_536)
        };
        let body = body.trim();
        // The seeded "# Memory" stub carries no information.
        if body.is_empty() || body == "# Memory" { continue; }
        let total = body.chars().count();
        let capped: String = if file == "MEMORY.md" && total > 8_000 {
            body.chars().skip(total - 8_000).collect()
        } else {
            body.chars().take(8_000).collect()
        };
        let trunc = if total > 8_000 { "\n[truncated]" } else { "" };
        out.push_str(&format!("[{label}]\n{capped}{trunc}\n\n"));
    }
    out.push_str("[browser tool] Mid-turn, call the browser_text / browser_screenshot tools to read pages in this agent's own browser profile (read-only). Click/type/key need a person: ask them to take over the tab, or they can start a message with @browser:click|type|key {json}.\n\n");
    let skills = crate::skills::context_block_for(
        &store.root, Some(&store.agent_dir(&agent.id)));
    if !skills.is_empty() {
        out.push_str("[skills]\n");
        out.push_str(&skills);
    }
    (out, seed_err)
}

/// FNV-1a hash of the injected context, to avoid re-sending
/// AGENTS/MEMORY/skills into a resumed ACP session every turn.
pub fn context_hash(context: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in context.bytes() {
        hash = (hash ^ b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Downscale one image for the model (regression): longest side
/// capped at 1568 px, re-encoded JPEG q85. Small images pass
/// through untouched; undecodable/animated formats keep their
/// original bytes (path still rides in the text). Dimension cap
/// runs before decode so a decompression bomb never allocates.
pub fn downscale_image(bytes: &[u8], mime: &str) -> (Vec<u8>, String) {
    if !matches!(mime, "image/png" | "image/jpeg") {
        return (bytes.to_vec(), mime.to_string());
    }
    let Ok((w, h)) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())
        .and_then(|r| r.into_dimensions().map_err(|e| e.to_string())) else {
        return (bytes.to_vec(), mime.to_string());
    };
    if w > 8192 || h > 8192 || (w as u64) * (h as u64) > 40_000_000 {
        return (bytes.to_vec(), mime.to_string());
    }
    if w.max(h) <= 1568 && bytes.len() <= 1_500_000 {
        return (bytes.to_vec(), mime.to_string());
    }
    let Ok(img) = image::load_from_memory(bytes) else {
        return (bytes.to_vec(), mime.to_string());
    };
    let img = img.thumbnail(1568, 1568);
    let mut out = std::io::Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    if img.write_with_encoder(enc).is_err() {
        return (bytes.to_vec(), mime.to_string());
    }
    let out = out.into_inner();
    if out.len() >= bytes.len() && w.max(h) <= 1568 {
        return (bytes.to_vec(), mime.to_string());
    }
    (out, "image/jpeg".to_string())
}

/// Image attachments named in the prompt's [attached files]
/// section become content blocks (regression). Magic bytes decide
/// the mime, never the extension alone; 10 MB cap each, 4 max,
/// downscaled before sending (regression). A path that is not a
/// readable image stays a path in the text.
pub fn image_attachments(store: &Store, agent: &Agent, prompt: &str)
    -> Vec<ImageAttachment> {
    use base64::Engine;
    use std::io::Read;
    let Some((_, rest)) = prompt.split_once("[attached files]") else {
        return Vec::new();
    };
    // Only this agent's own attachments folder (regression audit):
    // a prompt naming any readable PNG on disk must not exfiltrate
    // it to the model, least of all from mailbox/routine text.
    // Direct children only, opened guarded (regression): stored
    // attachments are always direct create_new children of a
    // real attachments/ dir. The old canonicalize-prefix-open
    // raced a swap to a symlink outside the agent folder (a
    // private screenshot sent to the model) or a FIFO hanging
    // the turn. Now the prompt path only supplies a file name;
    // the bytes come from attach_dir/<name> via a no-follow,
    // non-blocking open, so there is no path left to race.
    let attach_dir = store.agent_dir(&agent.id).join("attachments");
    match std::fs::symlink_metadata(&attach_dir) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
        _ => return Vec::new(),
    }
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut total: u64 = 0;
    for line in rest.lines() {
        if out.len() >= 4 || total >= 12_000_000 { break; }
        let path = line.trim();
        if path.is_empty() { continue; }
        let Some(name) = std::path::Path::new(path).file_name()
            .map(|n| n.to_string_lossy().to_string()) else { continue };
        // The named path must actually point into this agent's
        // attachments folder (by parent folder name + agent id
        // segment), not merely share a file name with one.
        let parent_ok = std::path::Path::new(path).parent()
            .map(|par| par.file_name().map(|n| n == "attachments").unwrap_or(false)
                && par.parent().and_then(|a| a.file_name())
                    .map(|n| n.to_string_lossy() == crate::store::sanitize(&agent.id))
                    .unwrap_or(false))
            .unwrap_or(false);
        if !parent_ok || seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        let Ok(file) = crate::store::open_read_guarded(
            &attach_dir.join(&name)) else { continue };
        let Ok(meta) = file.metadata() else { continue };
        if !meta.is_file() || meta.len() > 10_000_000 { continue; }
        let mut bytes = Vec::new();
        if file.take(10_000_001).read_to_end(&mut bytes).is_err()
            || bytes.len() > 10_000_000 { continue; }
        // Mime first, budget after (audit regression): a big non-image
        // must not burn the image budget for real images behind it.
        let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            "image/png"
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            "image/jpeg"
        } else if bytes.starts_with(b"GIF8") {
            "image/gif"
        } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF"
            && &bytes[8..12] == b"WEBP" {
            "image/webp"
        } else { continue };
        let (bytes, mime) = downscale_image(&bytes, mime);
        if total + bytes.len() as u64 > 12_000_000 { continue; }
        total += bytes.len() as u64;
        out.push(ImageAttachment {
            mime,
            data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        });
    }
    out
}

/// Agent browser tool (regression): `@browser:<action> {json}` at
/// the start of a prompt, same explicit shape as @plugin:tool.
/// Runs this agent's own Chromium profile headless via CDP and
/// returns text the agent then reads. Actions: text/open (url),
/// click (url,x,y ratios), type (url,text[,selector]), key
/// (url,key), screenshot (url -> PNG saved in agent folder).
/// Person-present only, like plugin tools.
pub fn browser_tool(store: &Store, agent: &Agent, action: &str,
                    args: &serde_json::Value) -> Result<String, String> {
    let url = args.get("url").and_then(|v| v.as_str())
        .ok_or("browser tool needs {\"url\":\"https://...\"}")?;
    let url = crate::browser::validate_navigate_url(url)?;
    let profile = crate::browser::profile_dir(&store.agent_dir(&agent.id));
    let mut browser = crate::browser::CdpBrowser::connect(&profile, &url)
        .map_err(|e| format!("{e} (if this agent's browser pane is open, close it first: one profile, one browser)"))?;
    browser.wait_loaded();
    match action {
        "text" | "open" => browser.page_text(20_000),
        "click" => {
            let x = args.get("x").and_then(|v| v.as_f64())
                .ok_or("click needs x and y ratios 0..1")? as f32;
            let y = args.get("y").and_then(|v| v.as_f64())
                .ok_or("click needs x and y ratios 0..1")? as f32;
            if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
                return Err("click x and y must be ratios 0..1, not pixels.".into());
            }
            browser.click_ratio(x, y)?;
            std::thread::sleep(Duration::from_millis(800));
            browser.wait_loaded();
            browser.page_text(20_000)
        }
        "type" => {
            let text = args.get("text").and_then(|v| v.as_str())
                .ok_or("type needs {\"text\":\"...\"}")?;
            if let Some(sel) = args.get("selector").and_then(|v| v.as_str()) {
                let sel_json = serde_json::to_string(sel).unwrap();
                browser.eval_value(&format!(
                    "(()=>{{const el=document.querySelector({sel_json});                     if(!el) throw new Error('no element '+{sel_json});                     el.focus(); return true}})()"))?;
            }
            browser.type_text(text)?;
            std::thread::sleep(Duration::from_millis(500));
            browser.page_text(20_000)
        }
        "key" => {
            let key = args.get("key").and_then(|v| v.as_str())
                .ok_or("key needs {\"key\":\"Enter\"}")?;
            browser.press_key(key)?;
            std::thread::sleep(Duration::from_millis(800));
            browser.wait_loaded();
            browser.page_text(20_000)
        }
        "screenshot" => {
            let png = browser.screenshot_png()?;
            // create_new unique name + cap via the store: a
            // predictable name + fs::write followed a planted
            // symlink and overwrote its target (regression audit).
            let path = store.save_attachment_bytes(
                &agent.id, "browser.png", &png)
                .map_err(|e| e.to_string())?;
            Ok(format!("Screenshot saved: {} ({} bytes)\n{}",
                path.display(), png.len(), browser.page_text(2_000)?))
        }
        other => Err(format!(
            "Unknown browser action '{other}'. Use text, click, type, key, or screenshot.")),
    }
}

/// New chat / clear context (regression): archive this agent's
/// chat history (never delete), drop the saved ACP session and
/// context hash so the next turn starts fresh. Agent, memory,
/// skills and todos stay. Refused while a turn runs anywhere.
pub fn clear_context(store: &Store, agent: &Agent) -> Result<String, String> {
    if turn_running_elsewhere(store, &agent.id) {
        return Err("This agent is running. Stop it first, then start a new chat.".into());
    }
    // Hold the turn lock across archive+reset (audit TOCTOU):
    // a turn starting meanwhile waits, then appends to the new
    // chat instead of being archived mid-flight.
    let _lock = crate::store::FileLock::acquire(
        &store.agent_dir(&agent.id).join("turn.lock"))
        .map_err(|e| format!("This agent is running. Stop it first ({e})."))?;
    let sessions = store.agent_dir(&agent.id).join("sessions");
    std::fs::create_dir_all(&sessions).map_err(|e| e.to_string())?;
    let chat = store.chat_path(&agent.id);
    let mut archived = String::new();
    if chat.is_file() && std::fs::metadata(&chat).map(|m| m.len()).unwrap_or(0) > 0 {
        let dest = sessions.join(format!("archive-{}-{}-{}.jsonl",
            now_ms(), std::process::id(),
            crate::store::os_random_bytes(4).iter()
                .map(|b| format!("{b:02x}")).collect::<String>()));
        std::fs::rename(&chat, &dest)
            .map_err(|e| format!("Could not archive chat history: {e}"))?;
        archived = format!(" Old chat archived as {}.",
            dest.file_name().unwrap_or_default().to_string_lossy());
    }
    for f in ["acp-session.json", "context-hash.json", "embedded-session.json"] {
        match std::fs::remove_file(sessions.join(f)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!(
                "Chat archived, but the old session could not be cleared ({f}: {e}). Close other ineedspace windows and clear again.")),
        }
    }
    Ok(format!("New chat started for {}.{archived}", agent.name))
}

/// Open an archived thread as the current chat (regression):
/// current chat is archived first (never deleted), the chosen
/// archive becomes chat.jsonl, saved harness sessions are
/// dropped so the next turn re-feeds this thread's history.
/// Refused while a turn runs; id must be a minted archive name.
pub fn open_thread(store: &Store, agent: &Agent, thread_id: &str) -> Result<String, String> {
    if !crate::store::is_archive_name(thread_id) {
        return Err("Pick a past chat from the thread list.".into());
    }
    if turn_running_elsewhere(store, &agent.id) {
        return Err("This agent is running. Stop it first, then open a past chat.".into());
    }
    let _lock = crate::store::FileLock::acquire(
        &store.agent_dir(&agent.id).join("turn.lock"))
        .map_err(|e| format!("This agent is running. Stop it first ({e})."))?;
    let sessions = store.agent_dir(&agent.id).join("sessions");
    let src = sessions.join(thread_id);
    if fs::symlink_metadata(&src).map(|m| !m.file_type().is_file()).unwrap_or(true) {
        return Err("That past chat no longer exists.".into());
    }
    let chat = store.chat_path(&agent.id);
    if chat.is_file() && fs::metadata(&chat).map(|m| m.len()).unwrap_or(0) > 0 {
        let dest = sessions.join(format!("archive-{}-{}-{}.jsonl",
            now_ms(), std::process::id(),
            crate::store::os_random_bytes(4).iter()
                .map(|b| format!("{b:02x}")).collect::<String>()));
        fs::rename(&chat, &dest)
            .map_err(|e| format!("Could not archive the current chat: {e}"))?;
    }
    fs::rename(&src, &chat)
        .map_err(|e| format!("Could not open that past chat: {e}"))?;
    for f in ["acp-session.json", "context-hash.json", "embedded-session.json"] {
        match fs::remove_file(sessions.join(f)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!(
                "Past chat opened, but the old session could not be cleared ({f}: {e}). Start a new chat before sending.")),
        }
    }
    Ok(format!("Opened a past chat for {}. The chat you were in is archived in the thread list.", agent.name))
}

/// MCP servers for one turn: installed plugins plus the
/// built-in read-only browser server (regression, model calls it
/// mid-turn). Background turns get neither (no person to
/// approve native tools); the browser server also needs a
/// person surface, so headless interactive runs do not drive
/// a logged-in profile unobserved.
fn turn_mcp_servers(store: &Store, agent: &Agent, origin: TurnOrigin,
                    control: &TurnControl)
    -> (Vec<serde_json::Value>, Vec<String>,
        Option<crate::browser_mcp::LeaseGuard>) {
    if origin == TurnOrigin::Background {
        return (Vec::new(), Vec::new(), None);
    }
    let (mut servers, mut skipped) =
        crate::team::mcp_servers_for(store, &agent.plugins);
    servers.retain(|s| {
        let clash = s.get("name").and_then(|v| v.as_str())
            == Some(crate::browser_mcp::SERVER_NAME);
        if clash {
            skipped.push(format!(
                "{} (name reserved for the built-in browser tool)",
                crate::browser_mcp::SERVER_NAME));
        }
        !clash
    });
    let mut lease = None;
    if control.effective_permission_surface() != PermissionSurface::Decline {
        // Lease first: a resumed session keeping old MCP tools
        // into a background turn, or an orphaned MCP process,
        // must find the lease gone and decline (audit regression).
        match crate::browser_mcp::acquire_lease(store, agent) {
            Ok((token, guard)) => {
                match crate::browser_mcp::server_descriptor(store, agent, &token) {
                    Some(d) => { servers.push(d); lease = Some(guard); }
                    None => skipped.push(
                        "built-in browser tool (exe path unknown)".into()),
                }
            }
            Err(e) => skipped.push(format!("built-in browser tool ({e})")),
        }
    }
    (servers, skipped, lease)
}

fn cap_tool_output(text: &str) -> String {
    const CAP: usize = 20000;
    if text.chars().count() <= CAP { return text.to_string(); }
    let head: String = text.chars().take(CAP).collect();
    format!("{head}\n[truncated at {CAP} chars]")
}

fn run_turn_as(
    store: &Store,
    agent: &Agent,
    prompt: &str,
    control: &TurnControl,
    origin: TurnOrigin,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<String, String> {
    // Claim the turn slot BEFORE appending: a second turn that
    // loses the race must not leave its user message in history.
    if !control.begin_for_origin(&agent.id, origin) {
        return Err("Another turn is already running. Wait for it, or steer it.".into());
    }
    // Fresh record + turn lock under the roster lock (regression):
    // regression re-read fresh, but delete could still land
    // between that read and append_message, resurrecting the
    // purged folder and running a deleted agent. Lock order is
    // agents.lock -> turn.lock everywhere (delete_agent takes
    // the same order and refuses while a turn holds turn.lock),
    // so either the turn is fully claimed before delete looks,
    // or delete wins and the fresh read below sees it gone.
    let agents_lock = match crate::store::FileLock::acquire(
        &store.root.join("agents.lock")) {
        Ok(l) => l,
        Err(e) => {
            control.end();
            return Err(format!("Agent list is busy, turn not run: {e}"));
        }
    };
    let agent_owned = match store.agents_checked() {
        Ok(list) => match list.into_iter().find(|a| a.id == agent.id) {
            Some(a) => a,
            None => {
                control.end();
                return Err(format!(
                    "Agent '{}' no longer exists, turn not run.", agent.name));
            }
        },
        Err(e) => {
            control.end();
            return Err(format!("Agent list is damaged, turn not run: {e}"));
        }
    };
    let agent = &agent_owned;
    // Cross-process turn lock, held for the whole turn; the OS
    // fd lock frees itself if the holder dies.
    let turn_lock_path = store.agent_dir(&agent.id).join("turn.lock");
    let _turn_lock = match crate::store::FileLock::acquire(&turn_lock_path) {
        Ok(l) => l,
        Err(e) => {
            control.end();
            return Err(format!("This agent is already running in another ineedspace window/process ({e}). Wait for it to finish."));
        }
    };
    drop(agents_lock);
    // State + watcher (regression): headless Stop and the
    // background budget. Guard cleans state on every exit.
    let _turn_state = start_turn_watchdog(store, agent, origin, control);
    // Built-in registry first, then user-defined ACP harnesses.
    let builtin = harness::find(&agent.harness);
    let custom = if builtin.is_none() {
        harness::custom_harnesses(&store.root).into_iter().find(|h| h.id == agent.harness)
    } else { None };
    if builtin.is_none() && custom.is_none() {
        control.end();
        return Err(format!("Unknown harness '{}'. Pick one in Settings.", agent.harness));
    }
    let (kind, label, command, args_owned, default_model, install_hint) = match (&builtin, &custom) {
        (Some(d), _) => (d.kind, d.label.to_string(), d.command.to_string(),
            d.args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            d.default_model.to_string(), d.install_hint.to_string()),
        (None, Some(c)) => (HarnessKind::Acp, c.label.clone(), c.command.clone(),
            c.args.clone(), c.default_model.clone(), c.command.clone()),
        _ => unreachable!(),
    };
    let program = match harness::resolve(&command) {
        Some(p) => p,
        None => {
            control.end();
            return Err(format!(
                "{label} is not installed yet. Click Install in Settings, or run: {install_hint}"));
        }
    };
    // A set workspace that vanished is an error, not a silent
    // fallback: the agent would work in the wrong folder and
    // report success there.
    let cwd: PathBuf = match &agent.workspace {
        Some(ws) if !ws.trim().is_empty() => {
            let p = PathBuf::from(ws);
            if !p.is_dir() {
                control.end();
                return Err(format!(
                    "This agent's workspace folder does not exist: {ws}. Fix it in Settings or recreate the folder."));
            }
            p
        }
        _ => store.agent_dir(&agent.id),
    };

    // No heartbeat needed: the OS fd lock is held by the open
    // file description for the whole turn and released by the
    // kernel if this process dies, however long the turn runs.
    let heartbeat_stop = Arc::new(AtomicBool::new(false));
    if let Err(e) = store.append_message(
        &agent.id,
        &Message {
            role: "user".into(),
            kind: "text".into(),
            text: prompt.to_string(),
            ts_ms: now_ms(),
        },
    ) {
        heartbeat_stop.store(true, Ordering::SeqCst);
        control.end();
        return Err(format!("Could not save your message to chat history: {e}"));
    }
    let turn_started = std::time::Instant::now();
    // Plugin tool in a turn: a prompt starting with
    // `@plugin:tool {"q":"..."}` runs that MCP tool first, records a
    // tool event, and the agent sees the result above the request.
    let mut effective_prompt = prompt.to_string();
    if let Some(rest) = prompt.strip_prefix("@browser:") {
        let (action, tail) = match rest.split_once(char::is_whitespace) {
            Some((a, t)) => (a, t),
            None => (rest.trim(), "{}"),
        };
        {
            let (action, tail) = (action, tail);
            match serde_json::from_str::<serde_json::Value>(tail.trim()) {
                Ok(args) if control.effective_permission_surface()
                    != PermissionSurface::Decline => {
                    match browser_tool(store, agent, action, &args) {
                        Ok(out) => {
                            on_event(AgentEvent::Tool(
                                format!("browser:{action} -> {} chars", out.chars().count())));
                            effective_prompt =
                                format!("[browser:{action} result]\n{out}\n\n{prompt}");
                        }
                        Err(e) => {
                            on_event(AgentEvent::Tool(format!("browser:{action} failed: {e}")));
                            effective_prompt =
                                format!("[browser:{action} failed: {e}]\n\n{prompt}");
                        }
                    }
                }
                Ok(_) => {
                    on_event(AgentEvent::Tool(
                        "browser tool not run: needs a person present".into()));
                    effective_prompt = format!(
                        "[browser tool not run: routines cannot drive the browser without a person]\n\n{prompt}");
                }
                Err(e) => {
                    on_event(AgentEvent::Tool(
                        format!("browser:{action} not run: args must be valid JSON: {e}")));
                    effective_prompt = format!(
                        "[browser:{action} not run: invalid JSON args]\n\n{prompt}");
                }
            }
        }
    }
    if let Some(rest) = prompt.strip_prefix('@') {
        if let Some((spec, tail)) = rest.split_once(char::is_whitespace) {
            if let Some((name, tool)) = spec.split_once(':').filter(|(n, _)| *n != "browser") {
                // `null` is valid JSON args; parse failure needs
                // its own flag, not the Null value as sentinel.
                let (args, args_ok): (serde_json::Value, bool) =
                    match serde_json::from_str(tail.trim()) {
                        Ok(a) => (a, true),
                        Err(e) => {
                            on_event(AgentEvent::Tool(format!("plugin {name}:{tool} not run: args must be valid JSON: {e}")));
                            effective_prompt = format!("[plugin {name}:{tool} not run: invalid JSON args]\n\n{prompt}");
                            (serde_json::Value::Null, false)
                        }
                    };
                // Opt-in (regression) bound to the manifest hash
                // (regression): naming a plugin in a prompt is not
                // consent, and a manifest edited after the tick
                // is not the manifest the owner consented to.
                let consented = if args_ok {
                    crate::team::consented_plugin(store, &agent.plugins, name)
                } else {
                    Err(String::new())
                };
                if !args_ok {
                    // invalid args: do not execute the tool at all
                } else if let Err(reason) = &consented {
                    on_event(AgentEvent::Tool(format!("plugin {name}:{tool} not run: {reason}")));
                    effective_prompt = format!("[plugin {name}:{tool} not run: {reason}]\n\n{prompt}");
                } else if control.effective_permission_surface() == PermissionSurface::Decline {
                    // Routines/workflows/headless must not execute MCP
                    // tools with no person to approve.
                    on_event(AgentEvent::Tool(format!("plugin {name}:{tool} not run: needs a person present")));
                    effective_prompt = format!("[plugin {name}:{tool} not run: routines cannot execute tools without a person]\n\n{prompt}");
                } else {
                match crate::team::plugin_call_in(
                    consented.as_ref().unwrap(), tool, args, Some(store)) {
                    Ok(out) => {
                        // Cap like browser text (regression audit):
                        // a plugin returning ~1MB must not flood
                        // the prompt and history whole.
                        let out = cap_tool_output(&out);
                        on_event(AgentEvent::Tool(format!("plugin {name}:{tool} -> {out}")));
                        effective_prompt = format!("[plugin {name}:{tool} result]\n{out}\n\n{prompt}");
                    }
                    Err(e) => {
                        let e = cap_tool_output(&e);
                        on_event(AgentEvent::Tool(format!("plugin {name}:{tool} failed: {e}")));
                        effective_prompt = format!("[plugin {name}:{tool} failed: {e}]\n\n{prompt}");
                    }
                }
                }
            }
        }
    }
    // No auto plugin execution: a generic keyword ("read", "file",
    // "time") must never run an MCP tool with the user's environment
    // and no confirmation. Explicit @plugin:tool above is the way.
    // Conversation continuity: each harness session is fresh, so feed
    // the recent text history back or "what is my name?" always fails.
    let mut history_ctx = String::new();
    {
        let history = store.history_tail(&agent.id, 41);
        let prior: Vec<&Message> = history.iter()
            .filter(|m| m.kind == "text" && (m.role == "user" || m.role == "agent"))
            .collect();
        let prior = if prior.len() > 1 { &prior[..prior.len() - 1] } else { &prior[..0] };
        if !prior.is_empty() {
            let mut ctx = String::from("[conversation so far]
");
            for m in prior.iter().rev().take(20).rev() {
                ctx.push_str(&format!("{}: {}
", m.role, m.text.chars().take(2000).collect::<String>()));
            }
            history_ctx = format!("{ctx}
[current message]
");
        }
    }
    let (context_ctx, seed_err) = agent_context(store, agent);
    if let Some(e) = seed_err {
        on_event(AgentEvent::Tool(e));
    }
    // [current message] marker always, so context/history labels
    // have a clear boundary even on the first turn.
    let base_prompt = format!("{context_ctx}[current message]\n{effective_prompt}");
    let prompt_with_history =
        format!("{context_ctx}{history_ctx}[current message]\n{effective_prompt}");
    // Image content from the CURRENT message only (regression audit):
    // scanning prompt_with_history re-attached every image from
    // earlier messages on every later turn.
    let images = if origin == TurnOrigin::Background {
        Vec::new() // background text never attaches image content
    } else {
        image_attachments(store, agent, prompt)
    };
    let prompt = prompt_with_history.as_str();

    // First history-append failure during the turn, propagated at
    // the end instead of silently losing reasoning/tool records.
    let mut record_error: Option<String> = None;
    // Agent text streamed so far: on Stop/error the partial
    // reply is persisted (regression), not lost with the Err.
    let mut partial_text = String::new();
    let ctx_hash = context_hash(&context_ctx);
    if !images.is_empty() {
        on_event(AgentEvent::Tool(format!(
            "{} image attachment(s) sent as image content", images.len())));
    }
    let mut acp_context_sent: Option<String> = None; // session id
    let mut acp_session_to_save: Option<String> = None;
    let mut embedded_session_to_save: Option<String> = None;
    let mut embedded_context_sent: Option<String> = None;
    let mut result = (|| -> Result<String, String> {
        let mut record = |ev: AgentEvent| {
            // Agent-requested takeover: pause only with a person
            // surface attached and no other tab already held.
            // Headless/routine: tell the agent via history, keep going
            // (pausing would hang the turn for 30 minutes).
            let ev = match ev {
                AgentEvent::TakeoverRequest(reason) => {
                    if control.effective_permission_surface() == PermissionSurface::Ui
                        && control.pause_for(&agent.id, &reason) {
                        // Release the MCP browser profile so the
                        // GUI pane can open the same tab.
                        crate::browser_mcp::set_lease_paused(store, agent, true);
                        AgentEvent::TakeoverRequest(reason)
                    } else if control.pause_info()
                        .map(|p| p.agent_id != agent.id).unwrap_or(false) {
                        AgentEvent::Tool(format!(
                            "Agent asked for takeover ({reason}) but another tab is already held; not paused."))
                    } else {
                        AgentEvent::Tool(format!(
                            "Agent asked for takeover ({reason}) but no person is attached; not paused."))
                    }
                }
                other => other,
            };
            if let AgentEvent::Text(t) = &ev {
                partial_text.push_str(t);
            }
            let saved = match &ev {
                AgentEvent::Reasoning(t) => store.append_message(
                    &agent.id,
                    &Message {
                        role: "agent".into(),
                        kind: "reasoning".into(),
                        text: t.clone(),
                        ts_ms: now_ms(),
                    },
                ),
                AgentEvent::Tool(t) => store.append_message(
                    &agent.id,
                    &Message {
                        role: "agent".into(),
                        kind: "tool".into(),
                        text: t.clone(),
                        ts_ms: now_ms(),
                    },
                ),
                AgentEvent::Plan(entries) => {
                    let todos: Vec<TodoItem> = entries
                        .iter()
                        .map(|(text, status)| TodoItem {
                            text: text.clone(),
                            status: status.clone(),
                        })
                        .collect();
                    store.save_todos(&agent.id, &todos)
                }
                AgentEvent::TakeoverRequest(reason) => store.append_message(
                    &agent.id,
                    &Message {
                        role: "agent".into(),
                        kind: "tool".into(),
                        text: format!("Agent asked you to take over the tab: {reason}"),
                        ts_ms: now_ms(),
                    },
                ),
                AgentEvent::Text(_) => Ok(()),
            };
            if let Err(e) = saved {
                if record_error.is_none() {
                    record_error = Some(e.to_string());
                }
            }
            on_event(ev);
        };
        match kind {
            HarnessKind::Embedded => {
                // Takeover already held before dispatch: wait first.
                if let Some(reason) = control.is_paused_for(&agent.id) {
                    record(AgentEvent::Tool(format!(
                        "Paused: a person holds the browser tab ({reason}). Waiting for Done."
                    )));
                    control.wait_while_paused(&agent.id, Duration::from_secs(1800));
                }
                let stop_ctl = control.clone_handle();
                let mut stop_source = move || stop_ctl.stop_requested();
                if control.stop_requested() {
                    return Err("Stopped by you.".into());
                }
                // Background turns get no plugin MCP servers:
                // native tools ask; background declines (regression).
                let (mcp_servers, skipped, _browser_lease) =
                    turn_mcp_servers(store, agent, origin, control);
                if !skipped.is_empty() {
                    record(AgentEvent::Tool(format!(
                        "Plugins skipped: {}", skipped.join(", "))));
                }
                let config = crate::opencode::mcp_config_content(&mcp_servers);
                let core = EmbeddedCore::start_with_config(
                    &program, &cwd, &mut stop_source, config.as_deref())?;
                // Embedded native tools ask the person too
                // (regression): same modal/terminal/background
                // decline as ACP, via permission.asked reply.
                let perm_control = control.clone_handle();
                core.set_permission_handler(std::sync::Arc::new(
                    move |req| perm_control.request_permission(req)));
                let model = if agent.model.is_empty() { &default_model } else { &agent.model };
                // Session reuse (regression): same agent+harness+
                // model+workspace resumes the core session, so
                // history lives server-side. Context re-sent
                // only when changed (same rule as ACP resume).
                // Background turns never reuse or save the
                // interactive session: origin separation keeps
                // plugin MCP config out of background runs.
                let saved = if origin == TurnOrigin::Background { None }
                    else { load_embedded_session(store, agent, model, &cwd) };
                let reused = core.open_session(saved.as_deref())?;
                if reused {
                    record(AgentEvent::Tool("Resumed the agent's previous session".into()));
                } else if saved.is_some() {
                    record(AgentEvent::Tool(
                        "Previous session could not resume; started fresh with recent history.".into()));
                }
                embedded_session_to_save = if origin == TurnOrigin::Background {
                    None
                } else { core.session_id() };
                let same_context = reused
                    && embedded_session_to_save.as_deref().map(|sid|
                        load_context_hash(store, agent, sid).as_deref()
                            == Some(ctx_hash.as_str())).unwrap_or(false);
                let embedded_prompt = if same_context {
                    format!("[current message]\n{effective_prompt}")
                } else if reused {
                    base_prompt.clone()
                } else {
                    prompt.to_string()
                };
                if !same_context {
                    embedded_context_sent = embedded_session_to_save.clone();
                }
                let mut steer_source = || control.drain_steer();
                let pause_ctl = control.clone_handle();
                let pause_agent = agent.id.clone();
                let mut pause_source = move || pause_ctl.is_paused_for(&pause_agent);
                let wait_ctl = control.clone_handle();
                let wait_agent = agent.id.clone();
                let wait_store = Store::open(&store.root).ok();
                let wait_agent_obj = agent.clone();
                let mut wait_resume = move || {
                    let resumed = wait_ctl.wait_while_paused(
                        &wait_agent, Duration::from_secs(1800));
                    if let Some(st) = &wait_store {
                        crate::browser_mcp::set_lease_paused(
                            st, &wait_agent_obj, false);
                    }
                    resumed
                };
                core.prompt_with_images(
                    model, &embedded_prompt, &images, &mut record, &mut steer_source,
                    &mut pause_source, &mut wait_resume, &mut stop_source,
                )
            }
            HarnessKind::Acp | HarnessKind::Freepi => {
                let arg_refs: Vec<&str> = args_owned.iter().map(|a| a.as_str()).collect();
                let mut client = AcpClient::spawn(&program, &arg_refs, &cwd)?;
                let perm_control = control.clone_handle();
                client.set_permission_handler(Box::new(move |req| {
                    perm_control.request_permission(req)
                }));
                let take_control = control.clone_handle();
                let take_agent = agent.id.clone();
                client.set_takeover_handler(Box::new(move |reason| {
                    take_control.effective_permission_surface() == PermissionSurface::Ui
                        && take_control.pause_for(&take_agent, reason)
                }));
                // Stop must land during initialize/authenticate/
                // session open too, not only mid-prompt.
                let stop_handler_ctl = control.clone_handle();
                client.set_stop_handler(Box::new(move || stop_handler_ctl.stop_requested()));
                // Installed plugins ride along as MCP servers; the
                // saved ACP session resumes when the agent supports
                // loadSession, so context survives app restarts.
                let (mcp_servers, skipped, _browser_lease) =
                    turn_mcp_servers(store, agent, origin, control);
                if !skipped.is_empty() {
                    record(AgentEvent::Tool(format!(
                        "Plugins skipped: {}",
                        skipped.join(", ")
                    )));
                }
                // regression: background never resumes the interactive
                // ACP session (it may retain plugin MCP tools).
                let saved = if origin == TurnOrigin::Background { None }
                    else { load_acp_session(store, agent) };
                let outcome =
                    client.initialize_with(&cwd, &mcp_servers, saved.as_deref())?;
                // Saved only after a successful prompt (below):
                // saving a fresh empty session before the prompt
                // meant Stop/error overwrote the old session and
                // the next turn resumed emptiness without history.
                if origin != TurnOrigin::Background {
                    acp_session_to_save = Some(client.session_id.clone());
                }
                if outcome.resumed {
                    record(AgentEvent::Tool("Resumed the agent's previous session".into()));
                }
                if let Some(e) = &outcome.resume_error {
                    record(AgentEvent::Tool(format!("Previous session could not resume ({e}); started fresh with recent history.")));
                }
                if !agent.model.is_empty() && agent.model != default_model {
                    record(AgentEvent::Tool(format!(
                        "Note: model '{}' is set in Settings, but this CLI picks its own model; change it inside that CLI.",
                        agent.model)));
                }
                if let Some(method) = &outcome.authenticated_with {
                    record(AgentEvent::Tool(format!("Signed in via {method}")));
                }
                // Steer texts queued from the UI inject into this same
                // running session immediately.
                if let Some(reason) = control.is_paused_for(&agent.id) {
                    record(AgentEvent::Tool(format!(
                        "Paused: a person holds the browser tab ({reason}). Waiting for Done."
                    )));
                    control.wait_while_paused(&agent.id, Duration::from_secs(1800));
                }
                let mut steer_source = || control.drain_steer();
                let pause_ctl = control.clone_handle();
                let pause_agent = agent.id.clone();
                let mut pause_source = move || pause_ctl.is_paused_for(&pause_agent);
                let wait_ctl = control.clone_handle();
                let wait_agent = agent.id.clone();
                let wait_store = Store::open(&store.root).ok();
                let wait_agent_obj = agent.clone();
                let mut wait_resume = move || {
                    let resumed = wait_ctl.wait_while_paused(
                        &wait_agent, Duration::from_secs(1800));
                    if let Some(st) = &wait_store {
                        crate::browser_mcp::set_lease_paused(
                            st, &wait_agent_obj, false);
                    }
                    resumed
                };
                let stop_ctl = control.clone_handle();
                let mut stop_source = move || stop_ctl.stop_requested();
                if control.stop_requested() {
                    client.cancel();
                    return Err("Stopped by you.".into());
                }
                // Resumed session already has history server-side.
                // Context (AGENTS/MEMORY/skills) is re-sent only
                // when it changed since this session last got it,
                // so edits apply without stacking copies.
                let same_context = outcome.resumed
                    && load_context_hash(store, agent, &client.session_id)
                        .as_deref() == Some(ctx_hash.as_str());
                let acp_prompt = if same_context {
                    format!("[current message]\n{effective_prompt}")
                } else if outcome.resumed {
                    base_prompt.clone()
                } else {
                    prompt.to_string()
                };
                if !same_context {
                    acp_context_sent = Some(client.session_id.clone());
                }
                let acp_images: &[ImageAttachment] = if outcome.image_prompt {
                    &images
                } else {
                    if !images.is_empty() {
                        record(AgentEvent::Tool(
                            "This CLI did not advertise image prompts; image paths stay in the text.".into()));
                    }
                    &[]
                };
                client.prompt_with_steer_images(
                    &acp_prompt, acp_images,
                    Duration::from_secs(600),
                    &mut record,
                    &mut steer_source,
                    &mut pause_source,
                    &mut wait_resume,
                    &mut stop_source,
                )
            }
        }
    })();

    // Watchdog stop must not read as a user stop: mailbox
    // acks user-stopped deliveries but retries watchdog ones.
    if let Err(e) = &result {
        if e.contains("Stopped by you")
            && control.stop_reason().as_deref() == Some(STOPPED_BY_WATCHDOG) {
            result = Err(STOPPED_BY_WATCHDOG.into());
        }
    }
    if result.is_ok() {
        if let Some(sid) = &acp_session_to_save {
            let _ = save_acp_session(store, agent, sid);
        }
        if let Some(sid) = &acp_context_sent {
            let _ = save_context_hash(store, agent, sid, &ctx_hash);
        }
        if let Some(sid) = &embedded_session_to_save {
            let model = if agent.model.is_empty() { &default_model } else { &agent.model };
            let _ = save_embedded_session(store, agent, sid, model, &cwd);
        }
        if let Some(sid) = &embedded_context_sent {
            let _ = save_context_hash(store, agent, sid, &ctx_hash);
        }
    }
    let late_steer = control.close_steer();
    if !late_steer.is_empty() {
        on_event(AgentEvent::Tool(format!(
            "Steer arrived too late and was not applied: {}", late_steer.join(" | "))));
    }
    // Persist BEFORE releasing the turn slot: ending first would let
    // the next turn start (and read history / append) while this
    // turn's reply is not in history yet, interleaving the two.
    let persist_error: Option<String> = match &result {
        Ok(text) => store
            .append_message(
                &agent.id,
                &Message {
                    role: "agent".into(),
                    kind: "text".into(),
                    text: text.clone(),
                    ts_ms: now_ms(),
                },
            )
            .err()
            .map(|e| e.to_string()),
        Err(e) => {
            // Partial reply first (labelled, so history and the
            // next turn's context know it was cut), then the
            // system error. Previously Stop discarded every
            // token the agent had already streamed.
            let mut first_err: Option<String> = None;
            if !partial_text.trim().is_empty() {
                let label = if e.contains("Stopped by you") {
                    "[Stopped by you. Partial reply saved.]"
                } else {
                    "[Turn ended with an error. Partial reply saved.]"
                };
                first_err = store
                    .append_message(
                        &agent.id,
                        &Message {
                            role: "agent".into(),
                            kind: "text".into(),
                            text: format!("{}\n\n{label}", partial_text.trim_end()),
                            ts_ms: now_ms(),
                        },
                    )
                    .err()
                    .map(|err| err.to_string());
            }
            let sys_err = store
                .append_message(
                    &agent.id,
                    &Message {
                        role: "system".into(),
                        kind: "text".into(),
                        text: e.clone(),
                        ts_ms: now_ms(),
                    },
                )
                .err()
                .map(|err| err.to_string());
            first_err.or(sys_err)
        }
    };

    // Usage record per turn (duration + sizes), append-only.
    {
        use std::io::Write;
        let rec = serde_json::json!({
            "agent": agent.id, "harness": agent.harness, "model": agent.model,
            "duration_ms": turn_started.elapsed().as_millis(),
            "prompt_chars": prompt.chars().count(),
            "reply_chars": result.as_ref().map(|t| t.chars().count())
                .unwrap_or_else(|_| partial_text.chars().count()),
            "ok": result.is_ok(), "ts_ms": now_ms(),
        });
        // Honor the lock result (regression): appending unlocked
        // on lock failure interleaved records across processes.
        if let Ok(_usage_lock) = crate::store::FileLock::acquire(
            &store.root.join("usage.lock")) {
            if let Ok(mut f) = crate::store::open_append_guarded(
                &store.root.join("usage.jsonl")) {
                if crate::store::truncate_torn_tail(&mut f).is_ok() {
                    let _ = writeln!(f, "{rec}");
                }
            }
        }
    }
    heartbeat_stop.store(true, Ordering::SeqCst);
    control.end();
    finish_turn_result(result, record_error, persist_error)
}

/// Saved ACP session id per agent, keyed by harness: switching
/// harness must never resume another CLI's session.
fn acp_session_path(store: &Store, agent: &Agent) -> PathBuf {
    store.agent_dir(&agent.id).join("sessions").join("acp-session.json")
}

fn load_acp_session(store: &Store, agent: &Agent) -> Option<String> {
    let text = crate::store::read_text_guarded(&acp_session_path(store, agent), 65_536).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    if v.get("harness").and_then(|h| h.as_str()) != Some(agent.harness.as_str()) {
        return None;
    }
    // Workspace is part of the session identity (regression audit):
    // resuming after a workspace switch would keep the old cwd
    // context/tools. Legacy files without it start fresh once.
    if v.get("workspace").and_then(|w| w.as_str())
        != Some(agent.workspace.as_deref().unwrap_or("")) {
        return None;
    }
    v.get("sessionId")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn context_hash_path(store: &Store, agent: &Agent) -> PathBuf {
    store.agent_dir(&agent.id).join("sessions").join("context-hash.json")
}
fn load_context_hash(store: &Store, agent: &Agent, session_id: &str) -> Option<String> {
    let text = crate::store::read_text_guarded(&context_hash_path(store, agent), 65_536).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    if v.get("harness").and_then(|h| h.as_str()) != Some(agent.harness.as_str())
        || v.get("sessionId").and_then(|s| s.as_str()) != Some(session_id) {
        return None;
    }
    v.get("hash").and_then(|h| h.as_str()).map(String::from)
}
fn save_context_hash(store: &Store, agent: &Agent, session_id: &str, hash: &str)
    -> std::io::Result<()> {
    let body = serde_json::json!({
        "harness": agent.harness, "sessionId": session_id, "hash": hash});
    crate::store::write_atomic(&context_hash_path(store, agent), body.to_string().as_bytes())
}

fn save_acp_session(store: &Store, agent: &Agent, session_id: &str) -> std::io::Result<()> {
    if session_id.is_empty() {
        return Ok(());
    }
    let path = acp_session_path(store, agent);
    let body = serde_json::json!({"harness": agent.harness,
        "sessionId": session_id,
        "workspace": agent.workspace.as_deref().unwrap_or("")});
    crate::store::write_atomic(&path, body.to_string().as_bytes())
}

fn embedded_session_path(store: &Store, agent: &Agent) -> PathBuf {
    store.agent_dir(&agent.id).join("sessions").join("embedded-session.json")
}
fn load_embedded_session(store: &Store, agent: &Agent, model: &str, cwd: &Path) -> Option<String> {
    let text = crate::store::read_text_guarded(&embedded_session_path(store, agent), 65_536).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    if v.get("harness").and_then(|h| h.as_str()) != Some(agent.harness.as_str())
        || v.get("model").and_then(|m| m.as_str()) != Some(model)
        || v.get("workspace").and_then(|w| w.as_str())
            != Some(cwd.to_string_lossy().as_ref()) {
        return None;
    }
    v.get("sessionId").and_then(|s| s.as_str())
        .filter(|s| !s.is_empty()).map(String::from)
}
fn save_embedded_session(store: &Store, agent: &Agent, session_id: &str,
    model: &str, cwd: &Path) -> std::io::Result<()> {
    if session_id.is_empty() { return Ok(()); }
    let body = serde_json::json!({"harness": agent.harness,
        "sessionId": session_id, "model": model,
        "workspace": cwd.to_string_lossy()});
    crate::store::write_atomic(&embedded_session_path(store, agent), body.to_string().as_bytes())
}

/// Append failures are errors the caller must see, never a silent
/// Ok with history missing. The turn's own error stays primary.
fn finish_turn_result(
    result: Result<String, String>,
    record_error: Option<String>,
    persist_error: Option<String>,
) -> Result<String, String> {
    let mut save_errors: Vec<String> = Vec::new();
    if let Some(e) = record_error {
        save_errors.push(format!("a turn event could not be saved to chat history: {e}"));
    }
    if let Some(e) = persist_error {
        save_errors.push(format!("the reply could not be saved to chat history: {e}"));
    }
    match (result, save_errors.is_empty()) {
        (Ok(text), true) => Ok(text),
        (Ok(_), false) => Err(format!(
            "The agent answered, but {}. Check the data folder is writable, then retry.",
            save_errors.join("; ")
        )),
        (Err(e), true) => Err(e),
        (Err(e), false) => Err(format!("{e} (also {})", save_errors.join("; "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_generation_stop_and_reason_precedence() {
        let c = TurnControl::new();
        assert!(c.begin_for("a"));
        let gen_a = c.generation();
        c.end();
        assert!(c.begin_for("a"));
        // Watcher from turn A must not stop turn B.
        assert!(!c.request_stop_reason_gen(Some(gen_a), STOPPED_BY_WATCHDOG));
        assert!(!c.stop_requested());
        // Person stop, then watchdog: reason stays user.
        assert!(c.request_stop());
        assert!(!c.request_stop_reason(STOPPED_BY_WATCHDOG));
        assert_eq!(c.stop_reason().as_deref(), Some(STOPPED_BY_USER));
        c.end();
        // Watchdog first, person upgrades.
        assert!(c.begin_for("a"));
        assert!(c.request_stop_reason(STOPPED_BY_WATCHDOG));
        assert!(c.request_stop());
        assert_eq!(c.stop_reason().as_deref(), Some(STOPPED_BY_USER));
        c.end();
    }

    #[test]
    fn downscale_caps_longest_side_and_keeps_small() {
        let big = image::DynamicImage::new_rgb8(3000, 1000);
        let mut png = std::io::Cursor::new(Vec::new());
        big.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let (out, mime) = downscale_image(&png.into_inner(), "image/png");
        assert_eq!(mime, "image/jpeg");
        let dims = image::ImageReader::new(std::io::Cursor::new(&out))
            .with_guessed_format().unwrap().into_dimensions().unwrap();
        assert_eq!(dims, (1568, 523));
        let small = image::DynamicImage::new_rgb8(10, 10);
        let mut png = std::io::Cursor::new(Vec::new());
        small.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let bytes = png.into_inner();
        let (out, mime) = downscale_image(&bytes, "image/png");
        assert_eq!((out, mime.as_str()), (bytes, "image/png"));
        // GIF passes through (animation preserved).
        let (out, mime) = downscale_image(b"GIF89a....", "image/gif");
        assert_eq!(mime, "image/gif");
        assert_eq!(out.len(), 10);
    }

    fn perm_req() -> PermissionRequest {
        PermissionRequest {
            title: "Run shell command".into(),
            detail: "ls".into(),
            diff: String::new(),
            options: vec![
                crate::acp::PermissionOption { option_id: "allow_once".into(), name: "Allow once".into(), kind: "allow_once".into() },
                crate::acp::PermissionOption { option_id: "reject_once".into(), name: "Reject".into(), kind: "reject_once".into() },
            ],
        }
    }

    #[test]
    fn permission_declines_without_surface_and_waits_for_person_on_ui() {
        let c = TurnControl::new();
        // No person attached: decline immediately, never auto-approve.
        assert_eq!(c.request_permission(&perm_req()), None);
        // UI surface: turn blocks, modal decision unblocks with choice.
        c.set_permission_surface(PermissionSurface::Ui);
        let handle = c.clone_handle();
        let waiter = std::thread::spawn(move || handle.request_permission(&perm_req()));
        let mut seen = None;
        for _ in 0..100 {
            seen = c.pending_permission();
            if seen.is_some() { break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (seen_id, seen_req) = seen.unwrap();
        assert_eq!(seen_req.title, "Run shell command");
        assert!(!c.decide_permission(seen_id + 99, Some("allow_once".into())), "stale click must not decide");
        assert!(c.decide_permission(seen_id, Some("allow_once".into())));
        assert_eq!(waiter.join().unwrap(), Some("allow_once".to_string()));
        assert!(c.pending_permission().is_none());
        // Deny path.
        let handle = c.clone_handle();
        let waiter = std::thread::spawn(move || handle.request_permission(&perm_req()));
        let mut deny_id = 0;
        for _ in 0..100 {
            if let Some((id, _)) = c.pending_permission() { deny_id = id; break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(c.decide_permission(deny_id, None));
        assert_eq!(waiter.join().unwrap(), None);
        // Deciding with nothing waiting is a no-op, not a panic.
        assert!(!c.decide_permission(deny_id, Some("allow_once".into())));
    }

    #[test]
    fn append_errors_propagate_instead_of_silent_ok() {
        assert_eq!(
            finish_turn_result(Ok("hi".into()), None, None),
            Ok("hi".to_string())
        );
        let err = finish_turn_result(Ok("hi".into()), None, Some("disk full".into()))
            .unwrap_err();
        assert!(err.contains("disk full"), "{err}");
        let err = finish_turn_result(Err("boom".into()), Some("ro".into()), None)
            .unwrap_err();
        assert!(err.contains("boom") && err.contains("ro"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn claim_before_append_and_append_error_releases_slot() {
        use std::sync::atomic::{AtomicU64, Ordering as AOrd};
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ins-turn-{}-{}",
            now_ms(),
            N.fetch_add(1, AOrd::SeqCst)
        ));
        let store = Store::open(root).unwrap();
        harness::add_custom_harness(&store.root, "Fake", "/bin/sh").unwrap();
        let agent = store.create_agent("Scout", 0, "custom-fake", "m", None).unwrap();
        let control = TurnControl::new();

        // A turn that loses the claim appends nothing.
        assert!(control.begin());
        let err = run_turn(&store, &agent, "halo", &control, &mut |_| {}).unwrap_err();
        assert!(err.contains("already running"), "{err}");
        assert!(store.history(&agent.id).is_empty(), "loser left a message");
        control.end();

        // Append failure propagates and releases the slot.
        let chat = store.agent_dir(&agent.id).join("sessions").join("chat.jsonl");
        std::fs::create_dir_all(&chat).unwrap();
        let err = run_turn(&store, &agent, "halo", &control, &mut |_| {}).unwrap_err();
        assert!(err.contains("Could not save your message"), "{err}");
        assert_eq!(control.state(), TurnState::Idle);
    }

    #[test]
    fn takeover_pause_blocks_until_done_and_times_out() {
        let c = TurnControl::new();
        assert!(c.wait_while_paused("a1", Duration::from_millis(10)), "not paused");
        assert!(c.pause_for("a1", "captcha"));
        assert_eq!(c.is_paused_for("a1").as_deref(), Some("captcha"));
        assert!(c.is_paused_for("other").is_none(), "other agent unaffected");
        // Waiter blocks, Done (resume_for) wakes it fast.
        let handle = c.clone_handle();
        let waiter = std::thread::spawn(move || {
            let t = std::time::Instant::now();
            (handle.wait_while_paused("a1", Duration::from_secs(30)), t.elapsed())
        });
        std::thread::sleep(Duration::from_millis(80));
        assert!(c.resume_for("a1"));
        let (resumed, elapsed) = waiter.join().unwrap();
        assert!(resumed && elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert!(!c.resume_for("a1"), "second Done is a no-op");
        // Timeout: gate opens by itself, turn never hangs forever.
        assert!(c.pause_for("a1", "2fa"));
        assert!(!c.wait_while_paused("a1", Duration::from_millis(60)));
        c.resume_for("a1");
        // end() clears a shut gate for the next turn.
        c.begin();
        assert!(c.pause_for("a1", "captcha"));
        c.end();
        assert!(c.pause_info().is_none());
    }

    #[test]
    fn active_agent_tracks_background_turn_owner() {
        let c = TurnControl::new();
        assert_eq!(c.active_agent(), None);
        assert!(c.begin_for("hunter-1"));
        assert_eq!(c.active_agent().as_deref(), Some("hunter-1"));
        assert!(!c.begin_for("scout-1"), "second turn refused");
        assert_eq!(c.active_agent().as_deref(), Some("hunter-1"));
        c.end();
        assert_eq!(c.active_agent(), None);
    }

    #[test]
    fn steer_rejected_at_idle_accepted_while_running() {
        let c = TurnControl::new();
        assert_eq!(c.state(), TurnState::Idle);
        assert!(c.steer("halo").is_err());
        c.begin();
        assert!(c.steer("fokus ke recon").is_ok());
        assert_eq!(c.drain_steer(), vec!["fokus ke recon".to_string()]);
        c.end();
        assert!(c.steer("halo").is_err());
        // Late steer after close is rejected, queue reported.
        c.begin();
        assert!(c.steer("late").is_ok());
        assert_eq!(c.close_steer(), vec!["late".to_string()]);
        assert!(c.steer("later").is_err());
        c.end();
    }
    #[test]
    fn permission_queue_second_waiter_visible_and_decidable() {
        let c = TurnControl::new();
        c.set_permission_surface(PermissionSurface::Ui);
        let h1 = c.clone_handle();
        let h2 = c.clone_handle();
        let w1 = std::thread::spawn(move || h1.request_permission(&perm_req()));
        let w2 = std::thread::spawn(move || h2.request_permission(&perm_req()));
        let mut queue = Vec::new();
        for _ in 0..200 {
            queue = c.pending_permissions();
            if queue.len() == 2 { break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(queue.len(), 2, "second waiter queued, not declined unseen");
        // Decide the back of the queue first; front still waits.
        assert!(c.decide_permission(queue[1].0, Some("allow_once".into())));
        assert_eq!(c.pending_permissions().len(), 1);
        assert!(c.decide_permission(queue[0].0, None));
        let results = [w1.join().unwrap(), w2.join().unwrap()];
        assert!(results.contains(&Some("allow_once".to_string())));
        assert!(results.contains(&None));
        assert!(c.pending_permission().is_none());
    }

    #[test]
    fn terminal_permission_honours_stop_timeout_and_choice() {
        let req = perm_req();
        // Typed choice still works.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send("1".to_string()).unwrap();
        assert_eq!(
            terminal_permission_wait(&req, &rx, &|| false, Duration::from_secs(5)),
            Some("allow_once".to_string()));
        // Enter / bad number decline.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send("".to_string()).unwrap();
        assert_eq!(terminal_permission_wait(&req, &rx, &|| false, Duration::from_secs(5)), None);
        // Stop lands while nobody types (was: read_line forever).
        let (_tx, rx) = std::sync::mpsc::channel::<String>();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            flag.store(true, Ordering::SeqCst);
        });
        let start = std::time::Instant::now();
        assert_eq!(
            terminal_permission_wait(&req, &rx,
                &|| stop.load(Ordering::SeqCst), Duration::from_secs(300)),
            None);
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        // Timeout declines too.
        let (_tx, rx) = std::sync::mpsc::channel::<String>();
        assert_eq!(
            terminal_permission_wait(&req, &rx, &|| false, Duration::from_millis(80)),
            None);
    }
}
