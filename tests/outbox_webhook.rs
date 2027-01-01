// regression: outbox torn-line/checked rewrite, webhook keep-alive
// no double-send, routine failed-fire retry.
use ineedspace::mailbox;
use ineedspace::store::Store;
use ineedspace::team;
use std::io::{Read, Write};
use std::path::PathBuf;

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
fn outbox_torn_line_never_swallows_or_vanishes() {
    let (store, root) = tmp_store("torn");
    // Crash mid-append: partial line, no trailing newline.
    std::fs::write(root.join("outbox.jsonl"), "{\"adapter\":\"x\",\"to\":\"own").unwrap();
    team::outbox_queue(&store, "regtorn", "owner", "halo").unwrap();
    let items = team::outbox(&store);
    assert_eq!(items.len(), 1, "queued item survives the torn line: {items:?}");
    assert_eq!(items[0].text, "halo");
    // Send (no webhook env: plain failure) rewrites the file.
    // regression: the unterminated torn tail is truncated under
    // the outbox lock at queue time, never terminated into a
    // damaged middle line; the queued item survives and a
    // second queue still works.
    let sent = team::outbox_send(&store);
    assert!(sent[0].status.starts_with("failed"), "{sent:?}");
    let raw = std::fs::read_to_string(root.join("outbox.jsonl")).unwrap();
    assert!(!raw.contains("{\"adapter\":\"x\""), "torn tail truncated: {raw}");
    assert_eq!(team::outbox(&store).len(), 1);
    team::outbox_queue(&store, "regtorn", "owner", "lagi").unwrap();
    assert_eq!(team::outbox(&store).len(), 2);
}

#[test]
fn webhook_keepalive_200_is_sent_once_not_retried() {
    let (store, _root) = tmp_store("keepalive");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = tx.send(());
                // 200 + keep-alive: hold the socket open well
                // past any sane read; a body-reading client
                // would time out and retry (duplicate POST).
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: keep-alive\r\n\r\nhello");
                std::thread::sleep(std::time::Duration::from_secs(4));
            });
        }
    });
    std::env::set_var(
        "INEEDSPACE_WEBHOOK_REGHOOK",
        format!("http://127.0.0.1:{port}/hook#frag"),
    );
    team::outbox_queue(&store, "reghook", "owner", "finding").unwrap();
    let start = std::time::Instant::now();
    let items = team::outbox_send(&store);
    assert_eq!(items[0].status, "sent", "{items:?}");
    assert!(start.elapsed() < std::time::Duration::from_secs(3),
        "must not wait for keep-alive close: {:?}", start.elapsed());
    assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok());
    assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
        "exactly one POST");
    std::env::remove_var("INEEDSPACE_WEBHOOK_REGHOOK");
}

#[test]
fn routine_failed_fire_retries_then_acks() {
    let (store, _root) = tmp_store("routine-retry");
    let r = mailbox::routine_create(&store, "scout", "cek vendor", 1440).unwrap();
    let mut calls = 0;
    let mut runner = |_: &str, _: &str| -> Result<String, String> {
        calls += 1;
        if calls == 1 { Err("agent busy".into()) } else { Ok("done".into()) }
    };
    let out = mailbox::run_due_routines(&store, r.ts_ms + 1441 * 60_000, &mut runner);
    assert_eq!(out.len(), 1);
    assert!(out[0].1.is_err());
    assert_eq!(mailbox::inbox(&store, "scout").len(), 1, "failed delivery unread");
    // Too soon: no retry inside 10 minutes.
    let out = mailbox::run_due_routines(&store, r.ts_ms + 5 * 60_000, &mut runner);
    assert!(out.is_empty(), "retry spaced 10 min: {out:?}");
    // After 10 minutes the same delivery retries and acks.
    let out = mailbox::run_due_routines(&store, r.ts_ms + 11 * 60_000, &mut runner);
    assert_eq!(out.len(), 1, "retry runs: {out:?}");
    assert!(out[0].1.is_ok());
    assert!(mailbox::inbox(&store, "scout").is_empty(), "acked after retry");
    let deliveries = mailbox::events(&store).iter()
        .filter(|e| e.kind == "deliver").count();
    assert_eq!(deliveries, 1, "retry reuses the delivery, no new fire");
}

#[test]
fn routine_retry_caps_and_deleted_never_retries() {
    let (store, _root) = tmp_store("routine-cap");
    let r = mailbox::routine_create(&store, "scout", "cek", 1440).unwrap();
    let mut calls = 0;
    let mut runner = |_: &str, _: &str| -> Result<String, String> {
        calls += 1;
        Err("harness down".into())
    };
    mailbox::run_due_routines(&store, r.ts_ms + 1441 * 60_000, &mut runner);
    for step in 1..=6u128 {
        mailbox::run_due_routines(&store, r.ts_ms + (11 * step) * 60_000, &mut runner);
    }
    assert_eq!(calls, 5, "1 fire + 4 retries, then dead (stays unread)");

    let (store2, _root2) = tmp_store("routine-deleted");
    let r2 = mailbox::routine_create(&store2, "scout", "cek", 1440).unwrap();
    let mut calls2 = 0;
    let mut runner2 = |_: &str, _: &str| -> Result<String, String> {
        calls2 += 1;
        Err("busy".into())
    };
    mailbox::run_due_routines(&store2, r2.ts_ms + 1441 * 60_000, &mut runner2);
    mailbox::routine_delete(&store2, r2.id).unwrap();
    let out = mailbox::run_due_routines(&store2, r2.ts_ms + 11 * 60_000, &mut runner2);
    assert!(out.is_empty(), "deleted routine never retries");
    assert_eq!(calls2, 1);
}

#[test]
fn events_damaged_line_fails_writers_closed() {
    let (store, root) = tmp_store("events-damaged");
    mailbox::deliver(&store, "scout", "hunter", "first").unwrap();
    // Corrupt a middle line (newline-terminated): writers must
    // refuse, not replay around it and duplicate ids.
    let log = root.join("events.jsonl");
    let mut raw = std::fs::read_to_string(&log).unwrap();
    raw.push_str("{damaged line}\n");
    std::fs::write(&log, &raw).unwrap();
    let err = mailbox::deliver(&store, "scout", "hunter", "second")
        .unwrap_err();
    assert!(err.to_string().contains("damaged"), "{err}");
    assert!(mailbox::events_checked(&store).is_err());
    // Torn final append (no newline) is tolerated, next write
    // terminates it and lands whole.
    let (store2, root2) = tmp_store("events-torn");
    mailbox::deliver(&store2, "scout", "hunter", "first").unwrap();
    let log2 = root2.join("events.jsonl");
    let mut raw2 = std::fs::read_to_string(&log2).unwrap();
    raw2.push_str("{\"id\":99,\"kind\":\"deliv");
    std::fs::write(&log2, &raw2).unwrap();
    let ev = mailbox::deliver(&store2, "scout", "hunter", "second").unwrap();
    assert_eq!(ev.id, 2, "torn line never minted an id");
    assert_eq!(mailbox::inbox(&store2, "hunter").len(), 2);
}

#[test]
fn voice_wrapper_does_not_inherit_secrets() {
    std::env::set_var("REG_SECRET", "s3cr3t-value");
    let out = team::run_voice_cmd_with("sh -c env", "x").unwrap();
    assert!(!out.contains("REG_SECRET"), "secret leaked to voice wrapper");
    assert!(!out.contains("s3cr3t-value"));
    assert!(out.contains("PATH="), "PATH still present: {out}");
    std::env::remove_var("REG_SECRET");
}
