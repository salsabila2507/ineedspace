//! Agent-to-agent mailbox, channels, and routines.
//! One event log per workspace (`events.jsonl`); deliveries, channel
//! posts, acks, and routine definitions are all events, so the state
//! can be rebuilt by replaying the log. The log is append-only in
//! normal use and compacted when it grows past a cap (regression):
//! dead history is dropped, unread/pending mail and live definitions
//! never are.

use crate::store::{now_ms, FileLock, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub id: u128,
    pub kind: String, // deliver | ack | channel | routine
    pub from: String,
    pub to: String, // agent id, or channel name for kind=channel
    pub text: String,
    pub ts_ms: u128,
    #[serde(default)]
    pub every_minutes: u64, // routines only
}

fn log_path(store: &Store) -> std::path::PathBuf {
    store.root.join("events.jsonl")
}

/// Path of the event log, so the GUI team panel can stamp-cache
/// one parse instead of re-reading the whole log per repaint
/// (regression). Readers must treat the contents as append-mostly:
/// compaction rewrites it atomically, so a stamp change is the
/// signal to re-parse, never a partial read.
pub fn events_log_path(store: &Store) -> std::path::PathBuf {
    log_path(store)
}

/// Caller must hold events.lock (every writer does: append_new,
/// claim_due, wake claim). Auto-compaction below relies on it.
fn append_locked(store: &Store, ev: &Event) -> std::io::Result<()> {
    let mut f = crate::store::open_append_guarded(&log_path(store))?;
    // Torn tail (regression): truncate under events.lock, never
    // terminate. Terminating bricked every later checked
    // writer with a damaged middle line.
    crate::store::truncate_torn_tail(&mut f)?;
    writeln!(f, "{}", serde_json::to_string(ev).unwrap())?;
    f.sync_data()?;
    // Growth cap: past the threshold, drop dead history under the
    // lock we already hold. Best effort only: this event is durable
    // either way, so a compaction failure must not fail the append
    // (the caller would retry and duplicate the delivery).
    if let Ok(m) = f.metadata() {
        maybe_auto_compact(store, m.len(), COMPACT_THRESHOLD_BYTES);
    }
    Ok(())
}

/// Append one event with a fresh id, atomically across processes.
fn append_new(
    store: &Store,
    kind: &str,
    from: &str,
    to: &str,
    text: &str,
    every_minutes: u64,
) -> std::io::Result<Event> {
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    append_new_locked(store, kind, from, to, text, every_minutes)
}

/// Backpressure ceiling (regression): new mail/channel content
/// is refused once the log passes this and compaction cannot
/// shrink it (unread backlog), well before the 256 MiB
/// checked-read cap bricks every writer including acks.
/// Acks/deletes/claims still append, so the backlog can
/// always drain and compaction can then shrink the log.
const LOG_BACKPRESSURE_BYTES: u64 = 192 * 1024 * 1024;

/// Caller must hold events.lock.
fn ensure_log_room(store: &Store) -> std::io::Result<()> {
    ensure_log_room_at(store, LOG_BACKPRESSURE_BYTES)
}

fn ensure_log_room_at(store: &Store, ceiling: u64) -> std::io::Result<()> {
    let len = match fs::metadata(log_path(store)) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if len <= ceiling {
        return Ok(());
    }
    // Dead history may be most of it: compact first, refuse
    // only if the kept set itself is over the ceiling.
    let _ = compact_locked(store, now_ms(), CompactionLimits::default());
    let len = fs::metadata(log_path(store)).map(|m| m.len()).unwrap_or(len);
    if len <= ceiling {
        return Ok(());
    }
    Err(invalid(&format!(
        "event log is {} MB of mostly unread mail; new mail is paused until recipients ack and compaction can shrink it (run: ineedspace mail compact)",
        len / (1024 * 1024))))
}

/// Caller must hold events.lock. Check-then-append operations
/// (ack/delete/fire) use this so the check and the append are one
/// atomic step across processes, not two racy ones.
fn append_new_locked(
    store: &Store,
    kind: &str,
    from: &str,
    to: &str,
    text: &str,
    every_minutes: u64,
) -> std::io::Result<Event> {
    if matches!(kind, "deliver" | "channel") {
        ensure_log_room(store)?;
    }
    let ev = Event {
        id: next_id(store)?,
        kind: kind.into(),
        from: from.into(),
        to: to.into(),
        text: text.into(),
        ts_ms: now_ms(),
        every_minutes,
    };
    append_locked(store, &ev)?;
    Ok(ev)
}

/// Append several events as one write + one sync (regression).
/// Channel fan-out used to append post + each delivery separately:
/// a failure midway left some agents unwoken, and the identical-
/// post cooldown then blocked the retry that would have woken
/// them. It also re-parsed the whole log for next_id per delivery.
/// Caller must hold events.lock.
fn append_batch_locked(
    store: &Store,
    items: &[(&str, &str, &str, &str, u64)],
) -> std::io::Result<Vec<Event>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items.iter().any(|(k, ..)| matches!(*k, "deliver" | "channel")) {
        ensure_log_room(store)?;
    }
    let mut next = next_id(store)?;
    let now = now_ms();
    let mut evs = Vec::with_capacity(items.len());
    let mut out = String::new();
    for (kind, from, to, text, every) in items {
        let ev = Event {
            id: next,
            kind: (*kind).into(),
            from: (*from).into(),
            to: (*to).into(),
            text: (*text).into(),
            ts_ms: now,
            every_minutes: *every,
        };
        next += 1;
        out.push_str(&serde_json::to_string(&ev).unwrap());
        out.push('\n');
        evs.push(ev);
    }
    let mut f = crate::store::open_append_guarded(&log_path(store))?;
    crate::store::truncate_torn_tail(&mut f)?;
    f.write_all(out.as_bytes())?;
    f.sync_data()?;
    if let Ok(m) = f.metadata() {
        maybe_auto_compact(store, m.len(), COMPACT_THRESHOLD_BYTES);
    }
    Ok(evs)
}

/// Per-line cap for streaming log reads (regression). The largest
/// legitimate event is a 1 MB mail whose JSON escaping can
/// expand ~6x; 16 MiB leaves headroom without letting one
/// damaged line allocate unbounded.
const MAX_EVENT_LINE_BYTES: u64 = 16 * 1024 * 1024;

/// Read one line (including its newline) with a hard cap.
/// Returns Ok(None) at EOF, Err(InvalidData) when the line is
/// over the cap (the rest of that line is NOT consumed).
fn read_line_capped(
    reader: &mut BufReader<fs::File>,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let n = reader.by_ref()
        .take(MAX_EVENT_LINE_BYTES + 1)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() as u64 > MAX_EVENT_LINE_BYTES
        && line.last() != Some(&b'\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("event line is over {} bytes", MAX_EVENT_LINE_BYTES)));
    }
    Ok(Some(line))
}

pub fn events(store: &Store) -> Vec<Event> {
    // Lossy per line for display readers: one invalid UTF-8
    // byte must not make the whole log appear empty in the UI.
    // Writers use events_checked below and fail closed.
    // Streaming (regression): no total-file cap, so a log past
    // the old 256 MiB read cap still displays instead of
    // looking like all mail vanished. Oversized/damaged lines
    // are skipped, same lossy contract as before.
    let Ok(file) = crate::store::open_read_guarded(&log_path(store))
    else { return Vec::new() };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut out = Vec::new();
    loop {
        match read_line_capped(&mut reader) {
            Ok(Some(line)) => {
                if let Ok(ev) = serde_json::from_slice::<Event>(
                    line.trim_ascii_end()) {
                    out.push(ev);
                }
            }
            Ok(None) => break,
            Err(_) => {
                // Oversized line: skip to its newline in
                // bounded chunks, keep displaying the rest.
                let mut sink = Vec::new();
                loop {
                    sink.clear();
                    match reader.by_ref().take(64 * 1024)
                        .read_until(b'\n', &mut sink) {
                        Ok(0) => return out,
                        Ok(_) if sink.last() == Some(&b'\n') => break,
                        Ok(_) => continue,
                        Err(_) => return out,
                    }
                }
            }
        }
    }
    out
}

/// Checked event log (regression): only NotFound is empty. A
/// damaged line anywhere but a torn final append (no trailing
/// newline, crash mid-write) is an error, never silently
/// dropped: a lost ack/routine_delete line resurrects deleted
/// routines and re-wakes acked mail, and an unreadable log
/// read as empty reset next_id to 1 and duplicated ids.
/// Every writer and next_id go through here.
pub fn events_checked(store: &Store) -> std::io::Result<Vec<Event>> {
    let bytes = match crate::store::read_file_guarded(
        &log_path(store), 256 * 1024 * 1024) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    parse_events_checked(&bytes)
}

fn parse_events_checked(bytes: &[u8]) -> std::io::Result<Vec<Event>> {
    let ends_newline = bytes.last() == Some(&b'\n');
    let lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    let last_nonblank = lines.iter().rposition(|l| {
        !l.iter().all(|b| b.is_ascii_whitespace())
    });
    let damaged = |i: usize, why: String| std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("events.jsonl line {} is damaged ({why}); refusing to write until it is repaired", i + 1));
    let mut out: Vec<Event> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for (i, line) in lines.iter().enumerate() {
        if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
        if Some(i) == last_nonblank && !ends_newline {
            // Unterminated tail is always torn (regression), even
            // when the prefix still parses: a cut ack/routine
            // delete parses as a different id and would act on
            // the wrong record. Writers truncate it under lock.
            continue;
        }
        // Strict UTF-8 via from_slice (regression): lossy decode
        // turned a damaged byte in routine/workflow text into
        // U+FFFD and mutated the prompt silently.
        let ev: Event = serde_json::from_slice(line)
            .map_err(|e| damaged(i, e.to_string()))?;
        validate_event(&ev, &mut seen_ids)
            .map_err(|why| damaged(i, why))?;
        out.push(ev);
    }
    Ok(out)
}

/// Semantic check (regression): valid JSON with a broken
/// reference field used to replay as "no ack / no delete /
/// no claim" and resurrect mail and routines while
/// events_checked stayed green. Shared by the whole-file
/// checked parse and streaming compaction (regression).
fn validate_event(
    ev: &Event,
    seen_ids: &mut std::collections::HashSet<u128>,
) -> Result<(), String> {
    if ev.id == 0 || !seen_ids.insert(ev.id) {
        return Err(format!("duplicate or zero event id {}", ev.id));
    }
    if ev.kind.is_empty() || ev.kind.trim() != ev.kind {
        return Err(format!("bad event kind {:?}", ev.kind));
    }
    let numeric_text = matches!(ev.kind.as_str(),
        "ack" | "wake_claim" | "run_done" | "run_failed");
    if numeric_text && ev.text.parse::<u128>().map(|n| n == 0).unwrap_or(true) {
        return Err(format!("{} text is not an event id", ev.kind));
    }
    if ev.kind == "routine_delete"
        && ev.to.parse::<u128>().map(|n| n == 0).unwrap_or(true) {
        return Err("routine_delete target is not a routine id".into());
    }
    if ev.kind == "workflow" {
        let steps: Vec<WorkflowStep> = serde_json::from_str(&ev.text)
            .map_err(|e| format!("workflow steps: {e}"))?;
        if steps.is_empty() || steps.len() > 32
            || steps.iter().any(|st| st.agent.trim().is_empty()
                || st.prompt.trim().is_empty()) {
            return Err("workflow steps are empty or invalid".into());
        }
    }
    Ok(())
}

fn next_id(store: &Store) -> std::io::Result<u128> {
    Ok(events_checked(store)?.iter().map(|e| e.id).max().unwrap_or(0) + 1)
}

// ---------- event log compaction (regression) ----------

/// Auto-compact once the log passes this size. Dead history is
/// bounded by the limits below; unread mail is never dropped, so a
/// huge unread backlog can legitimately stay over the cap.
pub const COMPACT_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct CompactionLimits {
    /// Acked deliveries kept per recipient (newest first), so
    /// delivery status stays answerable for recent mail.
    pub acked_keep_per_recipient: usize,
    /// Acked deliveries older than this are dropped even under
    /// the per-recipient count.
    pub acked_max_age_ms: u128,
    /// Channel posts kept per channel (posts inside the 10-minute
    /// cooldown window are always kept, cap or not).
    pub channel_keep_per_channel: usize,
    /// workflow_run/workflow_step events kept per workflow.
    pub workflow_history_keep: usize,
}

impl Default for CompactionLimits {
    fn default() -> Self {
        Self {
            acked_keep_per_recipient: 200,
            acked_max_age_ms: 7 * 86_400_000,
            channel_keep_per_channel: 100,
            workflow_history_keep: 20,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactionReport {
    pub events_before: usize,
    pub events_after: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub dropped: usize,
}

/// Compact the event log now, under the same cross-process lock as
/// every writer. The rewrite is write_atomic (tmp + fsync + rename),
/// so lock-free readers see the old or the new complete log, never
/// a torn one.
pub fn compact(store: &Store) -> std::io::Result<CompactionReport> {
    compact_at(store, now_ms(), CompactionLimits::default())
}

pub fn compact_at(
    store: &Store,
    now: u128,
    limits: CompactionLimits,
) -> std::io::Result<CompactionReport> {
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    compact_locked(store, now, limits)
}

/// Auto-compaction from append_locked (lock already held). Thrash
/// guard: if the kept set is still over the threshold (unread
/// backlog), do not re-parse and rewrite on every append; retry
/// only after the log grows by another 1 MiB or 25%.
fn maybe_auto_compact(store: &Store, len: u64, threshold: u64) {
    if len <= threshold {
        return;
    }
    use std::collections::HashMap;
    use std::sync::Mutex;
    static LAST_ATTEMPT: Mutex<Option<HashMap<std::path::PathBuf, u64>>> =
        Mutex::new(None);
    {
        let mut guard = LAST_ATTEMPT.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        let last = map.get(&store.root).copied().unwrap_or(0);
        if last > 0 && len <= last + (1024 * 1024).max(last / 4) {
            return;
        }
        map.insert(store.root.clone(), len);
    }
    let _ = compact_locked(store, now_ms(), CompactionLimits::default());
}

/// Lightweight per-event metadata for streaming compaction
/// (regression): everything the keep-set decision needs, without
/// retaining mail/channel text. `text_id` is the parsed
/// numeric text of ack/wake_claim/run_* events only.
struct EventMeta {
    id: u128,
    kind: String,
    from: String,
    to: String,
    ts_ms: u128,
    text_id: Option<u128>,
    offset: u64,
    len: u64,
}

/// Caller must hold events.lock.
///
/// Streaming two-pass compaction (regression): pass 1 reads the
/// log line by line (per-line cap, NO total-file cap) keeping
/// only metadata + byte offsets; pass 2 copies kept raw lines
/// into the atomic tmp file. The old whole-file read shared
/// the 256 MiB cap with every writer, so once a legit unread
/// backlog crossed it, `mail compact` failed exactly when it
/// was the only rescue and the log was bricked short of
/// manual truncation (unread loss + id reuse).
fn compact_locked(
    store: &Store,
    now: u128,
    limits: CompactionLimits,
) -> std::io::Result<CompactionReport> {
    use std::collections::{HashMap, HashSet};
    let path = log_path(store);
    // A planted symlink must not be silently replaced by a regular
    // file (rename would orphan whatever it pointed at).
    match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(invalid(
                "events.jsonl is a symlink; refusing to compact it",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CompactionReport {
                events_before: 0, events_after: 0,
                bytes_before: 0, bytes_after: 0, dropped: 0,
            });
        }
        Err(e) => return Err(e),
    }
    let file = crate::store::open_read_guarded(&path)?;
    let bytes_before = file.metadata()?.len();
    // Pass 1: metadata only. Checked semantics identical to
    // parse_events_checked: damaged non-tail line refuses
    // (compaction must never permanently delete a damaged
    // ack/delete line), unterminated tail is torn and dropped.
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut all: Vec<EventMeta> = Vec::new();
    let mut seen_ids: HashSet<u128> = HashSet::new();
    let mut lines_before = 0usize;
    let mut offset: u64 = 0;
    let mut line_no = 0usize;
    loop {
        let line = match read_line_capped(&mut reader) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => return Err(std::io::Error::new(
                e.kind(),
                format!("events.jsonl line {} is damaged ({e}); refusing to write until it is repaired",
                    line_no + 1))),
        };
        line_no += 1;
        let line_len = line.len() as u64;
        let terminated = line.last() == Some(&b'\n');
        let body = line.trim_ascii_end();
        if !body.iter().all(|b| b.is_ascii_whitespace()) {
            lines_before += 1;
            if terminated {
                let damaged = |why: String| std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("events.jsonl line {line_no} is damaged ({why}); refusing to write until it is repaired"));
                let ev: Event = serde_json::from_slice(body)
                    .map_err(|e| damaged(e.to_string()))?;
                validate_event(&ev, &mut seen_ids)
                    .map_err(damaged)?;
                let text_id = matches!(ev.kind.as_str(),
                    "ack" | "wake_claim" | "run_done" | "run_failed")
                    .then(|| ev.text.parse::<u128>().ok())
                    .flatten();
                all.push(EventMeta {
                    id: ev.id, kind: ev.kind, from: ev.from,
                    to: ev.to, ts_ms: ev.ts_ms, text_id,
                    offset, len: line_len,
                });
            }
            // Unterminated non-blank tail: torn, counted in
            // lines_before so `dropped` includes it.
        }
        offset += line_len;
    }
    let events_before = all.len();

    // --- decide the keep set (by index) ---
    let mut keep: HashSet<usize> = HashSet::new();
    // Acked set + routine last-fire, one pass (regression index
    // semantics, on metadata instead of full events).
    let acked_pairs: HashSet<(&str, u128)> = all.iter()
        .filter(|e| e.kind == "ack")
        .filter_map(|e| e.text_id.map(|id| (e.from.as_str(), id)))
        .collect();
    let acked = |e: &EventMeta| acked_pairs.contains(&(e.to.as_str(), e.id));
    let mut routine_deliveries: HashMap<(u128, &str), Vec<usize>> =
        HashMap::new();
    for (i, e) in all.iter().enumerate() {
        if e.kind == "deliver" {
            if let Some(rid) = e.from.strip_prefix("routine:")
                .and_then(|v| v.parse::<u128>().ok()
                    .filter(|rid| v == rid.to_string())) {
                routine_deliveries
                    .entry((rid, e.to.as_str())).or_default().push(i);
            }
        }
    }

    // Live routines + their last-fire delivery. Dropping that
    // delivery would reset due_routines to the routine's creation
    // time and refire it immediately, so it is kept even when
    // acked and old (with its ack, below, so it stays read).
    let deleted_routines: HashSet<u128> = all.iter()
        .filter(|e| e.kind == "routine_delete")
        .filter_map(|e| e.to.parse().ok()).collect();
    let mut last_routine_fire: HashSet<usize> = HashSet::new();
    for (i, r) in all.iter().enumerate() {
        if r.kind != "routine" || deleted_routines.contains(&r.id) {
            continue;
        }
        keep.insert(i);
        if let Some(j) = routine_deliveries
            .get(&(r.id, r.to.as_str()))
            .and_then(|idxs| idxs.iter().copied()
                .max_by_key(|&j| (all[j].ts_ms, j)))
        {
            last_routine_fire.insert(j);
        }
    }

    // Deliveries: unread always (pending work, however old);
    // acked only recent + per-recipient cap, plus last routine
    // fires. Satellites of kept deliveries kept below, so
    // delivery_status is the same after compaction.
    let mut acked_by_recipient: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, e) in all.iter().enumerate() {
        if e.kind != "deliver" {
            continue;
        }
        if !acked(e) || last_routine_fire.contains(&i) {
            keep.insert(i);
        } else if now.saturating_sub(e.ts_ms) <= limits.acked_max_age_ms {
            acked_by_recipient.entry(&e.to).or_default().push(i);
        }
    }
    for idxs in acked_by_recipient.values_mut() {
        idxs.sort_by_key(|&i| (std::cmp::Reverse(all[i].ts_ms), std::cmp::Reverse(i)));
        for &i in idxs.iter().take(limits.acked_keep_per_recipient) {
            keep.insert(i);
        }
    }
    let kept_delivery_ids: HashSet<u128> = keep.iter()
        .filter(|&&i| all[i].kind == "deliver")
        .map(|&i| all[i].id).collect();
    let kept_delivery_to: HashSet<(u128, &str)> = keep.iter()
        .filter(|&&i| all[i].kind == "deliver")
        .map(|&i| (all[i].id, all[i].to.as_str())).collect();
    let mut ack_kept_for: HashSet<u128> = HashSet::new();
    for (i, e) in all.iter().enumerate() {
        match e.kind.as_str() {
            "ack" => {
                if let Some(id) = e.text_id {
                    if kept_delivery_to.contains(&(id, e.from.as_str()))
                        && ack_kept_for.insert(id)
                    {
                        keep.insert(i);
                    }
                }
            }
            "wake_claim" | "run_done" | "run_failed" => {
                if let Some(id) = e.text_id {
                    if kept_delivery_ids.contains(&id) {
                        keep.insert(i);
                    }
                }
            }
            _ => {}
        }
    }

    // Channels: newest N per channel, plus everything inside
    // the 10-minute identical-post cooldown window.
    let mut channel_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, e) in all.iter().enumerate() {
        if e.kind == "channel" {
            if now < e.ts_ms.saturating_add(600_000) {
                keep.insert(i);
            }
            channel_by_name.entry(&e.to).or_default().push(i);
        }
    }
    for idxs in channel_by_name.values_mut() {
        idxs.sort_by_key(|&i| (std::cmp::Reverse(all[i].ts_ms), std::cmp::Reverse(i)));
        for &i in idxs.iter().take(limits.channel_keep_per_channel) {
            keep.insert(i);
        }
    }

    // Workflows: only the final live definition per name.
    let mut live_workflow: HashMap<&str, usize> = HashMap::new();
    for (i, e) in all.iter().enumerate() {
        match e.kind.as_str() {
            "workflow" => { live_workflow.insert(&e.to, i); }
            "workflow_delete" => { live_workflow.remove(e.to.as_str()); }
            _ => {}
        }
    }
    for &i in live_workflow.values() {
        keep.insert(i);
    }
    let mut wf_history: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, e) in all.iter().enumerate() {
        if e.kind == "workflow_run" || e.kind == "workflow_step" {
            wf_history.entry(&e.to).or_default().push(i);
        }
    }
    for idxs in wf_history.values_mut() {
        idxs.sort_by_key(|&i| (std::cmp::Reverse(all[i].ts_ms), std::cmp::Reverse(i)));
        for &i in idxs.iter().take(limits.workflow_history_keep) {
            keep.insert(i);
        }
    }

    // Unknown kinds are kept: this build cannot prove they
    // are dead. Old compaction markers are replaced, not kept.
    const KNOWN: &[&str] = &[
        "deliver", "ack", "channel", "routine", "routine_delete",
        "workflow", "workflow_delete", "workflow_run", "workflow_step",
        "wake_claim", "run_done", "run_failed", "compacted",
    ];
    for (i, e) in all.iter().enumerate() {
        if !KNOWN.contains(&e.kind.as_str()) {
            keep.insert(i);
        }
    }

    // High-water mark: if the highest id was dropped, next_id
    // would reuse it and an old delivery id would silently
    // point at new mail. A marker event carries it forward.
    let max_id = all.iter().map(|e| e.id).max().unwrap_or(0);
    let kept_count = keep.len();
    let need_marker = max_id > 0
        && !all.iter().enumerate()
            .any(|(i, e)| keep.contains(&i) && e.id == max_id);
    let events_after = kept_count + usize::from(need_marker);
    let dropped = lines_before.saturating_sub(events_after);
    let kept_bytes: u64 = all.iter().enumerate()
        .filter(|(i, _)| keep.contains(i))
        .map(|(_, e)| e.len).sum();
    let marker = need_marker.then(|| {
        let ev = Event {
            id: max_id,
            kind: "compacted".into(),
            from: "compaction".into(),
            to: String::new(),
            text: format!("dropped {} dead events",
                events_before - kept_count),
            ts_ms: now,
            every_minutes: 0,
        };
        serde_json::to_string(&ev).unwrap() + "\n"
    });
    let bytes_after = kept_bytes
        + marker.as_ref().map(|m| m.len() as u64).unwrap_or(0);
    if dropped == 0 && bytes_after == bytes_before {
        return Ok(CompactionReport {
            events_before, events_after,
            bytes_before, bytes_after, dropped: 0,
        });
    }
    // Pass 2: copy kept raw lines verbatim (no re-serialize,
    // so unknown fields in kept events survive), then marker.
    let mut src = reader.into_inner();
    crate::store::write_atomic_with(&path, |out| {
        let mut buf = vec![0u8; 64 * 1024];
        for (i, e) in all.iter().enumerate() {
            if !keep.contains(&i) { continue; }
            src.seek(SeekFrom::Start(e.offset))?;
            let mut left = e.len;
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                src.read_exact(&mut buf[..want])?;
                out.write_all(&buf[..want])?;
                left -= want as u64;
            }
        }
        if let Some(m) = &marker {
            out.write_all(m.as_bytes())?;
        }
        Ok(())
    })?;
    Ok(CompactionReport {
        events_before, events_after,
        bytes_before, bytes_after, dropped,
    })
}

fn invalid(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.to_string())
}
fn need(value: &str, what: &str) -> std::io::Result<()> {
    if value.trim().is_empty() { Err(invalid(&format!("{what} must not be empty"))) } else { Ok(()) }
}

/// Internal senders nobody may forge through deliver. Owner is
/// a legitimate local CLI/GUI sender; the team API blocks it
/// separately so a token holder cannot claim to be the owner.
pub fn reserved_sender(from: &str) -> bool {
    let f = from.trim().to_lowercase();
    f == "wake" || f == "routine"
        || f.starts_with("routine:") || f.starts_with("channel:")
}

/// Deliver a message from one agent to another agent's mailbox.
pub fn deliver(store: &Store, from: &str, to: &str, text: &str) -> std::io::Result<Event> {
    need(from, "sender")?; need(to, "recipient")?; need(text, "message")?;
    // Reserved internal senders cannot be forged through deliver
    // (routine fire/wake claim append directly, never via here),
    // and self-mail would wake-loop forever.
    if reserved_sender(from) {
        return Err(invalid("sender name is reserved"));
    }
    if from.trim().eq_ignore_ascii_case(to.trim()) {
        return Err(invalid("cannot mail yourself"));
    }
    if text.len() > 1_000_000 { return Err(invalid("message is over 1MB")); }
    append_new(store, "deliver", from.trim(), to.trim(), text, 0)
}

/// Unread deliveries for an agent (delivered and not yet acked by it).
pub fn inbox(store: &Store, agent_id: &str) -> Vec<Event> {
    inbox_from(&events(store), agent_id)
}

/// Checked inbox (regression): API/CLI decisions must not read a
/// damaged log as empty or resurrect acked mail.
pub fn inbox_checked(store: &Store, agent_id: &str) -> std::io::Result<Vec<Event>> {
    Ok(inbox_from(&events_checked(store)?, agent_id))
}

/// `inbox` over an already-parsed log (regression team cache): the
/// panel derives every tab from one parse, not one parse per tab
/// per frame. Same semantics, cloned rows only.
pub fn inbox_from(all: &[Event], agent_id: &str) -> Vec<Event> {
    let agent_id = agent_id.trim();
    let acked: std::collections::HashSet<u128> = all
        .iter()
        .filter(|e| e.kind == "ack" && e.from == agent_id)
        .filter_map(|e| e.text.parse().ok())
        .collect();
    all.iter()
        .filter(|e| e.kind == "deliver" && e.to == agent_id && !acked.contains(&e.id))
        .cloned()
        .collect()
}

pub fn ack(store: &Store, agent_id: &str, event_id: u128) -> std::io::Result<()> {
    let agent_id = agent_id.trim();
    // Ack only a real delivery to this agent: a fake ack for a
    // future id would hide that delivery when it arrives. Check and
    // append under one lock; a repeat ack is a no-op success, so
    // concurrent/retried acks never spam duplicate ack events.
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    let all = events_checked(store)?;
    if !all.iter().any(|e| e.kind == "deliver" && e.id == event_id && e.to == agent_id) {
        return Err(invalid("no such delivery for this agent"));
    }
    if all.iter().any(|e| e.kind == "ack" && e.from == agent_id
        && e.text.parse::<u128>().ok() == Some(event_id)) {
        return Ok(());
    }
    append_new_locked(store, "ack", agent_id, "", &event_id.to_string(), 0).map(|_| ())
}

/// Post to a named channel every agent can read.
pub fn channel_post(
    store: &Store,
    from: &str,
    channel: &str,
    text: &str,
) -> std::io::Result<Event> {
    channel_post_waking(store, from, channel, text).map(|(ev, _)| ev)
}

/// Channel post + wake (regression): the post and one mailbox
/// delivery per other agent land under one lock, so members wake
/// through the normal wake poller (claims, 24h freshness, dead
/// after 5, background permissions all apply). Sender excluded by
/// id or name; a non-agent sender (owner/api) wakes everyone.
/// Deliveries carry the reserved `channel:<name>` sender, which
/// deliver() refuses to forge.
pub fn channel_post_waking(
    store: &Store,
    from: &str,
    channel: &str,
    text: &str,
) -> std::io::Result<(Event, Vec<Event>)> {
    need(from, "sender")?; need(channel, "channel")?; need(text, "message")?;
    // Owner may post (GUI/CLI); internal wake/routine/channel
    // senders may not be forged. Fan-out copies text per agent,
    // so channel text caps far below the 1MB mail cap.
    let f = from.trim().to_lowercase();
    if f == "wake" || f == "routine" || f.starts_with("routine:")
        || f.starts_with("channel:") {
        return Err(invalid("sender name is reserved"));
    }
    if text.len() > 65_536 { return Err(invalid("channel message is over 64KB")); }
    // Name/from caps (regression addendum): the channel name is
    // copied twice per recipient; a 900KB name via API wrote
    // ~18MB to the log in one post.
    let ch = channel.trim();
    if ch.len() > 64 || !ch.bytes().all(|b| b.is_ascii_alphanumeric()
        || matches!(b, b'-' | b'_' | b'.')) {
        return Err(invalid("channel name must be 1-64 chars of [A-Za-z0-9._-]"));
    }
    if from.trim().len() > 128 {
        return Err(invalid("sender name is over 128 chars"));
    }
    let from = from.trim();
    let channel = channel.trim();
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    // Recipients resolved under the lock (regression): an agent
    // created/deleted between roster read and append used to be
    // missed or woken after deletion.
    // Damaged roster is an error, never "wake nobody" (regression
    // audit): a silent empty fan-out plus the cooldown would
    // strand the post even after the roster is fixed.
    let recipients: Vec<String> = store.agents_checked()?.into_iter()
        .filter(|a| a.id != from && !a.name.eq_ignore_ascii_case(from))
        .map(|a| a.id).collect();
    // Total fan-out byte cap (regression): 64KB x unbounded agents
    // was an unbounded single write to the event log.
    if text.len().saturating_mul(recipients.len().max(1)) > 4_194_304 {
        return Err(invalid(
            "channel post would fan out over 4MB total; shorten it or use direct mail"));
    }
    // Cooldown: identical post to the same channel inside 10 min
    // is refused, so a wake loop cannot fan out N turns per lap.
    let now = now_ms();
    let all = events_checked(store)?;
    if let Some(post) = all.iter().rev().find(|e| e.kind == "channel" && e.to == channel
        && e.text == text && now < e.ts_ms.saturating_add(600_000)) {
        // Repair path (regression audit): a torn batch write can
        // leave the post + only some deliveries durable. An
        // identical retry inside the cooldown completes the
        // missing fan-out instead of being refused; a complete
        // fan-out is still refused (wake-loop guard).
        let body = format!("[channel #{channel} from {from}] {text}");
        let sender = format!("channel:{channel}");
        let have: Vec<&str> = all.iter()
            .filter(|e| e.kind == "deliver" && e.from == sender
                && e.text == body && e.ts_ms >= post.ts_ms)
            .map(|e| e.to.as_str()).collect();
        let missing: Vec<&String> = recipients.iter()
            .filter(|r| !have.contains(&r.as_str())).collect();
        if missing.is_empty() {
            return Err(invalid("same channel post inside 10 minutes; refused to stop a wake loop"));
        }
        let items: Vec<(&str, &str, &str, &str, u64)> = missing.iter()
            .map(|to| ("deliver", sender.as_str(), to.as_str(), body.as_str(), 0))
            .collect();
        let deliveries = append_batch_locked(store, &items)?;
        return Ok((post.clone(), deliveries));
    }
    // Post + fan-out as one batch write + sync. Not a crash
    // transaction (a torn write can land a prefix), so the
    // cooldown retry above repairs a half-woken channel.
    let body = format!("[channel #{channel} from {from}] {text}");
    let sender = format!("channel:{channel}");
    let mut items: Vec<(&str, &str, &str, &str, u64)> =
        vec![("channel", from, channel, text, 0)];
    for to in &recipients {
        items.push(("deliver", &sender, to, &body, 0));
    }
    let mut evs = append_batch_locked(store, &items)?.into_iter();
    let post = evs.next().unwrap();
    Ok((post, evs.collect()))
}

/// Delivery status for the team API (regression): queued, waking
/// (claimed in the last 10 min), acked, or dead (5 failed wakes,
/// stays unread for a person).
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveryStatus {
    pub id: u128,
    pub from: String,
    pub to: String,
    pub state: String,
    pub claims: usize,
    pub ts_ms: u128,
}

pub fn delivery_status(store: &Store, id: u128) -> Option<DeliveryStatus> {
    delivery_status_at(store, id, now_ms())
}

pub fn delivery_status_at(store: &Store, id: u128, now: u128) -> Option<DeliveryStatus> {
    let all = events(store);
    status_from(&all, id, now)
}

/// Checked delivery status (regression): a damaged ack/claim
/// line must not roll status back to queued and invite a
/// duplicate resend, and a damaged deliver line is a 500,
/// never a false 404.
pub fn delivery_status_checked(store: &Store, id: u128)
    -> std::io::Result<Option<DeliveryStatus>> {
    Ok(status_from(&events_checked(store)?, id, now_ms()))
}

/// One-pass satellite index over a parsed log (regression).
/// Claim paths used to rescan the whole log per routine /
/// per delivery (acked, claims, latest routine delivery),
/// so a poll over R routines and N events was O(R*N) under
/// events.lock, stalling every other writer. Building this
/// once is O(N); every lookup after is O(1), and iterating
/// a routine's own deliveries is bounded by those
/// deliveries, not the log. Semantics are unchanged: ack
/// counts only from the recipient, claim recency is any
/// claim with now < ts+10min (equivalently the max ts).
struct EventIndex {
    /// (ack.from, delivery id) -> newest ack ts.
    ack_max: std::collections::HashMap<(String, u128), u128>,
    /// delivery id -> (claim count, newest claim ts).
    claims: std::collections::HashMap<u128, (usize, u128)>,
    run_done: std::collections::HashSet<u128>,
    run_failed: std::collections::HashSet<u128>,
    /// (routine id, recipient) -> indices of its deliveries.
    routine_deliveries:
        std::collections::HashMap<(u128, String), Vec<usize>>,
    /// First deliver event index per id.
    deliver_by_id: std::collections::HashMap<u128, usize>,
}

impl EventIndex {
    fn build(all: &[Event]) -> Self {
        let mut ix = EventIndex {
            ack_max: Default::default(),
            claims: Default::default(),
            run_done: Default::default(),
            run_failed: Default::default(),
            routine_deliveries: Default::default(),
            deliver_by_id: Default::default(),
        };
        for (i, e) in all.iter().enumerate() {
            match e.kind.as_str() {
                "ack" => {
                    if let Ok(id) = e.text.parse::<u128>() {
                        let slot = ix.ack_max
                            .entry((e.from.clone(), id)).or_insert(0);
                        *slot = (*slot).max(e.ts_ms);
                    }
                }
                "wake_claim" => {
                    if let Ok(id) = e.text.parse::<u128>() {
                        let slot = ix.claims.entry(id).or_insert((0, 0));
                        slot.0 += 1;
                        slot.1 = slot.1.max(e.ts_ms);
                    }
                }
                "run_done" => {
                    if let Ok(id) = e.text.parse() { ix.run_done.insert(id); }
                }
                "run_failed" => {
                    if let Ok(id) = e.text.parse() { ix.run_failed.insert(id); }
                }
                "deliver" => {
                    ix.deliver_by_id.entry(e.id).or_insert(i);
                    if let Some(rid) = e.from.strip_prefix("routine:")
                        .and_then(|v| v.parse::<u128>().ok()
                            .filter(|rid| v == rid.to_string())) {
                        ix.routine_deliveries
                            .entry((rid, e.to.clone())).or_default().push(i);
                    }
                }
                _ => {}
            }
        }
        ix
    }
    fn acked(&self, ev: &Event) -> bool {
        self.ack_max.contains_key(&(ev.to.clone(), ev.id))
    }
    fn claim_stats(&self, id: u128, now: u128) -> (usize, bool) {
        match self.claims.get(&id) {
            Some(&(n, newest)) => (n, now < newest.saturating_add(600_000)),
            None => (0, false),
        }
    }
}

/// Status from an already-parsed log (regression): deliveries_for
/// used to re-read + re-parse the whole log once per delivery.
fn status_from(all: &[Event], id: u128, now: u128) -> Option<DeliveryStatus> {
    let ix = EventIndex::build(all);
    let ev = &all[*ix.deliver_by_id.get(&id)?];
    let (nclaims, recent) = ix.claim_stats(id, now);
    let done = ix.acked(ev) || ix.run_done.contains(&id);
    let state = if done { "acked" }
        else if nclaims >= 5 { "dead" }
        else if recent { "waking" }
        else if ix.run_failed.contains(&id) { "failed" }
        else if now.saturating_sub(ev.ts_ms) >= 86_400_000 { "expired" }
        else { "queued" };
    Some(DeliveryStatus {
        id, from: ev.from.clone(), to: ev.to.clone(),
        state: state.into(), claims: nclaims, ts_ms: ev.ts_ms,
    })
}

/// Latest deliveries to one agent, newest first, capped.
/// One pass builds the satellite index (regression audit): the
/// per-id status scan was cap x log on every API poll.
pub fn deliveries_for(store: &Store, agent_id: &str, cap: usize) -> Vec<DeliveryStatus> {
    deliveries_for_from(&events(store), agent_id, cap)
}

pub fn deliveries_for_checked(store: &Store, agent_id: &str, cap: usize)
    -> std::io::Result<Vec<DeliveryStatus>> {
    Ok(deliveries_for_from(&events_checked(store)?, agent_id, cap))
}

fn deliveries_for_from(all: &[Event], agent_id: &str, cap: usize) -> Vec<DeliveryStatus> {
    let now = now_ms();
    let agent_id = agent_id.trim();
    let ix = EventIndex::build(all);
    all.iter().rev()
        .filter(|e| e.kind == "deliver" && e.to == agent_id)
        .take(cap)
        .map(|ev| {
            let (nclaims, recent) = ix.claim_stats(ev.id, now);
            let state = if ix.acked(ev) || ix.run_done.contains(&ev.id) { "acked" }
                else if nclaims >= 5 { "dead" }
                else if recent { "waking" }
                else if ix.run_failed.contains(&ev.id) { "failed" }
                else if now.saturating_sub(ev.ts_ms) >= 86_400_000 { "expired" }
                else { "queued" };
            DeliveryStatus {
                id: ev.id, from: ev.from.clone(), to: ev.to.clone(),
                state: state.into(), claims: nclaims, ts_ms: ev.ts_ms,
            }
        }).collect()
}

pub fn channel_read(store: &Store, channel: &str) -> Vec<Event> {
    channel_read_from(&events(store), channel)
}

pub fn channel_read_checked(store: &Store, channel: &str) -> std::io::Result<Vec<Event>> {
    Ok(channel_read_from(&events_checked(store)?, channel))
}

pub fn channel_read_from(all: &[Event], channel: &str) -> Vec<Event> {
    let channel = channel.trim();
    all.iter()
        .filter(|e| e.kind == "channel" && e.to == channel)
        .cloned()
        .collect()
}

/// A routine: run `text` for `agent_id` every N minutes. Scheduling is
/// due-check based; the app loop calls `due_routines` and fires turns.
pub fn routine_create(
    store: &Store,
    agent_id: &str,
    text: &str,
    every_minutes: u64,
) -> std::io::Result<Event> {
    need(agent_id, "agent")?; need(text, "routine text")?;
    // Caps (regression audit): text is re-copied into a deliver
    // event on every fire, so unbounded text bloats the log
    // forever.
    if agent_id.trim().len() > 200 {
        return Err(invalid("routine agent is over 200 characters"));
    }
    if text.len() > 100_000 {
        return Err(invalid("routine text is over 100KB"));
    }
    if !(1..=100_080).contains(&every_minutes) {
        return Err(invalid("routine interval must be 1..=100080 minutes"));
    }
    // Live-count cap under the events lock (regression): claim
    // scans every live routine each poll, and each fire copies
    // the text into a delivery, so unbounded creation was an
    // unbounded poll + log-growth lever.
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    let all = events_checked(store)?;
    if routines_from(&all).len() >= 256 {
        return Err(invalid("at most 256 live routines; delete one first"));
    }
    append_new_locked(store, "routine", "owner", agent_id.trim(), text, every_minutes)
}

/// Stop a routine forever (event-sourced delete; replay hides it).
pub fn routine_delete(store: &Store, routine_id: u128) -> std::io::Result<()> {
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    // Checked replay (regression): the lossy display reader would
    // hide a damaged routine_delete line and report this
    // routine live; enforcement never decides from that.
    let all = events_checked(store)?;
    if !routines_from(&all).iter().any(|r| r.id == routine_id) {
        return Err(invalid("no such routine"));
    }
    append_new_locked(store, "routine_delete", "owner", &routine_id.to_string(), "", 0).map(|_| ())
}

/// Tombstone every live routine addressed to a deleted agent
/// (regression), by id or by its name at delete time, so the
/// orphan never fires again. Called by delete_agent after the
/// roster save; events.lock only, no roster lock held.
pub fn delete_routines_for_agent(store: &Store, agent_id: &str,
                                 agent_name: &str) -> std::io::Result<usize> {
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    let all = events_checked(store)?;
    // Ids from the snapshot (regression audit): append_new_locked
    // reparsed the whole log per routine under this lock.
    let mut next = all.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    let mut n = 0;
    for r in routines_from(&all) {
        if r.to == agent_id || (!agent_name.is_empty() && r.to == agent_name) {
            append_locked(store, &Event {
                id: next, kind: "routine_delete".into(),
                from: "owner".into(), to: r.id.to_string(),
                text: String::new(), ts_ms: now_ms(), every_minutes: 0,
            })?;
            next += 1;
            n += 1;
        }
    }
    Ok(n)
}

pub fn routines(store: &Store) -> Vec<Event> {
    routines_from(&events(store))
}

pub fn routines_checked(store: &Store) -> std::io::Result<Vec<Event>> {
    Ok(routines_from(&events_checked(store)?))
}

pub fn routines_from(all: &[Event]) -> Vec<Event> {
    let deleted: std::collections::HashSet<u128> = all.iter()
        .filter(|e| e.kind == "routine_delete")
        .filter_map(|e| e.to.parse().ok()).collect();
    all.iter()
        .filter(|e| e.kind == "routine" && !deleted.contains(&e.id))
        .cloned()
        .collect()
}

/// Routines whose interval has elapsed since creation or last fire.
/// Firing records a `deliver` from "routine" so the agent sees it in
/// its inbox and the next due time moves forward.
pub fn due_routines(store: &Store, now: u128) -> Vec<Event> {
    due_routines_from(&events(store), now)
}

/// Due set over an already-parsed log. claim_due passes the
/// checked snapshot it claimed retries from (regression): the old
/// code re-read through the lossy display reader for the fresh
/// half, so a damaged delete/ack line could resurrect a
/// routine the checked half had just refused to retry.
pub fn due_routines_from(all: &[Event], now: u128) -> Vec<Event> {
    // Index once (regression): per routine this used to scan
    // the log four times (deliveries, last fire, last ack,
    // latest + its ack), O(routines * events) per poll.
    let ix = EventIndex::build(all);
    due_routines_indexed(all, &ix, now)
}

fn due_routines_indexed(all: &[Event], ix: &EventIndex, now: u128)
    -> Vec<Event> {
    routines_from(all)
        .into_iter()
        .filter(|r| (1..=100_080).contains(&r.every_minutes))
        .filter(|r| {
            let empty: &[usize] = &[];
            let idxs = ix.routine_deliveries
                .get(&(r.id, r.to.clone())).map(|v| &v[..]).unwrap_or(empty);
            // Anchor on the later of last fire and last ack
            // (regression): a failed fire retried successfully
            // 40 minutes later must not make the next interval
            // due 40 minutes early.
            let last_fire = idxs.iter().map(|&i| all[i].ts_ms).max();
            let last_ack = idxs.iter()
                .filter_map(|&i| ix.ack_max.get(&(r.to.clone(), all[i].id)))
                .copied().max();
            // Poison guard (regression): a short-interval routine
            // whose latest delivery is still unacked must not
            // fresh-fire every interval, bypassing the retry
            // backoff and piling up unread deliveries forever.
            // Fresh fire resumes after ack, or after the 24 h
            // retry window expires.
            let latest = idxs.iter().map(|&i| &all[i])
                .max_by_key(|e| (e.ts_ms, e.id));
            if let Some(latest) = latest {
                if !ix.acked(latest)
                    && now.saturating_sub(latest.ts_ms) < 86_400_000 {
                    return false;
                }
            }
            let last = [last_fire, last_ack].into_iter().flatten().max()
                .unwrap_or(r.ts_ms);
            now >= last.saturating_add((r.every_minutes as u128) * 60_000)
        })
        .collect()
}

pub fn fire_routine(store: &Store, routine: &Event) -> std::io::Result<Event> {
    // A stale due-list must not fire a routine the owner just
    // deleted: re-check existence under the same lock as the append,
    // and fire the stored definition, not the caller's copy.
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    let all = events_checked(store)?;
    let live = routines_from(&all).into_iter().find(|r| r.id == routine.id)
        .ok_or_else(|| invalid("no such routine (deleted?)"))?;
    append_new_locked(store, "deliver", &format!("routine:{}", live.id), &live.to, &live.text, 0)
}

/// Claim every due routine atomically: due-check + delivery append
/// under one cross-process lock, so GUI timer and CLI/API in another
/// process cannot fire the same interval twice.
///
/// Failed fires retry (regression): the latest delivery of a live
/// routine that was never acked (turn failed, agent busy, crash
/// mid-turn) is re-run after 10 minutes, at most 4 retries
/// (5 attempts total, claim events space them like mailbox
/// wake), and only while fresh (<24 h) so a stale instruction
/// never executes days later. Before this, a failed routine
/// waited the whole interval -- a daily routine that hit a
/// busy agent simply never ran that day, and the unacked
/// delivery piled up unread forever. A routine claimed for
/// retry is not also fired fresh in the same pass.
fn busy_cached(
    store: &Store,
    to: &str,
    resolve_cache: &mut std::collections::HashMap<String, Option<String>>,
    busy_cache: &mut std::collections::HashMap<String, bool>,
) -> bool {
    if let Some(v) = busy_cache.get(to) { return *v; }
    let id = resolve_cache.get(to).cloned().flatten()
        .unwrap_or_else(|| to.to_string());
    let v = FileLock::is_locked(&store.agent_dir(&id).join("turn.lock"));
    busy_cache.insert(to.to_string(), v);
    v
}

fn claim_due(store: &Store, now: u128) -> Vec<(Event, Event)> {
    claim_due_cap(store, now, 4, &Default::default())
}

fn claim_due_cap(store: &Store, now: u128, cap: usize,
                 exclude: &std::collections::HashSet<u128>)
    -> Vec<(Event, Event)> {
    let Ok(_lock) = FileLock::acquire(&store.root.join("events.lock")) else { return Vec::new() };
    // One checked snapshot decides retries AND fresh fires
    // (regression), and the whole pass claims at most 4 routines:
    // retries were capped but fresh fires were not, so 100 due
    // routines claimed 100 deliveries and ran 100 turns in one
    // poll, starving the GUI/background loop for hours. The
    // rest stay due for the next poll, oldest first as stored.
    let Ok(all) = events_checked(store) else { return Vec::new() };
    // Orphan cleanup (regression): a routine whose agent was
    // deleted fired, failed resolve, and retried forever,
    // eating the 4-per-pass quota. With a non-empty roster
    // (empty = mock/legacy stores in tests, no verdict), a
    // target matching no agent id or unique name is
    // tombstoned once instead of fired. Damaged roster:
    // fail closed, claim nothing.
    let roster = match store.agents_checked() {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    // Resolve/busy cached per target (regression): roster scan
    // + a turn.lock probe per routine per pass, repeated in
    // the retry and fresh halves.
    let mut resolve_cache: std::collections::HashMap<String, Option<String>> =
        Default::default();
    let resolve = |to: &str,
                       cache: &mut std::collections::HashMap<String, Option<String>>|
        -> Option<String> {
        if let Some(v) = cache.get(to) { return v.clone(); }
        let v = if roster.iter().any(|a| a.id == to) {
            Some(to.to_string())
        } else {
            let mut names = roster.iter().filter(|a| a.name == to);
            match (names.next(), names.next()) {
                (Some(a), None) => Some(a.id.clone()),
                _ => None,
            }
        };
        cache.insert(to.to_string(), v.clone());
        v
    };
    let mut next = all.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    let mut live_routines: Vec<Event> = Vec::new();
    for r in routines_from(&all) {
        if !roster.is_empty() && resolve(&r.to, &mut resolve_cache).is_none() {
            let ev = Event {
                id: next, kind: "routine_delete".into(),
                from: "owner".into(), to: r.id.to_string(),
                text: String::new(), ts_ms: now, every_minutes: 0,
            };
            next += 1;
            let _ = append_locked(store, &ev);
        } else {
            live_routines.push(r);
        }
    }
    // Busy probe (regression): claiming a routine for an agent
    // mid-interactive-turn burned its retry quota on a
    // lock-wait failure. Same-agent batch claims stay: the
    // runner is serial, so the lock is free by the next turn.
    let mut busy_cache: std::collections::HashMap<String, bool> =
        Default::default();
    let ix = EventIndex::build(&all);
    let mut out: Vec<(Event, Event)> = Vec::new();
    for r in &live_routines {
        if out.len() >= cap { break; }
        if exclude.contains(&r.id) { continue; }
        if busy_cached(store, &r.to, &mut resolve_cache, &mut busy_cache) {
            continue;
        }
        let Some(latest) = ix.routine_deliveries
            .get(&(r.id, r.to.clone()))
            .and_then(|idxs| idxs.iter().map(|&i| &all[i])
                .max_by_key(|e| (e.ts_ms, e.id)))
        else { continue };
        if ix.acked(latest)
            || now < latest.ts_ms.saturating_add(600_000)
            || now.saturating_sub(latest.ts_ms) >= 86_400_000
        {
            continue;
        }
        let (nclaims, recent_claim) = ix.claim_stats(latest.id, now);
        if nclaims >= 4 || recent_claim {
            continue;
        }
        let claim = Event {
            id: next, kind: "wake_claim".into(),
            from: "wake".into(), to: r.to.clone(),
            text: latest.id.to_string(), ts_ms: now,
            every_minutes: 0,
        };
        next += 1;
        if append_locked(store, &claim).is_ok() {
            out.push((r.clone(), latest.clone()));
        }
    }
    let claimed: std::collections::HashSet<u128> =
        out.iter().map(|(r, _)| r.id).collect();
    if out.len() >= cap { return out; }
    let live_ids: std::collections::HashSet<u128> =
        live_routines.iter().map(|x| x.id).collect();
    for r in due_routines_indexed(&all, &ix, now) {
        if out.len() >= cap { break; }
        if claimed.contains(&r.id) || exclude.contains(&r.id) { continue; }
        if !live_ids.contains(&r.id) { continue; }
        if busy_cached(store, &r.to, &mut resolve_cache, &mut busy_cache) {
            continue;
        }
        let ev = Event {
            id: next,
            kind: "deliver".into(),
            from: format!("routine:{}", r.id),
            to: r.to.clone(),
            text: r.text.clone(),
            ts_ms: now_ms(),
            every_minutes: 0,
        };
        next += 1;
        if append_locked(store, &ev).is_ok() {
            out.push((r, ev));
        }
    }
    out
}

/// Ack many deliveries in one lock + one parse (regression
/// audit): ack() per old delivery reparsed the log twice
/// each. Only real unacked deliveries to this agent are
/// acked; ids already acked are skipped, like ack().
fn ack_many(store: &Store, agent_id: &str, ids: &[u128])
    -> std::io::Result<()> {
    if ids.is_empty() { return Ok(()); }
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    let all = events_checked(store)?;
    let ix = EventIndex::build(&all);
    let mut next = all.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    for &id in ids {
        let Some(&i) = ix.deliver_by_id.get(&id) else { continue };
        let ev = &all[i];
        if ev.to != agent_id || ix.acked(ev) { continue; }
        append_locked(store, &Event {
            id: next, kind: "ack".into(), from: agent_id.into(),
            to: String::new(), text: id.to_string(),
            ts_ms: now_ms(), every_minutes: 0,
        })?;
        next += 1;
    }
    Ok(())
}

/// Fire due routines AND run each as a turn on its target agent.
/// `runner(agent_id, prompt)` is the turn executor (mock in tests,
/// run_turn in the GUI). Claiming is atomic across processes; turns
/// run after the lock is released. A routine whose agent is missing
/// still delivers to the inbox so nothing is silently lost.
pub fn run_due_routines(
    store: &Store,
    now: u128,
    runner: &mut dyn FnMut(&str, &str) -> Result<String, String>,
) -> Vec<(Event, Result<String, String>)> {
    // Claim one, run one (regression audit): a batch claim's
    // 10-minute lease expired before the 4th serial turn
    // started, so another poller could claim the same
    // delivery mid-run. Retry-first each iteration, cap 4.
    let mut out = Vec::new();
    // One run per routine per pass: ack anchors the next
    // interval at the real clock, so a simulated/future
    // `now` would otherwise refire the same routine.
    let mut ran: std::collections::HashSet<u128> = Default::default();
    for _ in 0..4 {
        let now_i = now.max(now_ms());
        let Some((r, ev)) =
            claim_due_cap(store, now_i, 1, &ran).into_iter().next()
        else { break };
        ran.insert(r.id);
        out.push({
            // Delivery id in the prompt (regression): a retry after
            // a turn that acted then failed must not repeat its
            // side effects, same rule as mailbox wake.
            let prompt = format!(
                "[routine delivery #{}] {}\n\nDo not repeat side effects for this delivery id.",
                ev.id, r.text);
            // Liveness recheck (regression): claiming a batch
            // releases the lock, then turns run one by one. A
            // routine deleted (or a log damaged) while an
            // earlier claimed turn ran must not execute from
            // the stale claim.
            let mut res = match events_checked(store) {
                Err(e) => Err(format!(
                    "Routine not run: event log is damaged ({e}).")),
                Ok(all) if !routines_from(&all).iter().any(|x| x.id == r.id) =>
                    Err("Routine not run: it was deleted after it was claimed.".into()),
                Ok(_) => runner(&r.to, &prompt),
            };
            // User-stopped (regression): ack, never retry a turn
            // the person explicitly stopped. Watchdog/other
            // failures keep the capped retry.
            if res.as_ref().err()
                .map(|e| e.starts_with(crate::turn::STOPPED_BY_USER))
                .unwrap_or(false) {
                if let Err(e) = ack(store, &r.to, ev.id) {
                    res = Err(format!(
                        "{} (ack failed: {e}; this stopped routine may run again)",
                        res.unwrap_err()));
                }
            }
            if res.is_ok() {
                // Routine delivery is consumed by its turn; do
                // not pile up unread routine mail in the inbox.
                // Ack failure is reported, not swallowed: the
                // delivery stays unread and may run again.
                if let Err(e) = ack(store, &r.to, ev.id) {
                    res = Err(format!("Routine ran but its delivery could not be acked ({e}); it may run again."));
                } else {
                    // Older failed deliveries of this routine are
                    // superseded by this success (regression):
                    // ack them so short-interval routines cannot
                    // pile up unread failures forever.
                    if let Ok(all) = events_checked(store) {
                        let ix = EventIndex::build(&all);
                        let olds: Vec<u128> = ix.routine_deliveries
                            .get(&(r.id, r.to.clone()))
                            .map(|idxs| idxs.iter().map(|&i| &all[i])
                                .filter(|e| e.id != ev.id && !ix.acked(e))
                                .map(|e| e.id).collect())
                            .unwrap_or_default();
                        let _ = ack_many(store, &r.to, &olds);
                    }
                }
            }
            (ev, res)
        });
    }
    out
}

/// Wake recipients with unread mail (regression): each unread
/// delivery (routine deliveries excluded, routines run their own
/// turn) is claimed atomically, run as a turn on the recipient,
/// and acked only after the turn succeeds. A failed wake stays
/// unread but is not retried for 10 minutes (claim event), so a
/// broken harness cannot spin the GUI poller; a crash mid-wake
/// also retries after that window instead of losing the mail.
/// At most 4 wakes per call. Returns (delivery, turn result).
pub fn wake_recipients(
    store: &Store,
    runner: &mut dyn FnMut(&str, &str) -> Result<String, String>,
) -> Vec<(Event, Result<String, String>)> {
    wake_recipients_at(store, now_ms(), runner)
}

pub fn wake_recipients_at(
    store: &Store,
    now: u128,
    runner: &mut dyn FnMut(&str, &str) -> Result<String, String>,
) -> Vec<(Event, Result<String, String>)> {
    let mut out = Vec::new();
    for _ in 0..4 {
        // Claim exactly one delivery right before running it, so
        // a long turn cannot expire claims stamped for later mail.
        // Stamp from the live clock each iteration (regression
        // audit): reusing the caller's `now` after a >10 min
        // first turn stamped later claims already expired, and
        // another poller could claim the same mail mid-run.
        // max() keeps _at tests with a future `now` deterministic.
        let now = now.max(now_ms());
        let claimed: Option<Event> = {
            let Ok(_lock) = FileLock::acquire(&store.root.join("events.lock")) else {
                break;
            };
            let Ok(all) = events_checked(store) else { break };
            // Index once per claim (regression): ack/claim checks
            // per candidate delivery rescanned the whole log,
            // O(deliveries * events) under events.lock. Ack
            // still counts only from the recipient itself.
            let ix = EventIndex::build(&all);
            // Fresh mail only (<24h): old unread backlog must not
            // execute as stale instructions on upgrade. Dead
            // after 5 failed wakes so poison mail cannot block
            // newer mail forever (it stays unread for a person).
            // Busy recipient (regression): claiming mail for an
            // agent mid-turn burned one of its 5 wake retries
            // on a lock-wait failure. Skip without claiming;
            // the next poll picks it up when the turn ends.
            let mut busy_cache: std::collections::HashMap<String, bool> =
                Default::default();
            let pick = all.iter()
                .find(|e| {
                    if e.kind != "deliver" || e.from.starts_with("routine:")
                        || e.from == e.to || ix.acked(e)
                        || e.ts_ms > now + 300_000
                        || now.saturating_sub(e.ts_ms) >= 86_400_000 {
                        return false;
                    }
                    let (nclaims, recent) = ix.claim_stats(e.id, now);
                    if recent || nclaims >= 5 { return false; }
                    // Busy probe cached per recipient: one
                    // turn.lock stat per agent, not per mail.
                    !*busy_cache.entry(e.to.clone()).or_insert_with(||
                        FileLock::is_locked(
                            &store.agent_dir(&e.to).join("turn.lock")))
                })
                .cloned();
            match pick {
                Some(ev) => {
                    // Id from the snapshot in hand (regression
                    // audit): next_id reparsed the whole log
                    // under this lock.
                    let claim_id = all.iter().map(|e| e.id)
                        .max().unwrap_or(0) + 1;
                    let claim = Event {
                        id: claim_id, kind: "wake_claim".into(),
                        from: "wake".into(), to: ev.to.clone(),
                        text: ev.id.to_string(), ts_ms: now, every_minutes: 0,
                    };
                    if append_locked(store, &claim).is_ok() { Some(ev) } else { None }
                }
                None => None,
            }
        };
        let Some(ev) = claimed else { break };
        let channel_note = if ev.from.starts_with("channel:") {
            " This came from a channel post: do not post back to the channel unless the post asks you to, or agents will wake each other in a loop."
        } else { "" };
        let prompt = format!(
            "[mailbox delivery #{}] Message from {}:\n{}\n\nAct on it now. Reply through the mailbox only if the sender needs an answer. Do not repeat side effects for this delivery id.{channel_note}",
            ev.id, ev.from, ev.text);
        let mut res = runner(&ev.to, &prompt);
        // Exact outcome event for delivery status (audit reg):
        // claim alone cannot tell running from failed-waiting.
        let user_stopped = res.as_ref().err()
            .map(|e| e.starts_with(crate::turn::STOPPED_BY_USER))
            .unwrap_or(false);
        // Ack before the outcome event (regression audit):
        // run_done while unacked mail will wake again is a
        // false status.
        let mut ack_err = None;
        if res.is_ok() || user_stopped {
            if let Err(e) = ack(store, &ev.to, ev.id) { ack_err = Some(e); }
        }
        let _ = append_new(store,
            if (res.is_ok() || user_stopped) && ack_err.is_none() {
                "run_done"
            } else { "run_failed" },
            "wake", &ev.to, &ev.id.to_string(), 0);
        if let Some(e) = ack_err {
            res = Err(if user_stopped {
                format!("{} (ack failed: {e}; this stopped wake may run again)",
                    res.unwrap_err())
            } else {
                format!("Wake turn ran but the mail could not be acked ({e}); it may wake again. Do not repeat side effects for delivery #{}.", ev.id)
            });
        }
        out.push((ev, res));
    }
    out
}

/// Auto-fire: deliver every due routine once, atomically claimed.
pub fn fire_due_routines(store: &Store, now: u128) -> Vec<Event> {
    claim_due(store, now).into_iter().map(|(_, ev)| ev).collect()
}

// ---------- workflows (nodes run in order, edges = sequence) ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowStep {
    pub agent: String,
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Workflow {
    pub id: u128,
    pub name: String,
    pub steps: Vec<WorkflowStep>,
}

/// Create a workflow: ordered steps, each step is one agent turn.
/// Stored as an event (kind=workflow, to=name, text=JSON steps), so
/// versions are just newer events with the same name; latest wins.
pub fn workflow_create(store: &Store, name: &str, steps: Vec<WorkflowStep>) -> std::io::Result<Event> {
    need(name, "workflow name")?;
    // Name lands in every run/step event and the lock filename:
    // an over-long name created fine but could never run, and
    // the failure was misreported as "already running".
    if name.trim().len() > 100 {
        return Err(invalid("workflow name is over 100 characters"));
    }
    if steps.is_empty() || steps.len() > 32 {
        return Err(invalid("workflow needs 1..=32 steps"));
    }
    let steps: Vec<WorkflowStep> = steps.into_iter()
        .map(|st| WorkflowStep { agent: st.agent.trim().to_string(), prompt: st.prompt })
        .collect();
    for st in &steps {
        need(&st.agent, "step agent")?;
        if st.agent.len() > 200 {
            return Err(invalid("step agent is over 200 characters"));
        }
        need(&st.prompt, "step prompt")?;
        if st.prompt.len() > 100_000 { return Err(invalid("step prompt is over 100KB")); }
    }
    let text = serde_json::to_string(&steps)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    append_new(store, "workflow", "owner", name.trim(), &text, 0)
}

pub fn workflows(store: &Store) -> Vec<Workflow> {
    workflows_from(&events(store))
}

pub fn workflows_checked(store: &Store) -> std::io::Result<Vec<Workflow>> {
    Ok(workflows_from(&events_checked(store)?))
}

pub fn workflows_from(all: &[Event]) -> Vec<Workflow> {
    let mut out: Vec<Workflow> = Vec::new();
    for e in all.iter() {
        if e.kind == "workflow_delete" {
            out.retain(|w: &Workflow| w.name != e.to);
            continue;
        }
        if e.kind != "workflow" { continue; }
        let steps: Vec<WorkflowStep> = serde_json::from_str(&e.text).unwrap_or_default();
        let wf = Workflow { id: e.id, name: e.to.clone(), steps };
        if let Some(slot) = out.iter_mut().find(|w| w.name == wf.name) {
            *slot = wf;
        } else {
            out.push(wf);
        }
    }
    out
}

pub fn workflow_delete(store: &Store, name: &str) -> std::io::Result<()> {
    let name = name.trim();
    let _lock = FileLock::acquire(&store.root.join("events.lock"))?;
    let all = events_checked(store)?;
    if !workflows_from(&all).iter().any(|w| w.name == name) {
        return Err(invalid("no such workflow"));
    }
    append_new_locked(store, "workflow_delete", "owner", name, "", 0).map(|_| ())
}

pub fn workflow_runs(store: &Store, name: &str) -> Vec<Event> {
    workflow_runs_from(&events(store), name)
}

pub fn workflow_runs_from(all: &[Event], name: &str) -> Vec<Event> {
    let name = name.trim();
    all.iter()
        .filter(|e| (e.kind == "workflow_run" || e.kind == "workflow_step") && e.to == name)
        .cloned()
        .collect()
}

/// Run a workflow: steps in order, each step's output is appended to
/// the next step's prompt. Stops at the first failed step. Every step
/// and the final run status are recorded as events.
pub fn workflow_run(
    store: &Store,
    name: &str,
    runner: &mut dyn FnMut(&str, &str) -> Result<String, String>,
) -> Result<Vec<(WorkflowStep, Result<String, String>)>, String> {
    let name = name.trim();
    // Existence check first for the plain error (and so a typo
    // never creates a lock file), but this copy is NOT what runs.
    // Checked replay (regression): a damaged workflow_delete
    // line hidden by the lossy display reader resurrects a
    // deleted workflow and runs its steps.
    let exists = events_checked(store)
        .map_err(|e| format!("Workflow not run: event log is damaged ({e})."))?;
    if !workflows_from(&exists).iter().any(|w| w.name == name) {
        return Err(format!("No workflow named '{name}'. Create it first in Team > Workflows."));
    }
    // One run of a workflow at a time across GUI + CLI processes.
    // Hash suffix: sanitize() alone collides ("a/b" vs "a-b" would
    // block each other as "already running").
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in name.bytes() { hash = (hash ^ b as u64).wrapping_mul(0x100000001b3); }
    let lock_path = store.root.join(format!("workflow-{}-{hash:016x}.lock", crate::store::sanitize(name)));
    let _run_lock = FileLock::acquire(&lock_path)
        .map_err(|e| format!("Workflow '{name}' is already running ({e})."))?;
    // Fresh definition (regression): acquiring the lock can wait up
    // to 10 s behind another run; the workflow may have been
    // redefined or deleted in that window. Running the copy read
    // before the wait executed stale steps the owner had already
    // replaced. What runs is the definition as of lock acquired.
    let fresh = events_checked(store)
        .map_err(|e| format!("Workflow not run: event log is damaged ({e})."))?;
    let wf = workflows_from(&fresh)
        .into_iter()
        .find(|w| w.name == name)
        .ok_or_else(|| format!("Workflow '{name}' was deleted before this run started."))?;
    if wf.steps.is_empty() || wf.steps.len() > 32 {
        return Err(format!("Workflow '{name}' needs 1..=32 steps. Add at least one 'agent: prompt' line."));
    }
    let mut results = Vec::new();
    let mut prev = String::new();
    let mut failed = false;
    for step in &wf.steps {
        // Deleted/redefined mid-run stops before the next
        // step (regression), same liveness rule as routines.
        match events_checked(store) {
            Err(e) => return Err(format!(
                "Workflow '{name}' stopped: event log is damaged ({e}).")),
            Ok(all) if !workflows_from(&all).iter()
                .any(|w| w.name == name && w.id == wf.id) => {
                return Err(format!(
                    "Workflow '{name}' was deleted or redefined during the run; stopped before the next step."));
            }
            Ok(_) => {}
        }
        let prompt = if prev.is_empty() {
            step.prompt.clone()
        } else {
format!("{}\n\n[previous step output]\n{}", step.prompt, prev.chars().take(8000).collect::<String>())
        };
        let res = runner(&step.agent, &prompt);
        // Recording is part of the run: if the step event cannot be
        // appended, say so instead of reporting a clean recorded run.
        append_new(store, "workflow_step", &step.agent, name,
            &match &res {
                Ok(out) => format!("ok: {}", out.chars().take(300).collect::<String>()),
                Err(e) => format!("failed: {e}"),
            }, 0)
            .map_err(|e| format!("Workflow '{name}' step ran but could not be recorded: {e}"))?;
        match &res {
            Ok(out) => prev = out.clone(),
            Err(_) => failed = true,
        }
        results.push((step.clone(), res));
        if failed {
            break;
        }
    }
    append_new(store, "workflow_run", "owner", name,
        if failed { "failed" } else { "done" }, 0)
        .map_err(|e| format!("Workflow '{name}' finished but its run status could not be recorded: {e}"))?;
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> Store {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "ins-mail-{}-{}",
            now_ms(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&p);
        Store::open(p).unwrap()
    }

    #[test]
    fn mailbox_deliver_inbox_ack_is_per_agent() {
        let store = tmp_store();
        let ev = deliver(&store, "scout", "hunter", "cek scope dulu").unwrap();
        deliver(&store, "scout", "recon", "lain").unwrap();
        assert_eq!(inbox(&store, "hunter").len(), 1);
        assert_eq!(inbox(&store, "hunter")[0].text, "cek scope dulu");
        ack(&store, "hunter", ev.id).unwrap();
        assert_eq!(inbox(&store, "hunter").len(), 0);
        assert_eq!(inbox(&store, "recon").len(), 1);
    }

    #[test]
    fn channel_posts_and_routine_due_fire() {
        let store = tmp_store();
        channel_post(&store, "scout", "hunt", "target baru").unwrap();
        channel_post(&store, "hunter", "hunt", "siap").unwrap();
        assert_eq!(channel_read(&store, "hunt").len(), 2);
        assert_eq!(channel_read(&store, "lain").len(), 0);

        let r = routine_create(&store, "scout", "cek inbox vendor", 60).unwrap();
        assert!(due_routines(&store, r.ts_ms + 59 * 60_000).is_empty());
        let due = due_routines(&store, r.ts_ms + 61 * 60_000);
        assert_eq!(due.len(), 1);
        fire_routine(&store, &due[0]).unwrap();
        assert!(inbox(&store, "scout")[0].from.starts_with("routine:"));
        // Just fired: not due again at the same instant.
        assert!(due_routines(&store, now_ms()).is_empty());
    }

    #[test]
    fn routine_auto_runs_target_agent_turn() {
        let store = tmp_store();
        let r = routine_create(&store, "scout-1", "cek scope", 60).unwrap();
        let mut ran: Vec<(String, String)> = Vec::new();
        let mut runner = |agent: &str, text: &str| -> Result<String, String> {
            ran.push((agent.to_string(), text.to_string()));
            Ok(format!("mock turn for {agent}: {text}"))
        };
        let out = run_due_routines(&store, r.ts_ms + 61 * 60_000, &mut runner);
        assert_eq!(out.len(), 1);
        assert_eq!(ran.len(), 1);
        assert_eq!(ran[0].0, "scout-1");
        assert!(ran[0].1.contains("cek scope")
            && ran[0].1.contains("routine delivery #"), "{}", ran[0].1);
        assert!(out[0].1.as_ref().unwrap().contains("mock turn"));
        // Consumed by its turn: acked, no unread routine pile-up.
        assert_eq!(inbox(&store, "scout-1").len(), 0);
        // Second routine same agent does not steal the first's schedule.
        let r2 = routine_create(&store, "scout-1", "cek vendor", 60).unwrap();
        assert!(due_routines(&store, r2.ts_ms + 1000).is_empty());
    }
    #[test]
    fn concurrent_deliveries_get_unique_ids_no_torn_lines() {
        let store = tmp_store();
        let root = store.root.clone();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let root = root.clone();
                std::thread::spawn(move || {
                    let st = Store::open(root).unwrap();
                    for i in 0..25 {
                        deliver(&st, &format!("a{t}"), "hunter", &format!("m{t}-{i}")).unwrap();
                    }
                })
            })
            .collect();
        for th in threads { th.join().unwrap(); }
        let all = events(&store);
        assert_eq!(all.len(), 200, "every line parses, none torn or lost");
        let mut ids: Vec<u128> = all.iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 200, "ids unique across concurrent writers");
        assert_eq!(inbox(&store, "hunter").len(), 200);
        assert!(!FileLock::is_locked(&store.root.join("events.lock")), "lock released");
    }

    #[test]
    fn stale_lock_from_crashed_owner_is_broken() {
        let store = tmp_store();
        let lock = store.root.join("events.lock");
        fs::write(&lock, "dead-owner").unwrap();
        // Backdate mtime 60 s via touch -d where available; else skip.
        let ok = std::process::Command::new("touch")
            .args(["-d", "@1000000000"])
            .arg(&lock)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok { return; }
        let ev = deliver(&store, "scout", "hunter", "after crash").unwrap();
        assert_eq!(ev.text, "after crash");
        // OS fd lock: file stays, lock itself is released.
        assert!(!FileLock::is_locked(&lock));
    }

    #[test]
    fn torn_last_line_does_not_swallow_next_event() {
        let store = tmp_store();
        deliver(&store, "scout", "hunter", "first").unwrap();
        // Simulate a crash mid-append: partial JSON, no newline.
        let mut f = fs::OpenOptions::new().append(true).open(log_path(&store)).unwrap();
        write!(f, "{{\"id\":99,\"kind\":\"deliver\",\"text\":\"tor").unwrap();
        drop(f);
        let ev = deliver(&store, "scout", "hunter", "after torn").unwrap();
        let all = events(&store);
        assert_eq!(all.len(), 2, "torn line skipped, both real events parse: {all:?}");
        assert_eq!(all[1].id, ev.id);
        assert_eq!(inbox(&store, "hunter").len(), 2);
    }

    #[test]
    fn validation_ack_and_delete() {
        let store = tmp_store();
        assert!(deliver(&store, "", "hunter", "x").is_err());
        assert!(deliver(&store, "scout", "hunter", " ").is_err());
        assert!(ack(&store, "hunter", 999).is_err());
        assert!(routine_create(&store, "scout", "x", 0).is_err());
        let r = routine_create(&store, "scout", "cek", 60).unwrap();
        routine_delete(&store, r.id).unwrap();
        assert!(routines(&store).is_empty());
        assert!(workflow_create(&store, "wf", vec![]).is_err());
        workflow_create(&store, "wf", vec![WorkflowStep{agent:"a".into(),prompt:"p".into()}]).unwrap();
        workflow_delete(&store, "wf").unwrap();
        assert!(workflows(&store).is_empty());
    }

    #[test]
    fn workflow_runs_steps_in_order_and_records() {
        let store = tmp_store();
        workflow_create(&store, "hunt-flow", vec![
            WorkflowStep { agent: "recon-1".into(), prompt: "recon target".into() },
            WorkflowStep { agent: "hunter-1".into(), prompt: "hunt finding".into() },
        ]).unwrap();
        assert_eq!(workflows(&store).len(), 1);
        let mut seen: Vec<String> = Vec::new();
        let mut runner = |agent: &str, text: &str| -> Result<String, String> {
            seen.push(format!("{agent}:{text}"));
            Ok(format!("out-{agent}"))
        };
        let out = workflow_run(&store, "hunt-flow", &mut runner).unwrap();
        assert_eq!(out.len(), 2);
        assert!(seen[1].contains("out-recon-1"), "{}", seen[1]);
        let runs = workflow_runs(&store, "hunt-flow");
        assert_eq!(runs.iter().filter(|e| e.kind == "workflow_step").count(), 2);
        assert_eq!(runs.last().unwrap().text, "done");
        // Failing step stops the workflow.
        let mut fail = |_a: &str, _t: &str| -> Result<String, String> { Err("boom".into()) };
        let out = workflow_run(&store, "hunt-flow", &mut fail).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(workflow_runs(&store, "hunt-flow").last().unwrap().text, "failed");
        assert!(workflow_run(&store, "nope", &mut fail).is_err());
    }

    #[test]
    fn ack_idempotent_atomic_and_deleted_routine_never_fires() {
        let store = tmp_store();
        let ev = deliver(&store, "scout", " hunter ", "x").unwrap();
        ack(&store, " hunter ", ev.id).unwrap();
        ack(&store, "hunter", ev.id).unwrap(); // repeat: no-op, no dup event
        assert_eq!(events(&store).iter().filter(|e| e.kind == "ack").count(), 1);
        assert!(inbox(&store, " hunter ").is_empty());
        // Concurrent acks of one delivery: exactly one ack event.
        let ev2 = deliver(&store, "scout", "hunter", "y").unwrap();
        let root = store.root.clone();
        let threads: Vec<_> = (0..6).map(|_| {
            let root = root.clone();
            std::thread::spawn(move || {
                let st = Store::open(root).unwrap();
                ack(&st, "hunter", ev2.id).unwrap();
            })
        }).collect();
        for th in threads { th.join().unwrap(); }
        assert_eq!(events(&store).iter().filter(|e| e.kind == "ack").count(), 2);
        // Deleted routine cannot fire from a stale copy.
        let r = routine_create(&store, "scout", "cek", 60).unwrap();
        routine_delete(&store, r.id).unwrap();
        assert!(fire_routine(&store, &r).is_err());
        assert!(routine_delete(&store, r.id).is_err(), "second delete is an error, not a dup event");
        // Corrupt interval 0 in the log never becomes due-every-poll.
        append_new(&store, "routine", "owner", "scout", "spam", 0).unwrap();
        assert!(due_routines(&store, now_ms() + 999_999_999).is_empty());
        // Workflow name trim + step agent trim are consistent.
        workflow_create(&store, " wf2 ", vec![WorkflowStep{agent:" a ".into(),prompt:"p".into()}]).unwrap();
        assert_eq!(workflows(&store)[0].name, "wf2");
        assert_eq!(workflows(&store)[0].steps[0].agent, "a");
        workflow_delete(&store, " wf2 ").unwrap();
        assert!(workflows(&store).is_empty());
    }

    fn raw_event(id: u128, kind: &str, from: &str, to: &str, text: &str, ts_ms: u128) -> Event {
        Event { id, kind: kind.into(), from: from.into(), to: to.into(),
                text: text.into(), ts_ms, every_minutes: 0 }
    }

    fn write_raw(store: &Store, evs: &[Event]) {
        let mut out = String::new();
        for e in evs {
            out.push_str(&serde_json::to_string(e).unwrap());
            out.push('\n');
        }
        fs::write(log_path(store), out).unwrap();
    }

    #[test]
    fn compaction_preserves_unread_pending_status_and_definitions() {
        let store = tmp_store();
        let now: u128 = 1_000_000_000_000;
        let day = 86_400_000u128;
        let mut evs = vec![
            raw_event(1, "deliver", "scout", "hunter", "unread old", now - 30 * day),
            raw_event(2, "deliver", "scout", "hunter", "dead", now - 3_600_000),
            raw_event(8, "deliver", "scout", "hunter", "failed", now - 7_200_000),
            raw_event(9, "wake_claim", "wake", "hunter", "8", now - 3_600_000),
            raw_event(10, "run_failed", "wake", "hunter", "8", now - 3_500_000),
            raw_event(11, "deliver", "scout", "hunter", "waking", now - 60_000),
            raw_event(12, "wake_claim", "wake", "hunter", "11", now - 30_000),
            raw_event(13, "deliver", "scout", "hunter", "queued", now - 60_000),
            raw_event(14, "deliver", "scout", "hunter", "acked capped out", now - 50_000),
            raw_event(15, "deliver", "scout", "hunter", "acked kept 1", now - 40_000),
            raw_event(16, "deliver", "scout", "hunter", "acked kept 2", now - 30_000),
            raw_event(17, "ack", "hunter", "", "14", now - 49_000),
            raw_event(18, "ack", "hunter", "", "15", now - 39_000),
            raw_event(19, "ack", "hunter", "", "16", now - 29_000),
            raw_event(20, "deliver", "scout", "hunter", "acked old", now - 30 * day),
            raw_event(21, "ack", "hunter", "", "20", now - 30 * day + 1000),
            raw_event(22, "channel", "scout", "hunt", "old1", now - day),
            raw_event(23, "channel", "scout", "hunt", "old2", now - day + 1000),
            raw_event(24, "channel", "scout", "hunt", "new", now - 3_600_000),
            raw_event(25, "channel", "scout", "hunt", "fresh", now - 60_000),
            raw_event(29, "routine", "owner", "scout", "deleted routine", now - 2 * day),
            raw_event(30, "routine_delete", "owner", "29", "", now - day),
            raw_event(31, "workflow", "owner", "wf",
                "[{\"agent\":\"a\",\"prompt\":\"old\"}]", now - day),
            raw_event(32, "workflow", "owner", "wf",
                "[{\"agent\":\"a\",\"prompt\":\"new\"}]", now - 3_600_000),
            raw_event(33, "workflow_run", "owner", "wf", "done", now - 3_500_000),
            raw_event(34, "workflow_step", "a", "wf", "ok: x", now - 3_400_000),
            raw_event(35, "workflow_run", "owner", "wf", "done", now - 60_000),
            raw_event(36, "workflow_step", "a", "wf", "ok: y", now - 59_000),
            raw_event(37, "workflow", "owner", "gone",
                "[{\"agent\":\"a\",\"prompt\":\"p\"}]", now - day),
            raw_event(38, "workflow_delete", "owner", "gone", "", now - 3_600_000),
            raw_event(39, "future_thing", "x", "y", "keep me", now - day),
            raw_event(40, "ack", "hunter", "", "999", now - 1000),
        ];
        for i in 0..5u128 {
            evs.push(raw_event(3 + i, "wake_claim", "wake", "hunter", "2",
                now - 7_200_000 + i * 1000));
        }
        let mut routine = raw_event(26, "routine", "owner", "scout", "cek", now - 2 * day);
        routine.every_minutes = 60;
        evs.push(routine);
        evs.push(raw_event(27, "deliver", "routine:26", "scout", "cek", now - 5_400_000));
        evs.push(raw_event(28, "ack", "scout", "", "27", now - 5_300_000));
        evs.sort_by_key(|e| e.id);
        write_raw(&store, &evs);

        let limits = CompactionLimits {
            acked_keep_per_recipient: 2,
            acked_max_age_ms: 7 * day,
            channel_keep_per_channel: 2,
            workflow_history_keep: 2,
        };
        let status_before: Vec<_> = [1, 2, 8, 11, 13, 15, 16].iter()
            .map(|id| delivery_status_at(&store, *id, now)).collect();
        let inbox_before: Vec<u128> = inbox(&store, "hunter").iter().map(|e| e.id).collect();
        assert_eq!(inbox_before, vec![1, 2, 8, 11, 13]);
        assert_eq!(due_routines(&store, now).len(), 1, "fired 90m ago, every 60m");
        assert!(due_routines(&store, now - 2_400_000).is_empty(), "50m after fire");

        let report = compact_at(&store, now, limits).unwrap();
        assert!(report.dropped > 0 && report.bytes_after < report.bytes_before, "{report:?}");

        // Unread/pending and exact delivery status survive.
        let inbox_after: Vec<u128> = inbox(&store, "hunter").iter().map(|e| e.id).collect();
        assert_eq!(inbox_after, inbox_before);
        let status_after: Vec<_> = [1, 2, 8, 11, 13, 15, 16].iter()
            .map(|id| delivery_status_at(&store, *id, now)).collect();
        assert_eq!(status_after, status_before);
        let states: Vec<&str> = status_after.iter()
            .map(|s| s.as_ref().unwrap().state.as_str()).collect();
        assert_eq!(states, vec!["expired", "dead", "failed", "waking", "queued", "acked", "acked"]);
        // Acked beyond cap/age are the documented loss.
        assert!(delivery_status_at(&store, 14, now).is_none());
        assert!(delivery_status_at(&store, 20, now).is_none());
        // Routine schedule + read state survive; deleted routine gone.
        assert_eq!(routines(&store).iter().map(|r| r.id).collect::<Vec<_>>(), vec![26]);
        assert_eq!(due_routines(&store, now).len(), 1);
        assert!(due_routines(&store, now - 2_400_000).is_empty(),
            "last-fire marker kept: no immediate refire");
        assert!(inbox(&store, "scout").is_empty(), "routine delivery stays acked");
        // Channel cap + cooldown window survive.
        let chan: Vec<String> = channel_read(&store, "hunt").iter()
            .map(|e| e.text.clone()).collect();
        assert_eq!(chan, vec!["new".to_string(), "fresh".to_string()]);
        // Workflow final definition + capped history; deleted gone.
        let wfs = workflows(&store);
        assert_eq!(wfs.len(), 1);
        assert_eq!(wfs[0].steps[0].prompt, "new");
        assert_eq!(workflow_runs(&store, "wf").len(), 2);
        // Unknown kind kept, orphan ack dropped, id high-water held
        // by a marker (max id 40 was the dropped orphan ack).
        assert!(events(&store).iter().any(|e| e.kind == "future_thing"));
        assert!(!events(&store).iter().any(|e| e.id == 40 && e.kind == "ack"));
        let next = deliver(&store, "scout", "hunter", "after compact").unwrap();
        assert_eq!(next.id, 41, "ids are never reused after compaction");
        // Second compaction drops at most the old marker.
        let again = compact_at(&store, now, limits).unwrap();
        assert!(again.dropped <= 1, "{again:?}");
        assert_eq!(inbox(&store, "hunter").len(), inbox_before.len() + 1);
    }

    #[test]
    fn compaction_auto_trigger_thrash_guard_and_symlink_refusal() {
        let store = tmp_store();
        assert_eq!(compact(&store).unwrap().events_before, 0, "missing log is fine");
        // 50 acked-old deliveries: all dead history.
        let now = now_ms();
        let mut evs = Vec::new();
        for i in 0..50u128 {
            evs.push(raw_event(2 * i + 1, "deliver", "scout", "hunter", "old",
                now - 30 * 86_400_000));
            evs.push(raw_event(2 * i + 2, "ack", "hunter", "", &(2 * i + 1).to_string(),
                now - 30 * 86_400_000 + 1000));
        }
        write_raw(&store, &evs);
        let len = fs::metadata(log_path(&store)).unwrap().len();
        maybe_auto_compact(&store, len, len + 1);
        assert_eq!(events(&store).len(), 100, "below threshold: untouched");
        maybe_auto_compact(&store, len, 1024);
        assert!(events(&store).len() <= 1, "dead history dropped: {:?}", events(&store));
        assert!(inbox(&store, "hunter").is_empty());
        // Thrash guard: same size again does not re-run (marker
        // would churn); growth past the guard re-arms it.
        let after = fs::read(log_path(&store)).unwrap();
        maybe_auto_compact(&store, len, 1024);
        assert_eq!(fs::read(log_path(&store)).unwrap(), after);

        #[cfg(unix)]
        {
            let store2 = tmp_store();
            let target = store2.root.join("elsewhere.jsonl");
            fs::write(&target, "{}\n").unwrap();
            std::os::unix::fs::symlink(&target, log_path(&store2)).unwrap();
            assert!(compact(&store2).is_err(), "symlink log refused");
            assert_eq!(fs::read_to_string(&target).unwrap(), "{}\n", "target untouched");
        }
    }

    #[test]
    fn backpressure_refuses_only_when_kept_set_over_ceiling() {
        // Unread backlog over ceiling: refuse new mail plainly.
        let store = tmp_store();
        let ev = deliver(&store, "scout", "hunter", &"x".repeat(5000)).unwrap();
        let err = ensure_log_room_at(&store, 1024).unwrap_err();
        assert!(err.to_string().contains("unread"), "{err}");
        // Ack still appends (drain path), then compaction can
        // shrink and room returns.
        ack(&store, "hunter", ev.id).unwrap();
        // Acked recent mail is kept by default limits, so use
        // a ceiling above the compacted size for the ok path.
        let len = fs::metadata(log_path(&store)).unwrap().len();
        ensure_log_room_at(&store, len).unwrap();
        // Dead history over ceiling compacts away: no refusal.
        let store2 = tmp_store();
        let now = now_ms();
        let mut evs = Vec::new();
        for i in 0..20u128 {
            evs.push(raw_event(2 * i + 1, "deliver", "scout", "hunter",
                &"y".repeat(2000), now - 30 * 86_400_000));
            evs.push(raw_event(2 * i + 2, "ack", "hunter", "",
                &(2 * i + 1).to_string(), now - 30 * 86_400_000 + 1));
        }
        write_raw(&store2, &evs);
        assert!(fs::metadata(log_path(&store2)).unwrap().len() > 4096);
        ensure_log_room_at(&store2, 4096).unwrap();
        assert!(fs::metadata(log_path(&store2)).unwrap().len() <= 4096);
    }

    #[test]
    fn compaction_concurrent_writers_lose_nothing() {
        let store = tmp_store();
        let root = store.root.clone();
        let threads: Vec<_> = (0..4).map(|t| {
            let root = root.clone();
            std::thread::spawn(move || {
                let st = Store::open(root).unwrap();
                for i in 0..25 {
                    deliver(&st, &format!("a{t}"), "hunter", &format!("m{t}-{i}")).unwrap();
                }
            })
        }).collect();
        for _ in 0..20 {
            compact(&store).unwrap();
        }
        for th in threads { th.join().unwrap(); }
        compact(&store).unwrap();
        let inbox = inbox(&store, "hunter");
        assert_eq!(inbox.len(), 100, "no unread mail lost to compaction");
        let mut ids: Vec<u128> = inbox.iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 100, "ids unique");
    }
}
