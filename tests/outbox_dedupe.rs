// regression: outbox stable dedupe id, per-item persist,
// dead-letter + retry, Retry-After, queue cap.
use ineedspace::store::Store;
use ineedspace::team;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}",
        ineedspace::store::now_ms(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

/// One-shot webhook: captures requests, replies from `codes`
/// (last repeats), optional Retry-After seconds per reply.
fn webhook(
    codes: Vec<u16>,
    retry_after: Option<u64>,
) -> (u16, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let (r2, h2) = (reqs.clone(), hits.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let n = h2.fetch_add(1, Ordering::SeqCst);
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(300)));
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(m) => {
                        data.extend_from_slice(&buf[..m]);
                        let text = String::from_utf8_lossy(&data).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let len: usize = head.lines()
                                .find_map(|l| l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok()))
                                .unwrap_or(0);
                            if body.len() >= len { break; }
                        }
                    }
                }
            }
            r2.lock().unwrap()
                .push(String::from_utf8_lossy(&data).to_string());
            let code = codes.get(n).or(codes.last()).copied().unwrap_or(200);
            let ra = retry_after
                .map(|s| format!("Retry-After: {s}\r\n"))
                .unwrap_or_default();
            let _ = write!(s,
                "HTTP/1.1 {code} X\r\n{ra}Content-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    (port, reqs, hits)
}

#[test]
fn queue_mints_stable_id_sent_as_header_and_payload() {
    let (store, _root) = tmp_store("id");
    let a = team::outbox_queue(&store, "regid", "owner", "satu").unwrap();
    let b = team::outbox_queue(&store, "regid", "owner", "dua").unwrap();
    assert_eq!(a.id.len(), 32, "minted id: {a:?}");
    assert!(a.id.bytes().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a.id, b.id, "ids unique per message");
    let (port, reqs, _hits) = webhook(vec![500, 200], None);
    std::env::set_var("INEEDSPACE_WEBHOOK_REGID",
        format!("http://127.0.0.1:{port}/hook"));
    // First item fails, second (same run) succeeds.
    let items = team::outbox_send(&store);
    assert!(items[0].status.contains("HTTP 500"), "{items:?}");
    assert_eq!(items[1].status, "sent");
    // Retry keeps the SAME id (receiver dedupe key).
    let items = team::outbox_send_force(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGID");
    assert_eq!(items[0].status, "sent");
    assert_eq!(items[0].id, a.id, "id stable across attempts");
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    for (req, id) in reqs.iter().zip([&a.id, &b.id, &a.id]) {
        assert!(req.contains(&format!("Idempotency-Key: {id}")),
            "header carries id: {req}");
        assert!(req.contains(&format!("\"id\":\"{id}\"")),
            "payload carries id: {req}");
    }
}

#[test]
fn legacy_and_duplicate_ids_migrated_before_post() {
    let (store, root) = tmp_store("legacy");
    let now = ineedspace::store::now_ms();
    // Two legacy twins (no id) + one duplicated hand id.
    let lines = format!(
        "{{\"adapter\":\"regleg\",\"to\":\"o\",\"text\":\"same\",\"ts_ms\":{now},\"status\":\"queued\"}}\n\
         {{\"adapter\":\"regleg\",\"to\":\"o\",\"text\":\"same\",\"ts_ms\":{now},\"status\":\"queued\"}}\n\
         {{\"id\":\"dupdupdup1\",\"adapter\":\"regleg\",\"to\":\"o\",\"text\":\"x\",\"ts_ms\":{now},\"status\":\"queued\"}}\n\
         {{\"id\":\"dupdupdup1\",\"adapter\":\"regleg\",\"to\":\"o\",\"text\":\"y\",\"ts_ms\":{now},\"status\":\"queued\"}}\n");
    std::fs::write(root.join("outbox.jsonl"), lines).unwrap();
    let (port, reqs, _hits) = webhook(vec![200], None);
    std::env::set_var("INEEDSPACE_WEBHOOK_REGLEG",
        format!("http://127.0.0.1:{port}/hook"));
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGLEG");
    assert!(items.iter().all(|i| i.status == "sent"), "{items:?}");
    let ids: std::collections::HashSet<&str> =
        items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), 4, "every message its own dedupe id: {items:?}");
    assert_eq!(items[2].id, "dupdupdup1", "first valid id kept");
    assert_ne!(items[3].id, "dupdupdup1", "duplicate reassigned");
    // Persisted, and the wire ids match the stored ids.
    let stored = team::outbox(&store);
    assert_eq!(stored.iter().map(|i| &i.id).collect::<Vec<_>>(),
        items.iter().map(|i| &i.id).collect::<Vec<_>>());
    let reqs = reqs.lock().unwrap();
    for (req, item) in reqs.iter().zip(items.iter()) {
        assert!(req.contains(&format!("Idempotency-Key: {}", item.id)), "{req}");
    }
}

#[test]
fn crashed_sending_claim_resumes_with_same_id() {
    let (store, root) = tmp_store("sending");
    let now = ineedspace::store::now_ms();
    // Crash during POST left this claim behind.
    std::fs::write(root.join("outbox.jsonl"), format!(
        "{{\"id\":\"crashedclaim1\",\"adapter\":\"regsend\",\"to\":\"o\",\"text\":\"halo\",\"ts_ms\":{now},\"status\":\"sending\",\"attempts\":1,\"next_retry_ms\":0,\"sent_ms\":0}}\n"))
        .unwrap();
    let (port, reqs, _hits) = webhook(vec![200], None);
    std::env::set_var("INEEDSPACE_WEBHOOK_REGSEND",
        format!("http://127.0.0.1:{port}/hook"));
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGSEND");
    assert_eq!(items[0].status, "sent", "{items:?}");
    assert_eq!(items[0].attempts, 2, "resume counts as an attempt");
    let reqs = reqs.lock().unwrap();
    assert!(reqs[0].contains("Idempotency-Key: crashedclaim1"),
        "same dedupe id after crash: {}", reqs[0]);
}

#[test]
fn outcome_persisted_per_item_before_next_post() {
    let (store, root) = tmp_store("peritem");
    team::outbox_queue(&store, "regper", "owner", "first").unwrap();
    team::outbox_queue(&store, "regper", "owner", "second").unwrap();
    // Server snapshots the queue file at each request: at the
    // first POST the claim must already be on disk (sending),
    // at the second POST the first outcome must be saved.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let snaps = Arc::new(Mutex::new(Vec::new()));
    let s2 = snaps.clone();
    let file = root.join("outbox.jsonl");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 4096];
            let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(300)));
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(m) => {
                        if String::from_utf8_lossy(&buf[..m]).contains("first")
                            || String::from_utf8_lossy(&buf[..m]).contains("second") {
                            let mut extra = [0u8; 4096];
                            loop { match s.read(&mut extra) {
                                Ok(0) | Err(_) => break, Ok(_) => {} } }
                            break;
                        }
                    }
                }
            }
            s2.lock().unwrap()
                .push(std::fs::read_to_string(&file).unwrap_or_default());
            let _ = write!(s,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    std::env::set_var("INEEDSPACE_WEBHOOK_REGPER",
        format!("http://127.0.0.1:{port}/hook"));
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGPER");
    assert!(items.iter().all(|i| i.status == "sent"), "{items:?}");
    let snaps = snaps.lock().unwrap();
    assert_eq!(snaps.len(), 2);
    assert!(snaps[0].contains("\"status\":\"sending\""),
        "claim persisted before first POST: {}", snaps[0]);
    assert!(snaps[1].contains("\"status\":\"sent\""),
        "first outcome persisted before second POST: {}", snaps[1]);
}

#[test]
fn dead_letter_after_max_attempts_retry_revives() {
    let (store, root) = tmp_store("dead");
    let now = ineedspace::store::now_ms();
    std::fs::write(root.join("outbox.jsonl"), format!(
        "{{\"id\":\"deadbeefdead1\",\"adapter\":\"regdead\",\"to\":\"o\",\"text\":\"x\",\"ts_ms\":{now},\"status\":\"failed: webhook answered HTTP 500\",\"attempts\":9,\"next_retry_ms\":0,\"sent_ms\":0}}\n"))
        .unwrap();
    let (port, _reqs, hits) = webhook(vec![500, 200], None);
    std::env::set_var("INEEDSPACE_WEBHOOK_REGDEAD",
        format!("http://127.0.0.1:{port}/hook"));
    let items = team::outbox_send(&store);
    assert_eq!(items[0].attempts, 10);
    assert!(items[0].status.starts_with("dead:"), "{items:?}");
    assert!(items[0].status.contains("outbox retry deadbeefdead1"),
        "dead status names the revive path: {items:?}");
    // Plain and force send both leave dead alone.
    team::outbox_send(&store);
    team::outbox_send_force(&store);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "dead never auto-retries");
    // Ambiguous/short prefix refused; unique prefix revives.
    assert!(team::outbox_retry(&store, "dead").is_err());
    let revived = team::outbox_retry(&store, "deadbeef").unwrap();
    assert_eq!(revived.status, "queued");
    assert_eq!(revived.attempts, 0, "revive resets attempt count");
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGDEAD");
    assert_eq!(items[0].status, "sent", "{items:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    // Sent items cannot be retried.
    assert!(team::outbox_retry(&store, "deadbeefdead1").is_err());
}

#[test]
fn retry_after_header_extends_backoff() {
    let (store, _root) = tmp_store("retryafter");
    team::outbox_queue(&store, "regra", "owner", "x").unwrap();
    let (port, _reqs, _hits) = webhook(vec![429], Some(120));
    std::env::set_var("INEEDSPACE_WEBHOOK_REGRA",
        format!("http://127.0.0.1:{port}/hook"));
    let before = ineedspace::store::now_ms();
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGRA");
    assert!(items[0].status.contains("HTTP 429"), "{items:?}");
    assert!(items[0].status.contains("Retry-After 120s"), "{items:?}");
    assert!(items[0].next_retry_ms >= before + 119_000,
        "receiver backoff honored over 30s default: {items:?}");
}

#[cfg(unix)]
#[test]
fn https_curl_carries_id_and_retry_after() {
    use std::os::unix::fs::PermissionsExt;
    let (store, root) = tmp_store("curl");
    let script = root.join("mock-curl.sh");
    let argv_file = root.join("curl-argv.txt");
    let body_file = root.join("curl-body.txt");
    // Mock curl: record argv + payload, dump a 429 head with
    // Retry-After to stdout (like -D -), then the -w code.
    std::fs::write(&script, format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncat > {}\nprintf 'HTTP/1.1 429 X\\r\\nRetry-After: 90\\r\\n\\r\\n429'\n",
        argv_file.display(), body_file.display())).unwrap();
    std::fs::set_permissions(&script,
        std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("INEEDSPACE_CURL", &script);
    std::env::set_var("INEEDSPACE_WEBHOOK_REGCURL",
        "https://hooks.example.com/services/x");
    let queued = team::outbox_queue(&store, "regcurl", "owner", "x").unwrap();
    let before = ineedspace::store::now_ms();
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_CURL");
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGCURL");
    assert!(items[0].status.contains("HTTP 429"), "{items:?}");
    assert!(items[0].next_retry_ms >= before + 89_000, "{items:?}");
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains(&format!("Idempotency-Key: {}", queued.id)),
        "curl header carries id: {argv}");
    assert!(!argv.contains("hooks.example.com"),
        "webhook URL still not in argv: {argv}");
    let body = std::fs::read_to_string(&body_file).unwrap();
    assert!(body.contains(&format!("\"id\":\"{}\"", queued.id)), "{body}");
}

#[test]
fn queue_cap_refuses_beyond_max_undelivered() {
    let (store, root) = tmp_store("cap");
    let now = ineedspace::store::now_ms();
    let mut lines = String::new();
    for n in 0..team::OUTBOX_QUEUE_MAX {
        lines += &format!(
            "{{\"id\":\"cap{n:08}\",\"adapter\":\"x\",\"to\":\"o\",\"text\":\"m\",\"ts_ms\":{now},\"status\":\"queued\"}}\n");
    }
    std::fs::write(root.join("outbox.jsonl"), lines).unwrap();
    let err = team::outbox_queue(&store, "regcap", "owner", "x")
        .unwrap_err();
    assert!(err.to_string().contains("queue is full"), "{err}");
    // Sent receipts do not count against the cap.
    let mut lines = String::new();
    for n in 0..team::OUTBOX_QUEUE_MAX {
        lines += &format!(
            "{{\"id\":\"cap{n:08}\",\"adapter\":\"x\",\"to\":\"o\",\"text\":\"m\",\"ts_ms\":{now},\"status\":\"sent\",\"sent_ms\":{now}}}\n");
    }
    std::fs::write(root.join("outbox.jsonl"), lines).unwrap();
    assert!(team::outbox_queue(&store, "regcap", "owner", "x").is_ok());
}

#[test]
fn cli_list_shows_id_and_retry_round_trip() {
    let (store, root) = tmp_store("cli");
    let now = ineedspace::store::now_ms();
    std::fs::write(root.join("outbox.jsonl"), format!(
        "{{\"id\":\"clidead00001\",\"adapter\":\"regcli\",\"to\":\"o\",\"text\":\"x\",\"ts_ms\":{now},\"status\":\"dead: HTTP 500 after 10 attempts\",\"attempts\":10,\"next_retry_ms\":0,\"sent_ms\":0}}\n"))
        .unwrap();
    drop(store);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let out = std::process::Command::new(&exe)
        .args(["outbox", "list"])
        .env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[clidead00001] [dead:"), "{stdout}");
    let out = std::process::Command::new(&exe)
        .args(["outbox", "retry", "clidead0"])
        .env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(0),
        "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("requeued clidead00001"));
    // Retry arity is a usage error, never a send.
    let out = std::process::Command::new(&exe)
        .args(["outbox", "retry"])
        .env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn retry_after_wait_does_not_dead_letter() {
    let (store, root) = tmp_store("radead");
    let now = ineedspace::store::now_ms();
    std::fs::write(root.join("outbox.jsonl"), format!(
        "{{\"id\":\"radead000001\",\"adapter\":\"regradead\",\"to\":\"o\",\"text\":\"x\",\"ts_ms\":{now},\"status\":\"failed: webhook answered HTTP 429\",\"attempts\":9,\"next_retry_ms\":0,\"sent_ms\":0}}\n"))
        .unwrap();
    let (port, _reqs, hits) = webhook(vec![429, 200], Some(1));
    std::env::set_var("INEEDSPACE_WEBHOOK_REGRADEAD",
        format!("http://127.0.0.1:{port}/hook"));
    let items = team::outbox_send(&store);
    assert_eq!(items[0].attempts, 10);
    assert!(items[0].status.starts_with("failed:"),
        "server wait is not poison: {items:?}");
    // Next send must not convert it to dead either; force
    // retries and the webhook now answers 200.
    let items = team::outbox_send_force(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGRADEAD");
    assert_eq!(items[0].status, "sent", "{items:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[test]
fn byte_cap_and_unreadable_list_surface() {
    let (store, root) = tmp_store("bytes");
    // One damaged line past the byte cap: queue refuses
    // instead of appending toward the read cap.
    std::fs::write(root.join("outbox.jsonl"),
        "x".repeat(team::OUTBOX_MAX_BYTES + 1)).unwrap();
    let err = team::outbox_queue(&store, "regbytes", "owner", "x")
        .unwrap_err();
    assert!(err.to_string().contains("bytes"), "{err}");
    // Unreadable queue (a directory in its place): list is
    // an error, never an empty clean list.
    std::fs::remove_file(root.join("outbox.jsonl")).unwrap();
    std::fs::create_dir(root.join("outbox.jsonl")).unwrap();
    assert!(team::outbox_list_checked(&store).is_err());
    drop(store);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let out = std::process::Command::new(&exe)
        .args(["outbox", "list"])
        .env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("could not be read"));
}
