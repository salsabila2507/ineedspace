// regression: headless Stop (state + stop file), background
// watchdog budget, user-stop ack (no mailbox retry).
use ineedspace::mailbox;
use ineedspace::store::Store;
use ineedspace::turn::{request_turn_stop, run_turn, TurnControl, STOPPED_BY_USER};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}", ineedspace::store::now_ms(), std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

fn mock_agent(store: &Store, name: &str) -> ineedspace::store::Agent {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let h = ineedspace::harness::add_custom_harness(
        &store.root, &format!("Mock{name}"),
        &format!("{} mock-acp", exe.display())).unwrap();
    store.create_agent(name, 0, &h.id, "m", None).unwrap()
}

fn wait_state(root: &PathBuf, agent_id: &str) {
    let path = root.join("agents").join(agent_id).join("turn-state.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if path.exists() { return; }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("turn state never appeared at {}", path.display());
}

#[test]
fn cli_stop_stops_background_turn_and_mail_not_retried() {
    let (store, root) = tmp_store("stop");
    let scout = mock_agent(&store, "Scout");
    mailbox::deliver(&store, "hunter", &scout.id, "STALL cek ini").unwrap();
    drop(store);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let bg = std::process::Command::new(&exe)
        .args(["background", "--once"]).env("INEEDSPACE_DATA", &root)
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .spawn().unwrap();
    wait_state(&root, &scout.id);
    let out = std::process::Command::new(&exe)
        .args(["stop", "--agent", "Scout"]).env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert!(out.status.success(),
        "stop: {} {}", String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Stopped"));
    let bg_out = bg.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&bg_out.stdout).to_string();
    assert!(text.contains("Stopped by you"), "bg notes: {text}");
    // User-stopped mail is acked: no retry wake later.
    let store = Store::open(&root).unwrap();
    assert!(mailbox::inbox(&store, &scout.id).is_empty(),
        "user-stopped mail must be acked");
    // State cleaned after the turn ended.
    assert!(!root.join("agents").join(&scout.id)
        .join("turn-state.json").exists());
    // Stopping again is a plain error, exit 1.
    let out = std::process::Command::new(&exe)
        .args(["stop", "--agent", "Scout"]).env("INEEDSPACE_DATA", &root)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn watchdog_cuts_background_turn_and_mail_stays_unread() {
    let (store, root) = tmp_store("watchdog");
    let scout = mock_agent(&store, "Scout");
    mailbox::deliver(&store, "hunter", &scout.id, "STALL lama").unwrap();
    drop(store);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let started = Instant::now();
    let out = std::process::Command::new(&exe)
        .args(["background", "--once"]).env("INEEDSPACE_DATA", &root)
        .env("INEEDSPACE_BG_TURN_TIMEOUT_SECS", "1")
        .output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(25),
        "watchdog must cut the 30s stall");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("watchdog"), "bg notes: {text}");
    let store = Store::open(&root).unwrap();
    assert_eq!(mailbox::inbox(&store, &scout.id).len(), 1,
        "watchdog-stopped mail stays unread for capped retry");
}

#[test]
fn stale_state_cleaned_and_stale_stop_ignored() {
    let (store, root) = tmp_store("stale");
    let scout = mock_agent(&store, "Scout");
    let dir = root.join("agents").join(&scout.id);
    std::fs::write(dir.join("turn-state.json"),
        r#"{"turn_id":"deadbeef","agent_id":"x","origin":"background","pid":1,"started_ms":1,"deadline_ms":0,"heartbeat_ms":1}"#)
        .unwrap();
    let err = request_turn_stop(&store, &scout).unwrap_err();
    assert!(err.contains("No turn is running"), "{err}");
    // regression audit: request_turn_stop must not delete (the
    // next holder may have just written live state); the
    // next turn cleans stale files under its own lock.
    assert!(dir.join("turn-state.json").exists());
    // A stop file bound to some other turn_id must not stop
    // the next real turn.
    std::fs::write(dir.join("turn-stop.json"),
        r#"{"turn_id":"deadbeef","reason":"Stopped by you.","requested_ms":1}"#)
        .unwrap();
    let control = TurnControl::new();
    let mut sink = |_| {};
    let reply = run_turn(&store, &scout, "halo", &control, &mut sink).unwrap();
    assert!(!reply.is_empty());
    assert!(!dir.join("turn-state.json").exists(), "holder cleaned state");
    assert!(!dir.join("turn-stop.json").exists(), "orphan stop cleaned");
}

#[test]
fn user_stopped_wake_acked_watchdog_not() {
    let (store, _root) = tmp_store("ack");
    let scout = mock_agent(&store, "Scout");
    mailbox::deliver(&store, "hunter", &scout.id, "satu").unwrap();
    let mut runner = |_: &str, _: &str| Err(STOPPED_BY_USER.to_string());
    let out = mailbox::wake_recipients(&store, &mut runner);
    assert_eq!(out.len(), 1);
    assert!(mailbox::inbox(&store, &scout.id).is_empty(),
        "user stop acks the delivery");
}
