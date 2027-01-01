use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Bytes from the OS RNG: /dev/urandom on unix, BCryptGenRandom on
/// Windows. Last-resort time/pid mixing only if both fail (never on a
/// healthy OS), so tokens and pairing codes are not clock-guessable.
pub fn os_random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(h: *mut std::ffi::c_void, pb: *mut u8, cb: u32, flags: u32) -> i32;
        }
        // BCRYPT_USE_SYSTEM_PREFERRED_RNG = 0x00000002, handle must be null.
        let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), n as u32, 2) };
        if status == 0 { return buf; }
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_ok() {
            return buf;
        }
    }
    let seed = format!("{}-{}-{:p}", now_ms(), std::process::id(), &buf);
    let mut h: u128 = 0x9e3779b97f4a7c15;
    for b in seed.bytes() { h = h.wrapping_mul(0x100000001b3) ^ b as u128; h ^= h >> 29; }
    for (i, b) in buf.iter_mut().enumerate() { *b = (h >> (i % 16 * 8)) as u8; }
    buf
}

/// Cross-process lock on an open file description: flock(2) on
/// unix, LockFileEx on Windows. The OS releases it when the holder
/// process dies, so there is no stale-lock breaking and no
/// rename/restore race (the old create_new lockfile could, in a
/// narrow window, be moved aside and restored over a successor).
/// The lock file itself is never deleted: deleting it while a
/// waiter holds the old inode open would let a third process
/// create a fresh inode and lock that, admitting two owners.
/// The token written inside is diagnostics only; the fd lock is
/// the truth (see `is_locked`).
pub struct FileLock {
    file: fs::File,
    path: PathBuf,
    token: String,
}

fn lock_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        now_ms(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

/// Try to take the exclusive OS lock without blocking.
/// Ok(true) = held by us now, Ok(false) = someone else holds it.
fn try_lock_exclusive(file: &fs::File) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" { fn flock(fd: i32, operation: i32) -> i32; }
        // LOCK_EX | LOCK_NB
        if unsafe { flock(file.as_raw_fd(), 2 | 4) } == 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        // EWOULDBLOCK: 11 on Linux, 35 on macOS/BSD. EINTR: retry
        // is the caller's loop, reported the same as contention.
        if matches!(e.raw_os_error(), Some(11) | Some(35) | Some(4)) {
            return Ok(false);
        }
        Err(e)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct Overlapped {
            internal: usize,
            internal_high: usize,
            offset: u32,
            offset_high: u32,
            event: *mut std::ffi::c_void,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn LockFileEx(
                handle: *mut std::ffi::c_void,
                flags: u32,
                reserved: u32,
                bytes_low: u32,
                bytes_high: u32,
                overlapped: *mut Overlapped,
            ) -> i32;
        }
        let mut ov = Overlapped {
            internal: 0, internal_high: 0, offset: 0, offset_high: 0,
            event: std::ptr::null_mut(),
        };
        // LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
        // whole 2^64 range so no byte-range aliasing games.
        let ok = unsafe {
            LockFileEx(file.as_raw_handle(), 0x2 | 0x1, 0, u32::MAX, u32::MAX, &mut ov)
        };
        if ok != 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        // ERROR_LOCK_VIOLATION = 33: another handle holds the range.
        if e.raw_os_error() == Some(33) {
            return Ok(false);
        }
        Err(e)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "OS file locking is not available on this platform",
        ))
    }
}

fn unlock_exclusive(file: &fs::File) {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" { fn flock(fd: i32, operation: i32) -> i32; }
        // LOCK_UN. Closing the fd would also release it; explicit
        // unlock keeps Drop order obvious.
        unsafe { flock(file.as_raw_fd(), 8) };
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct Overlapped {
            internal: usize,
            internal_high: usize,
            offset: u32,
            offset_high: u32,
            event: *mut std::ffi::c_void,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn UnlockFileEx(
                handle: *mut std::ffi::c_void,
                reserved: u32,
                bytes_low: u32,
                bytes_high: u32,
                overlapped: *mut Overlapped,
            ) -> i32;
        }
        let mut ov = Overlapped {
            internal: 0, internal_high: 0, offset: 0, offset_high: 0,
            event: std::ptr::null_mut(),
        };
        unsafe { UnlockFileEx(file.as_raw_handle(), 0, u32::MAX, u32::MAX, &mut ov) };
    }
}

/// Open (creating if needed) the lock file without following a
/// planted symlink: the holder truncates and writes its token, so
/// a symlink must never redirect that write onto another file.
fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("lock path is a symlink, refusing: {}", path.display()),
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o400000); // O_NOFOLLOW
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0100); // O_NOFOLLOW
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = opts.open(path)?;
    // A FIFO/device at the lock path opens RDWR on unix and
    // would be stamped/truncated; only a regular file is a lock.
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("lock path is not a regular file, refusing: {}", path.display()),
        ));
    }
    Ok(file)
}

/// Open a regular file without following a planted symlink and
/// without blocking on a FIFO/device (regression). Every append-only
/// log in the data folder goes through here: an agent (or a
/// prompt-injected tool) that can write the data folder could
/// otherwise swap `events.jsonl`/`chat.jsonl`/an audit log for a
/// symlink and have the app append private history onto an
/// arbitrary file, or swap it for a FIFO and hang the GUI thread
/// forever on open. The pre-check gives the plain error, the
/// O_NOFOLLOW|O_NONBLOCK open closes the swap race on unix, and
/// the opened handle is re-checked as a regular file either way.
fn guarded_open(path: &Path, append: bool, private: bool) -> std::io::Result<fs::File> {
    guarded_open_mode(path, append, private, false)
}

fn guarded_open_mode(path: &Path, append: bool, private: bool, write: bool)
    -> std::io::Result<fs::File>
{
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() || !md.is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to open non-regular file: {}", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && append => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if append {
                fs::create_dir_all(parent)?;
            }
            // Immediate parent must be a real directory: a
            // planted `sessions/`/`remote/` symlink redirects
            // every log under it even when the file itself is
            // guarded. Store::open canonicalizes the data root
            // on unix, so a user-chosen root symlink is resolved
            // once there, not followed per-append here.
            match fs::symlink_metadata(parent) {
                Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {}
                Ok(_) => return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing non-directory parent: {}", parent.display()))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !append => {}
                Err(e) => return Err(e),
            }
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    if write {
        opts.write(true);
    }
    if append {
        opts.create(true).append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if private {
            opts.mode(0o600);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        opts.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW|O_NONBLOCK
        #[cfg(any(target_os = "macos", target_os = "ios",
                  target_os = "freebsd", target_os = "openbsd",
                  target_os = "netbsd", target_os = "dragonfly"))]
        opts.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW|O_NONBLOCK
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open the link itself,
        // never its target; the handle check below then refuses
        // it as non-regular (regression, windows half of O_NOFOLLOW).
        opts.custom_flags(0x0020_0000);
    }
    #[cfg(not(unix))]
    let _ = private;
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open non-regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

/// Append handle for a data-folder log (see guarded_open).
pub fn open_append_guarded(path: &Path) -> std::io::Result<fs::File> {
    guarded_open(path, true, false)
}

/// Append handle created 0600 on unix, for screen frames.
pub fn open_append_guarded_private(path: &Path) -> std::io::Result<fs::File> {
    guarded_open(path, true, true)
}

/// Drop an unterminated final line from a jsonl log (regression).
/// Caller must hold that log's lock. The old guard terminated
/// the torn line with a newline, which turned it into a
/// damaged middle line: the first append after a crash
/// succeeded and every checked writer after it failed
/// forever. An unterminated tail never became a record (a
/// torn prefix can even still parse, as a different record),
/// so it is truncated, never terminated.
pub fn truncate_torn_tail(f: &mut fs::File) -> std::io::Result<()> {
    let len = f.metadata()?.len();
    if len == 0 { return Ok(()); }
    let mut end = len;
    let mut buf = [0u8; 8192];
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let n = (end - start) as usize;
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut buf[..n])?;
        if end == len && buf[n - 1] == b'\n' { return Ok(()); }
        if let Some(pos) = buf[..n].iter().rposition(|b| *b == b'\n') {
            f.set_len(start + pos as u64 + 1)?;
            f.seek(SeekFrom::End(0))?;
            return Ok(());
        }
        end = start;
    }
    f.set_len(0)?;
    f.seek(SeekFrom::Start(0))?;
    Ok(())
}

/// Read handle for a data-folder file (see guarded_open).
pub fn open_read_guarded(path: &Path) -> std::io::Result<fs::File> {
    guarded_open(path, false, false)
}

/// Whole-file guarded read with a hard cap: a swapped-in huge
/// file (or /dev/zero behind a symlink) must not load unbounded
/// into memory on an enforcement path.
pub fn read_file_guarded(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    let file = open_read_guarded(path)?;
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is over {} bytes, refusing to read it whole",
                path.display(), cap),
        ));
    }
    Ok(bytes)
}

/// Guarded whole-file text read with a hard cap.
pub fn read_text_guarded(path: &Path, cap: u64) -> std::io::Result<String> {
    let bytes = read_file_guarded(path, cap)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(
        std::io::ErrorKind::InvalidData, e))
}

impl FileLock {
    pub fn acquire(path: &Path) -> std::io::Result<Self> {
        Self::acquire_with(path, std::time::Duration::from_secs(10))
    }

    /// Non-blocking acquire: error at once if another holder has
    /// it. For locks held for a whole session (browser profile),
    /// where waiting 10 s would only delay the same refusal.
    pub fn try_acquire(path: &Path) -> std::io::Result<Self> {
        Self::acquire_with(path, std::time::Duration::ZERO)
    }

    fn acquire_with(path: &Path, wait: std::time::Duration) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut file = open_lock_file(path)?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            if try_lock_exclusive(&file)? {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "workspace busy: another ineedspace process holds the lock",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // We hold the OS lock; only now is it safe to stamp the
        // holder token (diagnostics for a human reading the file).
        let token = lock_token();
        let stamp = (|| -> std::io::Result<()> {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            writeln!(file, "{token}")?;
            file.sync_data()
        })();
        if let Err(e) = stamp {
            unlock_exclusive(&file);
            return Err(e);
        }
        Ok(Self { file, path: path.to_path_buf(), token })
    }

    /// True when some process currently holds the OS lock at
    /// `path`. A leftover file from a crashed holder reads false:
    /// the kernel released its lock with the process. Probing
    /// never creates the file.
    pub fn is_locked(path: &Path) -> bool {
        // Guarded: probing must not flock a symlink target or
        // block on a FIFO planted at the lock path (regression).
        let Ok(file) = guarded_open_mode(path, false, false, true) else {
            return false;
        };
        match try_lock_exclusive(&file) {
            Ok(true) => {
                unlock_exclusive(&file);
                false
            }
            Ok(false) => true,
            Err(_) => false,
        }
    }

    pub fn path(&self) -> &Path { &self.path }
    pub fn token(&self) -> &str { &self.token }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Unlock only. The file stays: see the type doc for the
        // inode race deleting it would reopen.
        unlock_exclusive(&self.file);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Agent {
    pub id: String,
    pub name: String,
    /// 0..=6, user picks one of seven pixel avatars.
    pub avatar: u8,
    /// Harness id from the registry, per agent.
    pub harness: String,
    pub model: String,
    pub workspace: Option<String>,
    pub created_ms: u128,
    /// Role line under the name, e.g. "Bug bounty hunter".
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub pinned: bool,
    /// Plugin consent entries this agent may use (regression
    /// opt-in, regression hash-bound). Each entry is
    /// `name@<sha256 of the manifest the owner ticked>`; empty
    /// = none. A plugin's env secrets are only handed to a
    /// harness turn when the installed manifest still hashes
    /// to the ticked value, so editing a manifest's command,
    /// args, or needs_env after the tick grants nothing until
    /// the owner re-ticks. A bare `name` entry is the pre-43
    /// form: kept visible so it can be re-ticked or forgotten,
    /// but it consents to nothing.
    #[serde(default)]
    pub plugins: Vec<String>,
}

/// Split a consent entry into (plugin name, bound manifest
/// hash). Only a trailing `@` + 64 hex chars is a hash; any
/// other entry is a legacy bare name with no binding.
pub fn plugin_entry_parts(entry: &str) -> (&str, Option<&str>) {
    let entry = entry.trim();
    if let Some((name, hash)) = entry.rsplit_once('@') {
        if !name.is_empty() && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return (name, Some(hash));
        }
    }
    (entry, None)
}

impl Agent {
    /// The stored consent entry for a plugin name, if ticked
    /// at all. Presence is NOT consent to run: turn paths must
    /// use `plugin_consented` against the current manifest.
    pub fn plugin_entry(&self, name: &str) -> Option<&str> {
        self.plugins.iter()
            .find(|p| plugin_entry_parts(p).0.eq_ignore_ascii_case(name.trim()))
            .map(|p| p.as_str())
    }

    pub fn plugin_enabled(&self, name: &str) -> bool {
        self.plugin_entry(name).is_some()
    }

    /// True only when the ticked entry binds exactly this
    /// manifest hash. Legacy bare names and changed manifests
    /// both fail closed.
    pub fn plugin_consented(&self, name: &str, manifest_hash: &str) -> bool {
        match self.plugin_entry(name).map(plugin_entry_parts) {
            Some((_, Some(bound))) => bound.eq_ignore_ascii_case(manifest_hash),
            _ => false,
        }
    }

    /// Record consent for the manifest as it hashes right now,
    /// replacing any older entry for the same plugin.
    pub fn set_plugin_consent(&mut self, name: &str, manifest_hash: &str) {
        self.clear_plugin(name);
        self.plugins.push(format!(
            "{}@{}", name.trim(), manifest_hash.to_ascii_lowercase()));
    }

    pub fn clear_plugin(&mut self, name: &str) {
        self.plugins.retain(|p| {
            !plugin_entry_parts(p).0.eq_ignore_ascii_case(name.trim())
        });
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: String, // user | agent | system
    pub kind: String, // text | reasoning | tool
    pub text: String,
    pub ts_ms: u128,
}

/// One chat thread: the live chat.jsonl or an archive-*.jsonl
/// left by New chat. `id` is "current" or the archive file name.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadInfo {
    pub id: String,
    pub title: String,
    pub messages: usize,
    pub updated_ms: u128,
    pub current: bool,
}

/// One content-search hit (regression).
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadHit {
    pub id: String,
    pub title: String,
    pub current: bool,
    /// Messages containing the query (not occurrences).
    pub matches: usize,
    pub snippet: String,
}

/// The one search-match definition (regression audit): attachment
/// paths excluded, whitespace flattened, case-insensitive.
/// Store scan, GUI find, and roster all use this; highlight
/// works on rendered plain text with the same flattened query.
pub fn search_match(text: &str, query_lower: &str) -> bool {
    let query = query_lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() { return false; }
    let head = text.split("\n[attached files]").next().unwrap_or("");
    let flat = head.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.to_lowercase().contains(&query)
}

/// Snippet around the first case-insensitive hit, whitespace
/// flattened, ellipses where cut. Char-boundary safe.
pub fn search_snippet(text: &str, query_lower: &str) -> Option<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let query = query_lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() { return None; }
    // Char-index mapping that survives lowercase expansions
    // (e.g. U+0130 lowercases to two chars): never map byte or
    // char offsets from the lowered string back onto the original.
    let chars: Vec<char> = flat.chars().collect();
    let mut lowered: Vec<(usize, char)> = Vec::new();
    for (idx, c) in chars.iter().enumerate() {
        for lc in c.to_lowercase() { lowered.push((idx, lc)); }
    }
    let qchars: Vec<char> = query.chars().collect();
    let hit = lowered.windows(qchars.len()).position(|w| {
        w.iter().map(|(_, c)| *c).collect::<Vec<_>>() == qchars
    })?;
    let char_pos = lowered[hit].0;
    let char_end = lowered[hit + qchars.len() - 1].0 + 1;
    let start = char_pos.saturating_sub(28);
    let end = (char_end + 44).min(chars.len());
    let mut out = String::new();
    if start > 0 { out.push_str("..."); }
    out.extend(&chars[start..end]);
    if end < chars.len() { out.push_str("..."); }
    Some(out)
}

/// Stream one chat file: (matching messages, first snippet).
/// Bounded line size so one giant line cannot OOM the search;
/// torn/invalid lines are skipped, never fatal.
fn search_file(path: &Path, query_lower: &str) -> (usize, String) {
    search_file_limit(path, query_lower, usize::MAX)
}

fn search_file_limit(path: &Path, query_lower: &str, limit: usize)
    -> (usize, String) {
    use std::io::BufRead;
    let query = query_lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() { return (0, String::new()); }
    let Ok(f) = open_read_guarded(path) else { return (0, String::new()) };
    let mut reader = std::io::BufReader::new(f);
    let mut matches = 0usize;
    let mut snippet = String::new();
    loop {
        // Bounded line read: a giant line is discarded in chunks,
        // never allocated whole; invalid UTF-8 is lossy per line
        // so one bad line cannot hide the rest of the file.
        let mut line: Vec<u8> = Vec::new();
        let mut too_long = false;
        loop {
            let buf = match reader.fill_buf() {
                Ok(b) if !b.is_empty() => b,
                _ => break,
            };
            let (chunk, done) = match buf.iter().position(|b| *b == b'\n') {
                Some(pos) => (&buf[..pos], true),
                None => (buf, false),
            };
            if !too_long {
                if line.len() + chunk.len() > 4 * 1024 * 1024 {
                    too_long = true;
                    line.clear();
                } else {
                    line.extend_from_slice(chunk);
                }
            }
            let consumed = chunk.len() + usize::from(done);
            reader.consume(consumed);
            if done { break; }
        }
        if line.is_empty() && !too_long {
            // EOF (a real empty line also lands here and is
            // skipped the same way; next fill_buf ends loop).
            match reader.fill_buf() {
                Ok(b) if !b.is_empty() => continue,
                _ => break,
            }
        }
        if too_long { continue; }
        let line = String::from_utf8_lossy(&line);
        let Ok(m) = serde_json::from_str::<Message>(&line) else { continue };
        if m.kind != "text" { continue; }
        let head = m.text.split("\n[attached files]").next().unwrap_or("");
        if !search_match(&m.text, &query) { continue; }
        matches += 1;
        if snippet.is_empty() {
            snippet = crate::markdown::to_plain(&search_snippet(head, &query).unwrap_or_default());
        }
        if matches >= limit { break; }
    }
    (matches, snippet)
}

/// Archive names we minted: archive-<digits>-<digits>-<hex>.jsonl.
/// Anything else in sessions/ is never listed or opened as a thread.
pub fn is_archive_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("archive-").and_then(|r| r.strip_suffix(".jsonl"))
    else { return false };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 3
        && !parts[0].is_empty() && parts[0].bytes().all(|b| b.is_ascii_digit())
        && !parts[1].is_empty() && parts[1].bytes().all(|b| b.is_ascii_digit())
        && !parts[2].is_empty() && parts[2].bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TodoItem {
    pub text: String,
    pub status: String, // pending | running | done
}

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        // Guard against a mistyped INEEDSPACE_DATA pointing at a
        // shared/home folder (regression audit): an existing folder
        // with unrelated contents and no ineedspace marker is
        // refused, never chmodded owner-only under the owner.
        if root.is_dir() {
            let known = ["agents", "agents.json", "skills", "plugins",
                "events.jsonl", "ui.json", ".acl-v1"];
            let mut entries = fs::read_dir(&root)?;
            let mut any = false;
            let mut ours = false;
            for e in entries.by_ref().flatten() {
                any = true;
                if known.contains(&e.file_name().to_string_lossy().as_ref()) {
                    ours = true;
                }
            }
            if any && !ours {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("Data folder {} already holds unrelated files; point INEEDSPACE_DATA at an empty or ineedspace folder.", root.display())));
            }
        }
        fs::create_dir_all(root.join("agents"))?;
        // Data root itself owner-only (regression): private files
        // were restricted, but a world-traversable root let other
        // local users list agent names / read non-private files.
        // Once per process per root; the .acl-v1 marker triggers
        // a one-time recursive repair of pre-existing children
        // (Windows DACL is inheritable OICI, old children kept
        // inherited ACLs and bypass-traverse could reach them).
        static RESTRICTED: std::sync::Mutex<
            Option<std::collections::HashSet<PathBuf>>> =
            std::sync::Mutex::new(None);
        let canon = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let first = {
            let mut set = RESTRICTED.lock().unwrap();
            set.get_or_insert_with(Default::default).insert(canon)
        };
        if first {
            restrict_private(&root)?;
            restrict_private(&root.join("agents"))?;
            let marker = root.join(".acl-v1");
            if !marker.exists() {
                fn repair(dir: &Path, depth: usize) {
                    if depth > 6 { return; }
                    let Ok(entries) = fs::read_dir(dir) else { return };
                    for e in entries.flatten() {
                        let path = e.path();
                        let Ok(md) = fs::symlink_metadata(&path) else { continue };
                        if md.file_type().is_symlink() { continue; }
                        let _ = restrict_private(&path);
                        if md.is_dir() { repair(&path, depth + 1); }
                    }
                }
                repair(&root, 0);
                let _ = write_atomic_private(&marker, b"1");
            }
        }
        // Resolve a user-chosen root symlink once (unix), so
        // per-file parent checks below the root can refuse
        // planted links without refusing the owner's own root.
        #[cfg(unix)]
        let root = fs::canonicalize(&root).unwrap_or(root);
        Ok(Self { root })
    }

    pub fn default_root() -> PathBuf {
        Self::default_root_from(
            std::env::var("INEEDSPACE_DATA").ok(),
            std::env::var("HOME").ok(),
            std::env::var("USERPROFILE").ok(),
        )
    }

    fn default_root_from(
        data: Option<String>,
        home: Option<String>,
        userprofile: Option<String>,
    ) -> PathBuf {
        // An empty env var is unset, not "use the current folder":
        // INEEDSPACE_DATA= used to scatter agents/ + skills/ into
        // whatever directory the app happened to start in.
        let non_empty = |v: Option<String>| {
            v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        };
        if let Some(d) = non_empty(data) {
            return PathBuf::from(d);
        }
        let home = non_empty(home).or_else(|| non_empty(userprofile))
            .unwrap_or_else(|| ".".into());
        PathBuf::from(home).join(".ineedspace")
    }

    /// Resolve an agent selector (exact id, or name) to one agent.
    /// Exact id wins; a name matching several agents is an error
    /// naming their ids, never a silent first match (the team API
    /// already refused ambiguity; CLI/turn paths did not, so a
    /// duplicate name could run, mail, or schedule the wrong agent).
    pub fn resolve_agent(&self, selector: &str) -> Result<Agent, String> {
        let sel = selector.trim();
        let agents = self.agents_checked().map_err(|e| e.to_string())?;
        if let Some(a) = agents.iter().find(|a| a.id == sel) {
            // Legacy roster: another agent NAMED this id makes
            // the selector ambiguous, never a silent pick.
            if agents.iter().any(|b| b.id != a.id
                && b.name.trim().eq_ignore_ascii_case(sel)) {
                return Err(format!(
                    "Selector '{sel}' is one agent's id and another agent's name; rename one of them."));
            }
            return Ok(a.clone());
        }
        let named: Vec<&Agent> = agents.iter()
            .filter(|a| a.name.trim().eq_ignore_ascii_case(sel))
            .collect();
        match named.len() {
            1 => Ok(named[0].clone()),
            0 => Err(format!(
                "No agent matching '{sel}'. Run: ineedspace agents")),
            _ => Err(format!(
                "Agent name '{sel}' matches {} agents ({}); use an agent id. Run: ineedspace agents",
                named.len(),
                named.iter().map(|a| a.id.as_str()).collect::<Vec<_>>().join(", "))),
        }
    }

    fn roster_path(&self) -> PathBuf {
        self.root.join("agents.json")
    }

    pub fn agents(&self) -> Vec<Agent> {
        self.agents_checked().unwrap_or_default()
    }

    /// Roster that exists but does not parse is an error, never an
    /// empty roster: silently treating it as empty would let the next
    /// create overwrite every existing agent.
    pub fn agents_checked(&self) -> std::io::Result<Vec<Agent>> {
        match read_text_guarded(&self.roster_path(), 16 * 1024 * 1024) {
            Ok(text) => {
                let agents: Vec<Agent> = serde_json::from_str(&text).map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("agents.json is damaged ({e}). Fix or move it, then retry; nothing was overwritten."),
                    )
                })?;
                // Parseable is not healthy: duplicate/empty ids,
                // empty names, avatar out of range are damage too.
                let mut seen = std::collections::HashSet::new();
                for a in &agents {
                    // Consent entries: bounded, one per plugin
                    // name. A hand-edited duplicate pair would
                    // make first-vs-last readers disagree.
                    let mut plugin_names = std::collections::HashSet::new();
                    let plugins_ok = a.plugins.len() <= 64 && a.plugins.iter().all(|e| {
                        let (name, _) = plugin_entry_parts(e);
                        !name.is_empty() && name.len() <= 128
                            && plugin_names.insert(name.to_ascii_lowercase())
                    });
                    if a.id.trim().is_empty() || a.name.trim().is_empty() || a.avatar > 6
                        || !plugins_ok
                        || !seen.insert(a.id.clone())
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "agents.json is damaged (duplicate/empty id, empty name, bad avatar, or duplicate plugin consent). Fix or move it, then retry; nothing was overwritten.",
                        ));
                    }
                }
                Ok(agents)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn save_roster(&self, agents: &[Agent]) -> std::io::Result<()> {
        write_atomic(
            &self.roster_path(),
            serde_json::to_string_pretty(agents).unwrap().as_bytes(),
        )
    }

    pub fn agent_dir(&self, id: &str) -> PathBuf {
        self.root.join("agents").join(sanitize(id))
    }

    fn validate_agent_name(name: &str, agents: &[Agent], self_id: Option<&str>)
        -> std::io::Result<()> {
        let bad = |m: &str| Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput, m.to_string()));
        if name.is_empty() || name.starts_with('-') || name.contains(':') {
            return bad("agent name must not be empty, start with '-', or contain ':'");
        }
        // Cap (regression): unbounded names pushed modal/roster
        // controls off-screen. Rendering truncates regardless,
        // for rosters written before this cap existed.
        if name.chars().count() > 64 {
            return bad("agent name must be at most 64 characters");
        }
        if ["owner", "api", "wake", "routine"].iter()
            .any(|r| name.eq_ignore_ascii_case(r)) {
            return bad("agent name is reserved for system senders (owner/api/wake/routine)");
        }
        if agents.iter().any(|a| Some(a.id.as_str()) != self_id
            && a.id.eq_ignore_ascii_case(name)) {
            return bad("agent name matches another agent's id");
        }
        Ok(())
    }

    pub fn create_agent(
        &self,
        name: &str,
        avatar: u8,
        harness: &str,
        model: &str,
        workspace: Option<String>,
    ) -> std::io::Result<Agent> {
        let name = name.trim();
        Self::validate_agent_name(name, &[], None)?;
        // Lock + roster check FIRST: a corrupt roster must error
        // before any folder is written (no orphan folders).
        let _lock = FileLock::acquire(&self.root.join("agents.lock"))?;
        let mut agents = self.agents_checked()?;
        Self::validate_agent_name(name, &agents, None)?;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // Same name in the same millisecond must not collide and
        // overwrite the first agent's folder/settings.
        let id = format!(
            "{}-{}-{}-{}",
            sanitize(&name.to_lowercase()),
            now_ms(),
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let agent = Agent {
            id: id.clone(),
            name: name.to_string(),
            avatar: avatar.min(6),
            harness: harness.to_string(),
            model: model.to_string(),
            workspace,
            created_ms: now_ms(),
            role: String::new(),
            pinned: false,
            plugins: Vec::new(),
        };
        let dir = self.agent_dir(&id);
        fs::create_dir_all(dir.join("sessions"))?;
        write_atomic(
            &dir.join("settings.json"),
            serde_json::to_string_pretty(&agent).unwrap().as_bytes(),
        )?;
        // create_new only (regression): exists()+fs::write followed
        // a planted symlink and truncated its target.
        for (file, body) in [
            ("AGENTS.md", format!("# {name}\n\nYou are {name}, an agent in this workspace.\n")),
            ("MEMORY.md", "# Memory\n".to_string()),
        ] {
            match fs::OpenOptions::new().write(true).create_new(true)
                .open(dir.join(file)) {
                Ok(mut f) => f.write_all(body.as_bytes())?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        agents.push(agent.clone());
        if let Err(e) = self.save_roster(&agents) {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        Ok(agent)
    }

    /// Validate + normalize one agent record in place. An empty
    /// name or avatar > 6 would poison the roster
    /// (agents_checked then rejects every agent as damaged);
    /// the name rule matches create so a rename cannot make
    /// the agent unselectable from the CLI.
    fn validate_agent_record(updated: &mut Agent, agents: &[Agent])
        -> std::io::Result<()> {
        updated.name = updated.name.trim().to_string();
        // Plugin consent entries: trimmed, deduped by plugin
        // name (one entry per plugin, newest wins), bounded.
        // A control-char or oversized name can never match a
        // manifest, so refuse it instead of storing junk.
        let mut clean: Vec<String> = Vec::new();
        for entry in &updated.plugins {
            let entry = entry.trim();
            if entry.is_empty() { continue; }
            let (name, hash) = plugin_entry_parts(entry);
            if name.len() > 128 || name.chars().any(|c| c.is_control()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "plugin name must be plain text, 128 chars max",
                ));
            }
            let entry = match hash {
                Some(h) => format!("{name}@{}", h.to_ascii_lowercase()),
                None => name.to_string(),
            };
            clean.retain(|x: &String| {
                !plugin_entry_parts(x).0.eq_ignore_ascii_case(name)
            });
            clean.push(entry);
        }
        if clean.len() > 64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "at most 64 plugins per agent",
            ));
        }
        updated.plugins = clean;
        Self::validate_agent_name(&updated.name, agents, Some(&updated.id))?;
        if updated.avatar > 6 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "avatar must be 0-6",
            ));
        }
        Ok(())
    }

    /// Mutate one agent on the FRESH roster record, under the
    /// roster lock (regression). The old whole-snapshot update
    /// let a stale caller (GUI settings opened before a CLI
    /// `plugins disable`, two concurrent enables) resurrect
    /// an opt-out or lose the other write, because it saved
    /// every field from its old clone. Here the closure sees
    /// the current record and changes only what it means to;
    /// unknown id is an error (writing settings.json anyway
    /// would resurrect a deleted agent's folder).
    pub fn mutate_agent(&self, id: &str,
                        change: impl FnOnce(&mut Agent))
        -> std::io::Result<Agent> {
        let _lock = FileLock::acquire(&self.root.join("agents.lock"))?;
        let mut agents = self.agents_checked()?;
        let Some(idx) = agents.iter().position(|a| a.id == id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("agent {id} is not in the roster"),
            ));
        };
        let mut updated = agents[idx].clone();
        change(&mut updated);
        // Identity fields are not the closure's to move.
        updated.id = agents[idx].id.clone();
        updated.created_ms = agents[idx].created_ms;
        Self::validate_agent_record(&mut updated, &agents)?;
        agents[idx] = updated.clone();
        self.save_roster(&agents)?;
        write_atomic(
            &self.agent_dir(&updated.id).join("settings.json"),
            serde_json::to_string_pretty(&updated).unwrap().as_bytes(),
        )?;
        Ok(updated)
    }

    /// Apply only the fields that differ between `original`
    /// (the snapshot an editor started from) and `edited`, onto
    /// the fresh roster record. Fields another process changed
    /// meanwhile keep their new values; plugin consent diffs
    /// per plugin, so ticking one plugin cannot resurrect
    /// another plugin's opt-out from the stale snapshot.
    pub fn apply_agent_diff(&self, original: &Agent, edited: &Agent)
        -> std::io::Result<Agent> {
        if original.id != edited.id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "agent diff across different agents",
            ));
        }
        let (original, edited) = (original.clone(), edited.clone());
        let id = original.id.clone();
        self.mutate_agent(&id, move |fresh| {
            if edited.name != original.name { fresh.name = edited.name.clone(); }
            if edited.avatar != original.avatar { fresh.avatar = edited.avatar; }
            if edited.harness != original.harness {
                fresh.harness = edited.harness.clone();
            }
            if edited.model != original.model { fresh.model = edited.model.clone(); }
            if edited.workspace != original.workspace {
                fresh.workspace = edited.workspace.clone();
            }
            if edited.role != original.role { fresh.role = edited.role.clone(); }
            if edited.pinned != original.pinned { fresh.pinned = edited.pinned; }
            let same_entry = |x: &str, y: &str| {
                let (xn, xh) = plugin_entry_parts(x);
                let (yn, yh) = plugin_entry_parts(y);
                xn.eq_ignore_ascii_case(yn)
                    && xh.map(|h| h.to_ascii_lowercase())
                        == yh.map(|h| h.to_ascii_lowercase())
            };
            for entry in &edited.plugins {
                let (name, _) = plugin_entry_parts(entry);
                if !original.plugin_entry(name)
                    .map(|o| same_entry(o, entry)).unwrap_or(false) {
                    fresh.clear_plugin(name);
                    fresh.plugins.push(entry.clone());
                }
            }
            for entry in &original.plugins {
                let (name, _) = plugin_entry_parts(entry);
                if edited.plugin_entry(name).is_none() {
                    fresh.clear_plugin(name);
                }
            }
        })
    }

    /// Delete from the roster. Data stays on disk unless `purge` is true.
    pub fn delete_agent(&self, id: &str, purge: bool) -> std::io::Result<()> {
        // Roster update under the lock; the recursive purge OUTSIDE
        // it. A big agent folder can take longer than the lock's
        // stale threshold to delete, and holding the lock through it
        // would let another process break the lock mid-delete.
        let deleted_name: String;
        let (purge_dir, _turn_lock) = {
            let _lock = FileLock::acquire(&self.root.join("agents.lock"))?;
            let before = self.agents_checked()?;
            deleted_name = before.iter().find(|a| a.id == id)
                .map(|a| a.name.clone()).unwrap_or_default();
            let was_in_roster = before.iter().any(|a| a.id == id);
            // Purge only a folder that belonged to a roster agent,
            // or a kept-data folder whose own settings.json proves
            // it is that agent (delete-keep-data, purge later).
            // A plain id with neither must never delete
            // agents/<id>: it could be someone else's folder.
            let dir = self.agent_dir(id);
            let kept_own = !was_in_roster
                && fs::symlink_metadata(&dir).map(|m| !m.file_type().is_symlink()).unwrap_or(false)
                && read_text_guarded(&dir.join("settings.json"), 65_536)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Agent>(&s).ok())
                    .map(|a| a.id == id)
                    .unwrap_or(false);
            if !was_in_roster && !(purge && kept_own) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("agent {id} is not in the roster"),
                ));
            }
            // Refuse while a turn runs (regression): lock order
            // agents.lock -> turn.lock, same as run_turn. The
            // old delete removed the roster (and purged the
            // folder) under a live turn, which then appended
            // into a resurrected folder. Non-blocking: the
            // person stops the turn first, plainly told.
            let turn_lock = if dir.exists() {
                match FileLock::try_acquire(&dir.join("turn.lock")) {
                    Ok(l) => Some(l),
                    Err(_) => return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "agent is running; stop its turn first, then delete")),
                }
            } else { None };
            if was_in_roster {
                let agents: Vec<Agent> =
                    before.into_iter().filter(|a| a.id != id).collect();
                self.save_roster(&agents)?;
            }
            let purge_dir = if purge && (was_in_roster || kept_own)
                && sanitize(id) == id {
                Some(dir)
            } else {
                None
            };
            (purge_dir, turn_lock)
        };
        // Routines of the deleted agent die with it (regression):
        // orphan routines fired and failed forever. Best
        // effort after the roster save; claim_due also
        // tombstones pre-existing orphans.
        let _ = crate::mailbox::delete_routines_for_agent(
            self, id, &deleted_name);
        if let Some(dir) = purge_dir {
            // A symlinked agent folder: remove the link only.
            // remove_dir_all on a symlink dir deletes the TARGET's
            // contents (verified), which could be any folder the
            // agent pointed at.
            match fs::symlink_metadata(&dir) {
                Ok(m) if m.file_type().is_symlink() => {
                    #[cfg(windows)]
                    fs::remove_dir(&dir)?;
                    #[cfg(not(windows))]
                    fs::remove_file(&dir)?;
                }
                Ok(_) => fs::remove_dir_all(dir)?,
                Err(_) => {}
            }
        }
        Ok(())
    }

    pub fn append_message(&self, agent_id: &str, msg: &Message) -> std::io::Result<()> {
        let dir = self.agent_dir(agent_id);
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions)?;
        // Serialize writers (GUI + CLI + team API processes append to
        // the same chat): the last-byte check and the write must be
        // one critical section, or two writers can interleave.
        let _lock = FileLock::acquire(&sessions.join("chat.lock"))?;
        let mut f = open_append_guarded(&sessions.join("chat.jsonl"))?;
        // Torn tail (regression): truncate the unterminated
        // fragment under chat.lock instead of terminating it
        // into a permanently damaged middle line.
        truncate_torn_tail(&mut f)?;
        let mut buf = Vec::new();
        buf.extend_from_slice(serde_json::to_string(msg).unwrap().as_bytes());
        buf.push(b'\n');
        // One buffer, one write_all: no partial-line interleaving
        // even if a reader (or a lock-free writer) races us.
        f.write_all(&buf)
    }

    pub fn chat_path(&self, agent_id: &str) -> PathBuf {
        self.agent_dir(agent_id).join("sessions").join("chat.jsonl")
    }

    /// Files in the agent folder for the Files view: recursive,
    /// newest first, capped. Internal state (browser profile,
    /// sessions, locks, settings/todo) is noise, never listed:
    /// it leaked chat.jsonl and todo.json as attachable files.
    pub fn list_agent_files(&self, agent_id: &str, cap: usize) -> Vec<(PathBuf, u64, SystemTime)> {
        self.list_files_in(&self.agent_dir(agent_id), cap, true)
    }

    pub fn list_agent_files_budget(&self, agent_id: &str, cap: usize)
        -> (Vec<(PathBuf, u64, SystemTime)>, bool) {
        self.list_files_budget(&self.agent_dir(agent_id), cap, true)
    }

    /// Files in an arbitrary folder (regression: the agent's
    /// workspace, where its work actually lands). Heavy build
    /// dirs are skipped so the cap is spent on real files.
    pub fn list_files_in(&self, root: &std::path::Path, cap: usize,
                         internal: bool) -> Vec<(PathBuf, u64, SystemTime)> {
        self.list_files_budget(root, cap, internal).0
    }

    /// Budgeted walk (regression): the cap used to truncate only
    /// after a full recursive walk + sort, so a huge workspace
    /// froze the GUI every cache refresh. Scanning stops at
    /// 20k entries / depth 16 and reports truncation honestly;
    /// a partial listing is never labelled newest-overall.
    pub fn list_files_budget(&self, root: &std::path::Path, cap: usize,
                         internal: bool)
        -> (Vec<(PathBuf, u64, SystemTime)>, bool) {
        let never = std::sync::atomic::AtomicBool::new(false);
        let (rows, truncated, _, _) =
            self.list_files_budget_cancellable(root, cap, internal, &never, None);
        (rows, truncated)
    }

    pub fn list_agent_files_cancellable(&self, agent_id: &str, cap: usize,
        cancel: &std::sync::atomic::AtomicBool,
        deadline: Option<std::time::Instant>)
        -> (Vec<(PathBuf, u64, SystemTime)>, bool, bool, usize) {
        self.list_files_budget_cancellable(
            &self.agent_dir(agent_id), cap, true, cancel, deadline)
    }

    /// Cancellable/deadline walk (regression): the entry budget
    /// bounds count, not time -- a slow or hung filesystem
    /// (network share, spun-down disk) could pin the one
    /// Files worker for minutes, and switching agent/area
    /// waited that scan out instead of starting its own.
    /// Cancel is checked per entry; the deadline every 64
    /// entries. Returns (rows, truncated, cancelled):
    /// deadline expiry is a partial listing (truncated),
    /// cancel returns whatever was gathered with cancelled
    /// set so the caller drops it instead of caching a
    /// listing the person explicitly stopped. Fourth value
    /// is skipped symlinks (regression audit): links are never
    /// followed (cycle/escape), but silently omitting them
    /// made a link-filled workspace read as empty; the
    /// count is surfaced instead. The one deliberate follow
    /// is a user-chosen workspace root itself, resolved by
    /// read_dir. Entry/file-type errors are partial
    /// (truncated), never silently dropped.
    pub fn list_files_budget_cancellable(&self, root: &std::path::Path,
                         cap: usize, internal: bool,
                         cancel: &std::sync::atomic::AtomicBool,
                         deadline: Option<std::time::Instant>)
        -> (Vec<(PathBuf, u64, SystemTime)>, bool, bool, usize) {
        let mut out: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        // Breadth-first (regression audit): DFS let one huge
        // branch eat the whole scan budget while sibling
        // folders never listed; BFS spreads the budget
        // across branches level by level.
        let mut stack = std::collections::VecDeque::from(
            [(root.to_path_buf(), 0usize)]);
        let mut scanned = 0usize;
        let mut truncated = false;
        let mut cancelled = false;
        let mut skipped_links = 0usize;
        while let Some((dir, depth)) = stack.pop_front() {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                cancelled = true; break;
            }
            if deadline.map(|d| std::time::Instant::now() >= d)
                .unwrap_or(false) {
                truncated = true; break;
            }
            if scanned >= 20_000 { truncated = true; break; }
            // Unreadable folder = partial listing, said
            // plainly (regression audit): silently continuing
            // claimed a complete listing while a no-permission
            // subtree vanished without a trace.
            let Ok(entries) = fs::read_dir(&dir) else {
                truncated = true;
                continue;
            };
            for entry in entries {
                let e = match entry {
                    Ok(e) => e,
                    Err(_) => { truncated = true; continue; }
                };
                scanned += 1;
                if scanned > 20_000 { truncated = true; break; }
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    cancelled = true; break;
                }
                if scanned % 64 == 0 && deadline
                    .map(|d| std::time::Instant::now() >= d).unwrap_or(false) {
                    truncated = true; break;
                }
                let path = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                let at_root = dir == root;
                if name.ends_with(".lock")
                    || (internal && (name == "browser-profile"
                        || (at_root && (name == "sessions"
                            || name == "settings.json" || name == "todo.json"
                            || name == "takeover-request.json"))))
                    || (!internal && (name == ".git" || name == "target"
                        || name == "node_modules"))
                {
                    continue;
                }
                match e.file_type() {
                    // Explicit link arm first (regression): on
                    // Windows a junction may report as dir;
                    // is_symlink covers reparse points, so
                    // the walk never descends out of root.
                    Ok(t) if t.is_symlink() => { skipped_links += 1; }
                    Ok(t) if t.is_dir() => {
                        if depth >= 16 { truncated = true; }
                        else { stack.push_back((path, depth + 1)); }
                    }
                    Ok(t) if t.is_file() => {
                        let meta = e.metadata().ok();
                        if meta.is_none() { truncated = true; }
                        out.push((
                            path,
                            meta.as_ref().map(|m| m.len()).unwrap_or(0),
                            meta.and_then(|m| m.modified().ok())
                                .unwrap_or(UNIX_EPOCH),
                        ));
                    }
                    Ok(_) => {}
                    Err(_) => { truncated = true; }
                }
            }
            if cancelled || truncated && scanned > 20_000 { break; }
            if deadline.map(|d| std::time::Instant::now() >= d)
                .unwrap_or(false) && !stack.is_empty() {
                truncated = true; break;
            }
        }
        out.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        if out.len() > cap { truncated = true; }
        out.truncate(cap);
        (out, truncated, cancelled, skipped_links)
    }

    pub fn history(&self, agent_id: &str) -> Vec<Message> {
        let path = self
            .agent_dir(agent_id)
            .join("sessions")
            .join("chat.jsonl");
        // Bytes + lossy per line: one invalid byte must not erase
        // the whole visible history.
        read_file_guarded(&path, 256 * 1024 * 1024)
            .map(|b| {
                String::from_utf8_lossy(&b)
                    .lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Last `limit` messages, reading only a tail window of the
    /// file (regression: this used to parse the whole history and
    /// slice, so a long-lived agent got slower every turn).
    /// Window doubles until it holds `limit` whole lines or the
    /// whole file.
    pub fn history_tail(&self, agent_id: &str, limit: usize) -> Vec<Message> {
        use std::io::{Read, Seek, SeekFrom};
        if limit == 0 { return Vec::new(); }
        let path = self.agent_dir(agent_id).join("sessions").join("chat.jsonl");
        let Ok(mut f) = open_read_guarded(&path) else { return Vec::new() };
        let Ok(len) = f.metadata().map(|m| m.len()) else { return Vec::new() };
        let mut window = 64 * 1024u64;
        loop {
            let start = len.saturating_sub(window);
            if f.seek(SeekFrom::Start(start)).is_err() { return Vec::new(); }
            let mut bytes = Vec::new();
            if f.read_to_end(&mut bytes).is_err() { return Vec::new(); }
            let text = String::from_utf8_lossy(&bytes);
            let mut lines: Vec<&str> = text.lines().collect();
            if start > 0 && !lines.is_empty() {
                lines.remove(0); // partial first line
            }
            let whole_file = start == 0;
            if whole_file || lines.len() > limit {
                let msgs: Vec<Message> = lines.iter()
                    .filter_map(|l| serde_json::from_str(l).ok()).collect();
                return if msgs.len() <= limit { msgs }
                    else { msgs[msgs.len() - limit..].to_vec() };
            }
            window = window.saturating_mul(4);
        }
    }

    pub fn last_message(&self, agent_id: &str) -> Option<Message> {
        use std::io::{Read, Seek, SeekFrom};
        let path = self.agent_dir(agent_id).join("sessions").join("chat.jsonl");
        let mut f = open_read_guarded(&path).ok()?;
        let len = f.metadata().ok()?.len();
        // Grow the tail window until a whole line parses: a >64K last
        // message (long agent reply) must not vanish from the roster.
        let mut window = 64 * 1024u64;
        loop {
            let start = len.saturating_sub(window);
            f.seek(SeekFrom::Start(start)).ok()?;
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).ok()?;
            let buf = String::from_utf8_lossy(&bytes);
            if let Some(m) = buf.lines().rev().find_map(|l| serde_json::from_str(l).ok()) {
                // A parse from a truncated window could be an older
                // message while the true last line was cut; only trust
                // it when the window starts at a line boundary or the
                // parsed line is not the first (partial) line.
                let first_line_partial = start > 0;
                let parsed_is_last = buf.lines().rev().next()
                    .and_then(|l| serde_json::from_str::<Message>(l).ok())
                    .map(|last| last == m).unwrap_or(false);
                if parsed_is_last || !first_line_partial {
                    return Some(m);
                }
            }
            if start == 0 { return None; }
            window = window.saturating_mul(4);
        }
    }

    /// Search chats actually searches message text, not only names.
    /// Parsed messages only: a query matching JSON keys/roles in the
    /// raw file ("agent", "ts_ms") must not fake a content hit.
    pub fn history_contains(&self, agent_id: &str, query_lower: &str) -> bool {
        if query_lower.is_empty() { return true; }
        let path = self.agent_dir(agent_id).join("sessions").join("chat.jsonl");
        search_file_limit(&path, query_lower, 1).0 > 0
    }

    /// Content search across current + archived threads (regression):
    /// match count + first snippet per thread, newest first. The
    /// old search only filtered thread titles, so a phrase living
    /// in an archived reply was unfindable.
    /// Cheap change stamp over thread files (total len, newest
    /// mtime) so GUI search caches rescan only on real change.
    pub fn search_stamp(&self, agent_id: &str) -> (u64, u128) {
        let sessions = self.agent_dir(agent_id).join("sessions");
        let mut total = 0u64;
        let mut newest = 0u128;
        if let Ok(entries) = fs::read_dir(&sessions) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == "chat.jsonl" || is_archive_name(&name) {
                    if let Ok(m) = e.metadata() {
                        total += m.len();
                        newest = newest.max(m.modified().ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_millis()).unwrap_or(0));
                    }
                }
            }
        }
        (total, newest)
    }

    pub fn search_threads(&self, agent_id: &str, query: &str)
        -> Vec<ThreadHit> {
        let q = query.trim().to_lowercase();
        if q.is_empty() { return Vec::new(); }
        let sessions = self.agent_dir(agent_id).join("sessions");
        self.threads(agent_id).into_iter().filter_map(|t| {
            let path = if t.current {
                sessions.join("chat.jsonl")
            } else {
                if !is_archive_name(&t.id) { return None; }
                sessions.join(&t.id)
            };
            // Never follow a planted symlink out of sessions/.
            if fs::symlink_metadata(&path)
                .map(|m| m.file_type().is_symlink()).unwrap_or(true) {
                return None;
            }
            let (matches, snippet) = search_file(&path, &q);
            (matches > 0).then_some(ThreadHit {
                id: t.id, title: t.title, current: t.current,
                matches, snippet,
            })
        }).collect()
    }

    /// Thread list (regression): current chat + archived chats from
    /// New chat, newest first. Title is the first user message,
    /// truncated; count is parsed messages. Reading is bounded:
    /// only the head of each file is scanned for the title and
    /// line count is capped, so a huge archive cannot stall the UI.
    pub fn threads(&self, agent_id: &str) -> Vec<ThreadInfo> {
        let sessions = self.agent_dir(agent_id).join("sessions");
        let mut out = Vec::new();
        let mut push = |id: &str, path: &Path, current: bool| {
            let Ok(meta) = fs::metadata(path) else { return };
            if meta.len() == 0 && !current { return; }
            let mut title = String::new();
            let mut count = 0usize;
            if let Ok(mut f) = fs::File::open(path) {
                let mut bytes = Vec::new();
                let _ = Read::by_ref(&mut f).take(256 * 1024).read_to_end(&mut bytes);
                for line in String::from_utf8_lossy(&bytes).lines() {
                    if let Ok(m) = serde_json::from_str::<Message>(line) {
                        count += 1;
                        if title.is_empty() && m.role == "user" && !m.text.trim().is_empty() {
                            // Attachment paths are not title material.
                            let head = m.text.split("\n[attached files]")
                                .next().unwrap_or("");
                            title = crate::markdown::to_plain(head.trim()).chars().take(60).collect();
                        }
                    }
                }
            }
            if title.is_empty() { title = if current { "Current chat".into() } else { "Archived chat".into() }; }
            // Archive order by the timestamp minted into the
            // name, not mtime (copying the folder rewrites mtime).
            let updated_ms = if current {
                meta.modified().ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis()).unwrap_or(0)
            } else {
                id.strip_prefix("archive-")
                    .and_then(|r| r.split('-').next())
                    .and_then(|n| n.parse::<u128>().ok()).unwrap_or(0)
            };
            out.push(ThreadInfo { id: id.into(), title, messages: count, updated_ms, current });
        };
        push("current", &sessions.join("chat.jsonl"), true);
        if let Ok(entries) = fs::read_dir(&sessions) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if is_archive_name(&name)
                    && e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    push(&name, &e.path(), false);
                }
            }
        }
        out.sort_by(|a, b| b.current.cmp(&a.current)
            .then(b.updated_ms.cmp(&a.updated_ms)).then(a.id.cmp(&b.id)));
        out
    }

    pub fn todos(&self, agent_id: &str) -> Vec<TodoItem> {
        self.todos_checked(agent_id).unwrap_or_default()
    }

    /// Corrupt todo.json is an error the caller can show, not an
    /// empty plan that the next save silently overwrites.
    pub fn todos_checked(&self, agent_id: &str) -> std::io::Result<Vec<TodoItem>> {
        match read_text_guarded(&self.agent_dir(agent_id).join("todo.json"), 4 * 1024 * 1024) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData,
                    format!("todo.json is damaged ({e}); fix or remove it, it was not overwritten"))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Mutate the FRESH todo list under the lock (regression): the
    /// GUI renders from a 500 ms cache, so saving its snapshot
    /// could overwrite an external edit (agent CLI, other
    /// window) made inside that window. The closure sees the
    /// current list; returning Err writes nothing.
    pub fn mutate_todos<F>(&self, agent_id: &str, f: F)
        -> std::io::Result<Vec<TodoItem>>
    where F: FnOnce(&mut Vec<TodoItem>) -> Result<(), String> {
        let dir = self.agent_dir(agent_id);
        fs::create_dir_all(&dir)?;
        let _lock = FileLock::acquire(&dir.join("todo.lock"))?;
        let mut todos = self.todos_checked(agent_id)?;
        f(&mut todos).map_err(|e| std::io::Error::new(
            std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&dir.join("todo.json"),
            serde_json::to_string_pretty(&todos).unwrap().as_bytes())?;
        Ok(todos)
    }

    pub fn save_todos(&self, agent_id: &str, todos: &[TodoItem]) -> std::io::Result<()> {
        let dir = self.agent_dir(agent_id);
        fs::create_dir_all(&dir)?;
        let _lock = FileLock::acquire(&dir.join("todo.lock"))?;
        // Refuse to overwrite a corrupt plan with a fresh one.
        let _ = self.todos_checked(agent_id)?;
        write_atomic(
            &dir.join("todo.json"),
            serde_json::to_string_pretty(todos).unwrap().as_bytes(),
        )
    }

    pub fn read_agent_file(&self, agent_id: &str, name: &str) -> String {
        // Only plain file names inside the agent folder, never paths.
        let safe = sanitize(name);
        if safe != name { return String::new(); }
        let path = self.agent_dir(agent_id).join(safe);
        // Guarded open (regression): the old symlink check then
        // separate open raced a swap to any readable file, and
        // the read was unbounded. 16MB cap, link never followed.
        read_text_guarded(&path, 16 * 1024 * 1024).unwrap_or_default()
    }

    /// Bounded read keeping the HEAD (AGENTS.md instructions
    /// start at the top; tail-reading a >64KB file injected a
    /// middle fragment and lost the opening rules).
    pub fn read_agent_file_head(&self, agent_id: &str, name: &str, max_bytes: u64) -> String {
        let safe = sanitize(name);
        if safe != name { return String::new(); }
        let path = self.agent_dir(agent_id).join(safe);
        use std::io::Read;
        let Ok(mut f) = open_read_guarded(&path) else { return String::new() };
        let mut bytes = Vec::new();
        if std::io::Read::by_ref(&mut f).take(max_bytes).read_to_end(&mut bytes).is_err() { return String::new(); }
        String::from_utf8_lossy(&bytes).to_string()
    }

    /// Bounded read of an agent file, keeping the TAIL (MEMORY.md
    /// is append-only; the newest notes matter most). Same
    /// symlink refusal as read_agent_file.
    pub fn read_agent_file_tail(&self, agent_id: &str, name: &str, max_bytes: u64) -> String {
        let safe = sanitize(name);
        if safe != name { return String::new(); }
        let path = self.agent_dir(agent_id).join(safe);
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = open_read_guarded(&path) else { return String::new() };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len > max_bytes {
            let _ = f.seek(SeekFrom::Start(len - max_bytes));
        }
        let mut bytes = Vec::new();
        if f.take(max_bytes).read_to_end(&mut bytes).is_err() { return String::new(); }
        String::from_utf8_lossy(&bytes).to_string()
    }

    pub fn write_agent_file(&self, agent_id: &str, name: &str, text: &str) -> std::io::Result<()> {
        let safe = sanitize(name);
        if safe != name {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "file name must not contain a path"));
        }
        write_atomic(&self.agent_dir(agent_id).join(safe), text.as_bytes())
    }

    /// Copy a shared attachment into the agent folder, return stored path.
    pub fn attach(&self, agent_id: &str, src: &Path) -> std::io::Result<PathBuf> {
        // Cap enforced on the copy itself (regression): the old
        // metadata check then fs::copy was a TOCTOU hole — a file
        // growing (or swapped) between stat and copy copied
        // unbounded into the agent folder. Stat is now only the
        // fast plain error; the byte count while copying is truth.
        const MAX_ATTACH_BYTES: u64 = 50 * 1024 * 1024;
        let over = |size: u64| std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("attachment is {} MB, the limit is 50 MB; share a smaller file or a path instead",
                size / (1024 * 1024)));
        // Reject directories/FIFOs/devices before open: opening a
        // FIFO would block the caller forever. metadata follows
        // symlinks, so a user-picked symlink to a file still works.
        let md = fs::metadata(src)?;
        if !md.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "attachment is not a regular file"));
        }
        if md.len() > MAX_ATTACH_BYTES {
            return Err(over(md.len()));
        }
        // Non-blocking open (regression): a FIFO swapped in after
        // the stat above blocked forever. A user-picked symlink
        // to a regular file still works (no O_NOFOLLOW here).
        let mut input = {
            let mut opts = fs::OpenOptions::new();
            opts.read(true);
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(0o4000); // O_NONBLOCK
            }
            #[cfg(any(target_os = "macos", target_os = "ios",
                      target_os = "freebsd", target_os = "openbsd",
                      target_os = "netbsd", target_os = "dragonfly"))]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(0x0004); // O_NONBLOCK
            }
            opts.open(src)?
        };
        // Re-check the opened handle: the path may have been
        // swapped after the stat above.
        let opened = input.metadata()?;
        if !opened.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "attachment is not a regular file"));
        }
        if opened.len() > MAX_ATTACH_BYTES {
            return Err(over(opened.len()));
        }
        let dir = self.agent_dir(agent_id).join("attachments");
        fs::create_dir_all(&dir)?;
        // A planted symlink at attachments/ must not redirect the
        // copy outside the agent folder.
        match fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            _ => return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "attachments folder is not a real directory, refusing")),
        }
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into());
        use std::sync::atomic::{AtomicU64, Ordering};
        static ASEQ: AtomicU64 = AtomicU64::new(0);
        // create_new with retries: a name collision (same ms,
        // another process) or a planted symlink at the target is
        // never followed or truncated, we just pick the next name.
        let mut created = None;
        for _ in 0..16 {
            let dst = dir.join(format!("{}-{}-{}-{}", now_ms(),
                std::process::id(),
                ASEQ.fetch_add(1, Ordering::SeqCst), sanitize(&name)));
            match fs::OpenOptions::new().write(true).create_new(true).open(&dst) {
                Ok(f) => { created = Some((dst, f)); break; }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let (dst, mut out) = created.ok_or_else(|| std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create the attachment file"))?;
        let copied = copy_capped(&mut input, &mut out, MAX_ATTACH_BYTES)
            .and_then(|n| out.sync_all().map(|_| n));
        drop(out);
        match copied {
            Ok(n) if n <= MAX_ATTACH_BYTES => Ok(dst),
            Ok(n) => {
                let _ = fs::remove_file(&dst);
                Err(over(n))
            }
            Err(e) => {
                // Never leave a partial attachment behind: the
                // agent would read a truncated file as the share.
                let _ = fs::remove_file(&dst);
                Err(e)
            }
        }
    }
}

impl Store {
    /// Save in-memory bytes (browser screenshot) as an
    /// attachment with the same rules as `attach`: real
    /// directory only, create_new unique name, 50 MB cap.
    /// The old screenshot path used a predictable name +
    /// fs::write, so a planted symlink there overwrote an
    /// arbitrary file with PNG bytes (regression audit).
    pub fn save_attachment_bytes(&self, agent_id: &str, name: &str,
        bytes: &[u8]) -> std::io::Result<PathBuf>
    {
        const MAX_ATTACH_BYTES: usize = 50 * 1024 * 1024;
        if bytes.len() > MAX_ATTACH_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "attachment is over the 50 MB limit"));
        }
        let dir = self.agent_dir(agent_id).join("attachments");
        fs::create_dir_all(&dir)?;
        match fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            _ => return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "attachments folder is not a real directory, refusing")),
        }
        use std::sync::atomic::{AtomicU64, Ordering};
        static BSEQ: AtomicU64 = AtomicU64::new(0);
        for _ in 0..16 {
            let dst = dir.join(format!("{}-{}-{}-{}", now_ms(),
                std::process::id(),
                BSEQ.fetch_add(1, Ordering::SeqCst), sanitize(name)));
            match fs::OpenOptions::new().write(true).create_new(true).open(&dst) {
                Ok(mut f) => {
                    let r = f.write_all(bytes).and_then(|_| f.sync_all());
                    drop(f);
                    match r {
                        Ok(()) => return Ok(dst),
                        Err(e) => {
                            let _ = fs::remove_file(&dst);
                            return Err(e);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists,
            "could not create the attachment file"))
    }
}

/// Copy at most `cap + 1` bytes; the +1 lets the caller tell
/// "exactly at cap" from "over cap" without trusting any stat.
fn copy_capped<R: Read, W: Write>(input: &mut R, out: &mut W, cap: u64)
    -> std::io::Result<u64>
{
    std::io::copy(&mut input.take(cap + 1), out)
}

pub fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    // Never "." or "..": agent ids become folder names, and a purge
    // delete must never escape agents/. Collapse dot runs, strip edges.
    let mut out = out;
    while out.contains("..") { out = out.replace("..", "-"); }
    let out = out.trim_matches(|c| c == '-' || c == '.').to_string();
    if out.is_empty() {
        "agent".into()
    } else {
        out
    }
}

/// Restrict a file/dir to the owner: 0600/0700 on unix, a
/// protected owner-only DACL on Windows (regression; before this,
/// "private" files on Windows inherited whatever the parent
/// folder allowed, so another local user could read the API
/// token / pairing code / screen frames). SDDL D:P(A;;FA;;;OW)
/// = protected DACL, full access for the owner only; SYSTEM and
/// Administrators keep their usual implicit access via ownership
/// rights, everyone else gets nothing.
pub fn restrict_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        return fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "advapi32")]
        extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl: *const u16, revision: u32,
                sd: *mut *mut std::ffi::c_void, size: *mut u32) -> i32;
            fn SetNamedSecurityInfoW(
                name: *mut u16, object_type: u32, info: u32,
                owner: *mut std::ffi::c_void, group: *mut std::ffi::c_void,
                dacl: *mut std::ffi::c_void, sacl: *mut std::ffi::c_void) -> u32;
            fn GetSecurityDescriptorDacl(
                sd: *mut std::ffi::c_void, present: *mut i32,
                dacl: *mut *mut std::ffi::c_void, defaulted: *mut i32) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn LocalFree(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        }
        let sddl: Vec<u16> = "D:P(A;OICI;FA;;;OW)\0".encode_utf16().collect();
        let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
        // SDDL_REVISION_1 = 1
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut present = 0i32;
        let mut defaulted = 0i32;
        let mut dacl: *mut std::ffi::c_void = std::ptr::null_mut();
        let got = unsafe { GetSecurityDescriptorDacl(
            sd, &mut present, &mut dacl, &mut defaulted) };
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        // SE_FILE_OBJECT = 1; DACL_SECURITY_INFORMATION = 0x4 |
        // PROTECTED_DACL_SECURITY_INFORMATION = 0x80000000.
        let rc = if got != 0 && present != 0 {
            unsafe { SetNamedSecurityInfoW(
                wide.as_mut_ptr(), 1, 0x8000_0004,
                std::ptr::null_mut(), std::ptr::null_mut(),
                dacl, std::ptr::null_mut()) }
        } else { u32::MAX };
        unsafe { LocalFree(sd) };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        return Ok(());
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// write_atomic with 0600 from birth on unix, for secrets/screen
/// frames: the tmp file must never sit world-readable.
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_mode(path, bytes, true)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_mode(path, bytes, false)
}

/// Streaming write_atomic (regression): the writer closure fills
/// the tmp file, so compacting a log larger than RAM-friendly
/// caps never needs the whole output in memory. Same tmp +
/// fsync + rename + dir-sync contract as write_atomic.
pub fn write_atomic_with<F>(path: &Path, write: F) -> std::io::Result<()>
where F: FnOnce(&mut fs::File) -> std::io::Result<()> {
    write_atomic_mode_with(path, false, write)
}

fn write_atomic_mode(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    write_atomic_mode_with(path, private, |f| f.write_all(bytes))
}

fn write_atomic_mode_with<F>(path: &Path, private: bool, write: F)
    -> std::io::Result<()>
where F: FnOnce(&mut fs::File) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            // Parent must be a real directory (regression): rename
            // replaces a final-component symlink safely, but a
            // symlinked parent (sessions/, remote/, plugins/)
            // redirected the tmp+rename outside the data folder.
            match fs::symlink_metadata(parent) {
                Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {}
                _ => return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing non-directory parent: {}", parent.display()))),
            }
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    // Unique create_new tmp (a planted symlink is never followed),
    // fsync before rename and the directory after, so a power cut
    // cannot resurrect the old contents.
    let mut tmp = PathBuf::new();
    let mut file = None;
    for _ in 0..16 {
        let cand = path.with_extension(format!(
            "tmp-{}-{}-{}", std::process::id(), now_ms(),
            N.fetch_add(1, Ordering::SeqCst)));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&cand) {
            Ok(f) => { tmp = cand; file = Some(f); break; }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let mut file = file.ok_or_else(|| std::io::Error::new(
        std::io::ErrorKind::AlreadyExists, "could not create a temp file"))?;
    // Private: lock the tmp down BEFORE any secret bytes land in
    // it (unix mode is already 0600 from birth; this is the
    // Windows ACL). Rename then carries the restriction over.
    if private {
        if let Err(e) = restrict_private(&tmp) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    let result = write(&mut file).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        // Rename failure (locked target on Windows) must not
        // leak the tmp, private ones carry secrets (regression).
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(d) = fs::File::open(parent) { let _ = d.sync_all(); }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "ins-test-{}-{}",
            now_ms(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn copy_capped_stops_one_byte_past_cap() {
        // The attach cap is enforced while copying, not by stat:
        // a source that grows past the cap mid-copy can never
        // write more than cap+1 bytes to the destination.
        let data = vec![7u8; 10_000];
        let mut out: Vec<u8> = Vec::new();
        let n = copy_capped(&mut &data[..], &mut out, 100).unwrap();
        assert_eq!(n, 101);
        assert_eq!(out.len(), 101);
        // Exactly at cap copies whole and reads as at-cap.
        let mut out: Vec<u8> = Vec::new();
        let n = copy_capped(&mut &data[..100], &mut out, 100).unwrap();
        assert_eq!(n, 100);
        assert_eq!(out.len(), 100);
    }

    #[test]
    fn list_agent_files_skips_profile_and_locks() {
        let root = std::env::temp_dir().join(format!("ineedspace-files-{}", now_ms()));
        let store = Store::open(&root).unwrap();
        let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
        let dir = store.agent_dir(&a.id);
        fs::create_dir_all(dir.join("browser-profile")).unwrap();
        fs::write(dir.join("browser-profile").join("Cookies"), "x").unwrap();
        fs::write(dir.join("notes.md"), "recon notes").unwrap();
        fs::write(dir.join("chat.lock"), "x").unwrap();
        let files = store.list_agent_files(&a.id, 50);
        let names: Vec<String> = files.iter()
            .map(|(p, _, _)| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert!(names.contains(&"notes.md".to_string()), "{names:?}");
        assert!(!names.contains(&"Cookies".to_string()), "{names:?}");
        assert!(!names.contains(&"chat.lock".to_string()), "{names:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_threads_finds_archived_content_not_json_keys() {
        let root = tmp();
        let store = Store::open(root.clone()).unwrap();
        let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
        let msg = |role: &str, text: &str| Message {
            role: role.into(), kind: "text".into(),
            text: text.into(), ts_ms: 1,
        };
        store.append_message(&a.id, &msg("user", "cek IDOR di api")).unwrap();
        store.append_message(&a.id, &msg("agent", "IDOR valid, bukti ada")).unwrap();
        // Archive current chat the way New chat does.
        let sessions = store.agent_dir(&a.id).join("sessions");
        fs::rename(sessions.join("chat.jsonl"),
                   sessions.join("archive-100-1-ab12.jsonl")).unwrap();
        store.append_message(&a.id, &msg("user", "topik lain")).unwrap();
        let hits = store.search_threads(&a.id, "idor");
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].current);
        assert_eq!(hits[0].matches, 2);
        assert!(hits[0].snippet.to_lowercase().contains("idor"));
        // JSON structure is not content.
        assert!(store.search_threads(&a.id, "ts_ms").is_empty());
        assert!(!store.history_contains(&a.id, "ts_ms"));
        assert!(store.history_contains(&a.id, "topik"));
        let tricky = format!("{} needle", "\u{130}".repeat(100));
        assert!(search_snippet(&tricky, "needle").unwrap().contains("needle"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_create_agent_loses_nobody() {
        let root = tmp();
        let store = Store::open(root.clone()).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let root = root.clone();
                std::thread::spawn(move || {
                    let st = Store::open(root).unwrap();
                    st.create_agent(&format!("Agent{t}"), 0, "embedded", "m", None).unwrap();
                })
            })
            .collect();
        for th in threads { th.join().unwrap(); }
        assert_eq!(store.agents().len(), 8);
        // Lock file stays (deleting it reopens the inode race);
        // it must simply be unlocked once everyone is done.
        assert!(!FileLock::is_locked(&root.join("agents.lock")));
    }

    fn msg(text: &str, ts: u128) -> Message {
        Message { role: "user".into(), kind: "text".into(), text: text.into(), ts_ms: ts }
    }

    #[test]
    fn os_fd_lock_leftover_free_held_not_stolen() {
        let root = tmp();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("agents.lock");
        // Leftover from a crashed owner, however fresh: the kernel
        // released its lock with the process, so this acquires at
        // once (the old mtime scheme waited out the stale window
        // and could break a live-but-quiet holder instead).
        fs::write(&path, "dead-owner\n").unwrap();
        assert!(!FileLock::is_locked(&path));
        let lock = FileLock::acquire_with(&path, std::time::Duration::from_secs(2)).unwrap();
        assert_ne!(fs::read_to_string(&path).unwrap().trim(), "dead-owner");
        assert!(FileLock::is_locked(&path), "held lock must probe as held");
        // Held: a second acquire times out, does not steal.
        let err = FileLock::acquire_with(&path, std::time::Duration::from_millis(150));
        assert!(err.is_err());
        drop(lock);
        // File remains, unlocked, immediately re-acquirable.
        assert!(path.exists());
        assert!(!FileLock::is_locked(&path));
        let lock = FileLock::acquire(&path).unwrap();
        drop(lock);
        // Missing file probes false and is not created by probing.
        let missing = root.join("nope.lock");
        assert!(!FileLock::is_locked(&missing));
        assert!(!missing.exists());
        #[cfg(unix)]
        {
            // Planted symlink: acquire refuses instead of stamping
            // its token through onto the target file.
            let target = root.join("victim.txt");
            fs::write(&target, "keep me\n").unwrap();
            let link = root.join("link.lock");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(FileLock::acquire(&link).is_err());
            assert_eq!(fs::read_to_string(&target).unwrap(), "keep me\n");
        }
    }

    #[test]
    fn concurrent_fd_lock_admits_one_owner_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = tmp();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("agents.lock");
        fs::write(&path, "dead-owner\n").unwrap();
        let inside = std::sync::Arc::new(AtomicUsize::new(0));
        let max_inside = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let (path, inside, max_inside) =
                    (path.clone(), inside.clone(), max_inside.clone());
                std::thread::spawn(move || {
                    let _lock = FileLock::acquire_with(
                        &path,
                        std::time::Duration::from_secs(10),
                    )
                    .unwrap();
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    max_inside.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for th in threads { th.join().unwrap(); }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1, "two owners at once");
        assert!(!FileLock::is_locked(&path));
    }

    #[test]
    fn append_newline_guard_and_concurrent_appends_stay_whole() {
        let store = Store::open(tmp()).unwrap();
        let a = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
        // Crashed writer left a partial line, no trailing newline.
        let chat = store.agent_dir(&a.id).join("sessions").join("chat.jsonl");
        fs::write(&chat, "{\"role\":\"user\",\"kind\":\"text\",\"text\":\"cut").unwrap();
        store.append_message(&a.id, &msg("whole", 1)).unwrap();
        let history = store.history(&a.id);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, "whole");

        // Concurrent writers: every line whole, none lost or glued.
        let root = store.root.clone();
        let id = a.id.clone();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let (root, id) = (root.clone(), id.clone());
                std::thread::spawn(move || {
                    let st = Store::open(root).unwrap();
                    for i in 0..25 {
                        st.append_message(&id, &msg(&format!("t{t}-{i}"), i)).unwrap();
                    }
                })
            })
            .collect();
        for th in threads { th.join().unwrap(); }
        let raw = fs::read_to_string(&chat).unwrap();
        assert!(raw.ends_with('\n'));
        assert_eq!(store.history(&a.id).len(), 1 + 8 * 25);
    }

    #[test]
    fn per_agent_history_is_isolated_and_persistent() {
        let store = Store::open(tmp()).unwrap();
        let a = store
            .create_agent("Scout", 0, "embedded", "opencode/big-pickle", None)
            .unwrap();
        let b = store
            .create_agent("Hunter", 1, "omp", "opencode/big-pickle", None)
            .unwrap();
        store
            .append_message(
                &a.id,
                &Message {
                    role: "user".into(),
                    kind: "text".into(),
                    text: "halo a".into(),
                    ts_ms: 1,
                },
            )
            .unwrap();
        assert_eq!(store.history(&a.id).len(), 1);
        assert_eq!(store.history(&b.id).len(), 0);
        // Reopen: history survives, roster order kept.
        let store2 = Store::open(&store.root).unwrap();
        assert_eq!(store2.agents().len(), 2);
        assert_eq!(store2.history(&a.id)[0].text, "halo a");
        assert!(store2.agent_dir(&a.id).join("AGENTS.md").exists());
        assert!(store2.agent_dir(&a.id).join("MEMORY.md").exists());
    }

    #[test]
    fn sanitize_never_escapes_agent_folder() {
        assert_ne!(sanitize(".."), "..");
        assert_ne!(sanitize("."), ".");
        let store = Store::open(tmp()).unwrap();
        assert!(store.agent_dir("..").starts_with(store.root.join("agents")));
        assert_eq!(store.read_agent_file("x", "../../etc/passwd"), "");
        assert!(store.write_agent_file("x", "../evil", "x").is_err());
        store.write_agent_file("x", "AGENTS.md", "hi").unwrap();
        assert_eq!(store.read_agent_file("x", "AGENTS.md"), "hi");
    }

    #[test]
    fn delete_keeps_data_by_default() {
        let store = Store::open(tmp()).unwrap();
        let a = store
            .create_agent("Scout", 0, "embedded", "m", None)
            .unwrap();
        store.delete_agent(&a.id, false).unwrap();
        assert_eq!(store.agents().len(), 0);
        assert!(store.agent_dir(&a.id).join("settings.json").exists());
        store.delete_agent(&a.id, true).unwrap();
        assert!(!store.agent_dir(&a.id).exists());
    }

    #[test]
    fn harness_switch_keeps_chat_and_avatar() {
        let store = Store::open(tmp()).unwrap();
        let a = store
            .create_agent("Scout", 3, "embedded", "m1", None)
            .unwrap();
        store
            .append_message(
                &a.id,
                &Message {
                    role: "agent".into(),
                    kind: "text".into(),
                    text: "jawab".into(),
                    ts_ms: 1,
                },
            )
            .unwrap();
        let mut edited = a.clone();
        edited.harness = "omp".into();
        edited.model = "m2".into();
        store.apply_agent_diff(&a, &edited).unwrap();
        let loaded = &store.agents()[0];
        assert_eq!(loaded.harness, "omp");
        assert_eq!(loaded.avatar, 3);
        assert_eq!(store.history(&a.id).len(), 1);
    }

    #[test]
    fn corrupt_roster_is_error_not_empty_and_same_name_ids_unique() {
        let store = Store::open(tmp()).unwrap();
        let a = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
        let b = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
        assert_ne!(a.id, b.id);
        store.append_message(&a.id, &Message { role: "user".into(), kind: "text".into(), text: "cari finding ini".into(), ts_ms: 1 }).unwrap();
        assert_eq!(store.last_message(&a.id).unwrap().text, "cari finding ini");
        assert!(store.history_contains(&a.id, "finding"));
        assert!(!store.history_contains(&b.id, "finding"));
        fs::write(store.root.join("agents.json"), "{broken").unwrap();
        assert!(store.agents_checked().is_err());
        assert!(store.create_agent("Hunter", 0, "omp", "m", None).is_err());
        // Damaged file untouched, not overwritten with one agent.
        assert_eq!(fs::read_to_string(store.root.join("agents.json")).unwrap(), "{broken");
    }

    #[test]
    fn update_unknown_agent_errors_and_purge_dotdot_cannot_hit_other_folder() {
        let store = Store::open(tmp()).unwrap();
        let a = store.create_agent("Agent", 0, "embedded", "m", None).unwrap();
        let mut ghost = a.clone();
        ghost.id = "ghost-1".into();
        assert!(store.mutate_agent(&ghost.id, |_| {}).is_err());
        assert!(!store.agent_dir("ghost-1").exists(), "no resurrect");
        // ".." sanitizes to "agent"; purging it must not delete a folder
        // literally named agent that was never that id.
        let victim = store.root.join("agents").join("agent");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep.txt"), "keep").unwrap();
        assert!(store.delete_agent("..", true).is_err(), "unknown id errors, no silent ok");
        assert!(victim.join("keep.txt").exists());
        // Long multi-byte last message still readable via tail seek.
        let big = "é".repeat(50_000);
        store.append_message(&a.id, &Message { role: "agent".into(), kind: "text".into(), text: big.clone(), ts_ms: 2 }).unwrap();
        assert_eq!(store.last_message(&a.id).map(|m| m.text.len()), Some(big.len()));
    }

    #[test]
    fn resolve_agent_id_wins_and_duplicate_name_is_ambiguous() {
        let store = Store::open(tmp()).unwrap();
        let a = store.create_agent(" Scout ", 0, "embedded", "m", None).unwrap();
        let b = store.create_agent("scout", 1, "embedded", "m", None).unwrap();
        assert_eq!(a.name, "Scout", "name stored trimmed");
        assert_eq!(store.resolve_agent(&a.id).unwrap().id, a.id);
        assert_eq!(store.resolve_agent(&format!(" {} ", b.id)).unwrap().id, b.id);
        let err = store.resolve_agent("SCOUT").unwrap_err();
        assert!(err.contains(&a.id) && err.contains(&b.id), "{err}");
        assert!(store.resolve_agent("typo").is_err());
        // Rename follows the same rule as create.
        assert!(store.mutate_agent(&a.id, |x| x.name = " -Scout".into()).is_err());
        // Reserved sender names, colon, and another agent's id.
        for reserved in ["Owner", "API", "wake", "Routine", "a:b"] {
            assert!(store.create_agent(reserved, 0, "embedded", "m", None).is_err(), "{reserved}");
        }
        assert!(store.create_agent(&a.id, 0, "embedded", "m", None).is_err());
        assert!(store.mutate_agent(&a.id, |x| x.name = "Owner".into()).is_err());
        // Empty env values are unset, never the current folder.
        assert_eq!(
            Store::default_root_from(Some("".into()), Some("/home/x".into()), None),
            PathBuf::from("/home/x/.ineedspace"));
        assert_eq!(
            Store::default_root_from(Some("  ".into()), Some("".into()),
                Some("C:\\Users\\x".into())),
            PathBuf::from("C:\\Users\\x/.ineedspace"));
    }
}
