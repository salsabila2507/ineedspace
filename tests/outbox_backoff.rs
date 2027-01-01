// regression: outbox attempts/backoff/retention, damaged-line
// surfacing. Files-cache rows/filter are GUI unit tests.
use ineedspace::store::Store;
use ineedspace::team;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}",
        ineedspace::store::now_ms(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

#[test]
fn backoff_schedule_doubles_to_one_hour_cap() {
    assert_eq!(team::outbox_backoff_ms(1), 30_000);
    assert_eq!(team::outbox_backoff_ms(2), 60_000);
    assert_eq!(team::outbox_backoff_ms(3), 120_000);
    assert_eq!(team::outbox_backoff_ms(7), 1_920_000);
    assert_eq!(team::outbox_backoff_ms(8), 3_600_000);
    assert_eq!(team::outbox_backoff_ms(100), 3_600_000);
}

#[test]
fn failed_post_backs_off_force_retries_config_failure_does_not() {
    let (store, _root) = tmp_store("backoff");
    // Config failure first: no attempt, no backoff, so fixing
    // the env retries immediately (reg behavior kept).
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGHOOK");
    team::outbox_queue(&store, "reghook", "owner", "finding").unwrap();
    let items = team::outbox_send(&store);
    assert!(items[0].status.starts_with("failed"), "{items:?}");
    assert_eq!(items[0].attempts, 0, "config failure is not an attempt");
    assert_eq!(items[0].next_retry_ms, 0);

    // Webhook answers 500 twice, then 200. Count POSTs.
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits2 = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let n = hits2.fetch_add(1, Ordering::SeqCst) + 1;
            // Read the whole request before replying; closing
            // with unread data resets the connection and the
            // client sees Broken pipe instead of the status.
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(m) => {
                        data.extend_from_slice(&buf[..m]);
                        if String::from_utf8_lossy(&data).contains("finding") {
                            let _ = s.set_read_timeout(Some(
                                std::time::Duration::from_millis(200)));
                            let mut extra = [0u8; 4096];
                            loop { match s.read(&mut extra) {
                                Ok(0) | Err(_) => break, Ok(_) => {} } }
                            break;
                        }
                    }
                }
            }
            let code = if n >= 3 { 200 } else { 500 };
            let _ = write!(s,
                "HTTP/1.1 {code} X\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    std::env::set_var("INEEDSPACE_WEBHOOK_REGHOOK",
        format!("http://127.0.0.1:{port}/hook"));

    let items = team::outbox_send(&store);
    assert!(items[0].status.contains("HTTP 500"), "{items:?}");
    assert_eq!(items[0].attempts, 1);
    assert!(items[0].next_retry_ms > ineedspace::store::now_ms(),
        "backoff window set: {items:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Inside the window a plain send must not POST again.
    let items = team::outbox_send(&store);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "backoff blocks resend");
    assert_eq!(items[0].attempts, 1);

    // --force is the person's override.
    let items = team::outbox_send_force(&store);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "force retries now");
    assert_eq!(items[0].attempts, 2);
    assert!(items[0].status.contains("HTTP 500"), "{items:?}");

    let items = team::outbox_send_force(&store);
    assert_eq!(items[0].status, "sent", "{items:?}");
    assert_eq!(items[0].attempts, 3);
    assert!(items[0].sent_ms > 0, "sent stamp recorded");
    assert_eq!(items[0].next_retry_ms, 0);
    // Persisted, not just returned.
    let stored = team::outbox(&store);
    assert_eq!(stored[0].attempts, 3);
    assert_eq!(stored[0].status, "sent");
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGHOOK");
}

#[test]
fn sent_retention_prunes_old_and_over_cap_keeps_undelivered() {
    let (store, root) = tmp_store("retention");
    let now = ineedspace::store::now_ms();
    let day = 24 * 3600 * 1000u128;
    let mut lines = String::new();
    // Legacy sent line (no reg fields), 40 days old: pruned
    // via ts_ms fallback.
    lines += &format!(
        "{{\"adapter\":\"old\",\"to\":\"o\",\"text\":\"ancient\",\"ts_ms\":{},\"status\":\"sent\"}}\n",
        now - 40 * day);
    // 205 recent sent: keep newest 200.
    for n in 0..205u128 {
        lines += &format!(
            "{{\"adapter\":\"bulk\",\"to\":\"o\",\"text\":\"m{n}\",\"ts_ms\":{},\"status\":\"sent\",\"attempts\":1,\"next_retry_ms\":0,\"sent_ms\":{}}}\n",
            now - 1000 + n, now - 1000 + n);
    }
    // Undelivered never pruned, however old.
    lines += &format!(
        "{{\"adapter\":\"regnone\",\"to\":\"o\",\"text\":\"still queued\",\"ts_ms\":{},\"status\":\"queued\"}}\n",
        now - 90 * day);
    lines += &format!(
        "{{\"adapter\":\"regnone\",\"to\":\"o\",\"text\":\"still failed\",\"ts_ms\":{},\"status\":\"failed: down\",\"attempts\":9,\"next_retry_ms\":0,\"sent_ms\":0}}\n",
        now - 90 * day);
    std::fs::write(root.join("outbox.jsonl"), lines).unwrap();
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGNONE");
    let items = team::outbox_send(&store);
    let sent: Vec<_> = items.iter().filter(|i| i.status == "sent").collect();
    assert_eq!(sent.len(), 200, "sent capped at newest 200");
    assert!(!items.iter().any(|i| i.text == "ancient"), "old sent pruned");
    assert!(!items.iter().any(|i| i.text == "m0"), "oldest over cap pruned");
    assert!(items.iter().any(|i| i.text == "m204"), "newest kept");
    assert!(items.iter().any(|i| i.text == "still queued"),
        "queued kept however old: {items:?}");
    assert!(items.iter().any(|i| i.text == "still failed"),
        "failed kept however old");
    // Prune persisted to disk.
    assert_eq!(team::outbox(&store).len(), items.len());
}

#[test]
fn damaged_lines_surface_in_list_and_cli() {
    let (store, root) = tmp_store("raw");
    std::fs::write(root.join("outbox.jsonl"),
        "{\"adapter\":\"x\",\"to\":\"own\n").unwrap();
    team::outbox_queue(&store, "regraw", "owner", "halo").unwrap();
    let raw = team::outbox_raw_lines(&store);
    assert_eq!(raw.len(), 1, "{raw:?}");
    assert!(raw[0].contains("\"own"), "{raw:?}");
    drop(store);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let out = std::process::Command::new(&exe)
        .args(["outbox", "list"])
        .env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(1),
        "damaged queue is not a clean list");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[damaged]"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("halo"), "{stdout}");
    // send --bogus is a usage error, never a send.
    let out = std::process::Command::new(&exe)
        .args(["outbox", "send", "--bogus"])
        .env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn identical_twins_do_not_swap_outcomes() {
    // One twin in backoff (not due), one queued (due), same
    // adapter/to/text/ts. The due one sends; merge must mark
    // THAT record sent, not the first twin (regression audit).
    let (store, root) = tmp_store("twin");
    let now = ineedspace::store::now_ms();
    let lines = format!(
        "{{\"adapter\":\"regtwin\",\"to\":\"o\",\"text\":\"same\",\"ts_ms\":{now},\"status\":\"failed: HTTP 500\",\"attempts\":3,\"next_retry_ms\":{},\"sent_ms\":0}}\n\
         {{\"adapter\":\"regtwin\",\"to\":\"o\",\"text\":\"same\",\"ts_ms\":{now},\"status\":\"queued\",\"attempts\":0,\"next_retry_ms\":0,\"sent_ms\":0}}\n",
        now + 3_600_000);
    std::fs::write(root.join("outbox.jsonl"), lines).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(200)));
            let mut extra = [0u8; 4096];
            loop { match s.read(&mut extra) { Ok(0) | Err(_) => break, Ok(_) => {} } }
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    std::env::set_var("INEEDSPACE_WEBHOOK_REGTWIN",
        format!("http://127.0.0.1:{port}/hook"));
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGTWIN");
    assert_eq!(items.len(), 2, "{items:?}");
    assert!(items[0].status.starts_with("failed"),
        "backoff twin untouched: {items:?}");
    assert_eq!(items[0].attempts, 3);
    assert_eq!(items[1].status, "sent", "due twin sent: {items:?}");
    assert_eq!(items[1].attempts, 1);
    let stored = team::outbox(&store);
    assert_eq!(stored[1].status, "sent", "persisted on right twin");
}

#[test]
fn invalid_url_is_config_not_attempt() {
    let (store, _root) = tmp_store("badurl");
    std::env::set_var("INEEDSPACE_WEBHOOK_REGBAD",
        "http://exa mple.com/hook");
    team::outbox_queue(&store, "regbad", "owner", "x").unwrap();
    let items = team::outbox_send(&store);
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGBAD");
    assert!(items[0].status.contains("invalid characters"), "{items:?}");
    assert_eq!(items[0].attempts, 0, "config error not an attempt");
    assert_eq!(items[0].next_retry_ms, 0, "no backoff for config");
}

#[test]
fn remote_stop_burns_outstanding_pairing_code() {
    let (store, _root) = tmp_store("stop-burn");
    let pair = ineedspace::extras::remote_pair_create(&store).unwrap();
    ineedspace::extras::remote_stream_stop(&store).unwrap();
    assert!(!ineedspace::extras::remote_pair_redeem(&store, &pair.code),
        "code burned by stop, not redeemable into a new session");
    // A fresh pair after stop still works.
    let pair2 = ineedspace::extras::remote_pair_create(&store).unwrap();
    assert!(ineedspace::extras::remote_pair_redeem(&store, &pair2.code));
    ineedspace::extras::remote_stream_stop(&store).unwrap();
    assert!(!ineedspace::extras::remote_paired(&store));
}
