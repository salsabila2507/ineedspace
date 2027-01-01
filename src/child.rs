//! Run a short-lived child with a hard deadline and capped output.
//! `Command::output()` waits forever and buffers without bound: a
//! hung voice/CUA/capture/installer command used to wedge its
//! caller (and a flooding one could OOM us). Here stdin is fed on
//! a writer thread, stdout/stderr are drained on reader threads
//! keeping only `cap` bytes each, and at the deadline the child
//! is killed and reaped.

use std::io::{Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct ChildOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True when stdout or stderr exceeded the cap (tail dropped,
    /// child still drained so it never blocks on a full pipe).
    pub truncated: bool,
}

/// Windows: a GUI-subsystem parent has no console, so every
/// console child (cmd shims, npm, curl, PowerShell, plugins)
/// would pop its own black window unless CREATE_NO_WINDOW is
/// set. All our children are piped/null stdio, never interactive
/// console sessions, so suppressing the window loses nothing.
/// No-op elsewhere. Note creation_flags replaces, not ORs:
/// this stays the only place that sets flags on a Command.
pub fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn drain<R: Read + Send + 'static>(mut pipe: R, cap: usize)
    -> std::thread::JoinHandle<(Vec<u8>, bool)>
{
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut truncated = false;
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if kept.len() < cap {
                        let take = (cap - kept.len()).min(n);
                        kept.extend_from_slice(&chunk[..take]);
                        if take < n { truncated = true; }
                    } else {
                        truncated = true;
                    }
                }
            }
        }
        (kept, truncated)
    })
}

/// Spawn `cmd`, feed `stdin` (if any), wait at most `timeout`.
/// On deadline the child is killed; error names the program and
/// the limit so the person knows what hung.
pub fn run_output(
    cmd: &mut Command,
    label: &str,
    stdin: Option<&[u8]>,
    timeout: Duration,
    cap: usize,
) -> Result<ChildOutput, String> {
    let mut child = no_window(cmd)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{label} failed to start: {e}"))?;
    let out_pipe = child.stdout.take().expect("stdout piped");
    let err_pipe = child.stderr.take().expect("stderr piped");
    let out_thread = drain(out_pipe, cap);
    let err_thread = drain(err_pipe, cap);
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
            let _ = pipe.flush();
        });
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{label} did not finish within {}s and was stopped. Check that command on its own, then retry.",
                        timeout.as_secs().max(1)));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{label} failed while running: {e}"));
            }
        }
    };
    let (stdout, out_trunc) = out_thread.join().unwrap_or_default();
    let (stderr, err_trunc) = err_thread.join().unwrap_or_default();
    Ok(ChildOutput {
        status,
        stdout,
        stderr,
        truncated: out_trunc || err_trunc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn hung_child_killed_at_deadline_and_output_capped() {
        let start = Instant::now();
        let err = run_output(
            &mut Command::new("/bin/sh").args(["-c", "exec sleep 10"]),
            "Test command", None, Duration::from_millis(300), 1024,
        ).unwrap_err();
        assert!(err.contains("did not finish"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());

        // Flooding child: kept output capped, still completes.
        let out = run_output(
            &mut Command::new("/bin/sh").args(["-c",
                "i=0; while [ $i -lt 5000 ]; do printf '0123456789'; i=$((i+1)); done"]),
            "Test command", None, Duration::from_secs(10), 4096,
        ).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 4096);
        assert!(out.truncated);

        // stdin is fed and closed.
        let out = run_output(
            &mut Command::new("/bin/cat"), "Test command",
            Some(b"halo"), Duration::from_secs(5), 1024,
        ).unwrap();
        assert_eq!(out.stdout, b"halo");
    }
}
