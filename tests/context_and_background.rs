use ineedspace::mailbox;
use ineedspace::store::Store;
use ineedspace::turn::{run_turn, run_turn_background, PermissionSurface, TurnControl};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}",
        ineedspace::store::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

fn mock_agent(store: &Store) -> ineedspace::store::Agent {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let h = ineedspace::harness::add_custom_harness(
        &store.root,
        "Mock",
        &format!("{} mock-acp", exe.display()),
    )
    .unwrap();
    store.create_agent("Scout", 0, &h.id, "m", None).unwrap()
}

#[test]
fn context_injected_once_per_resumed_session() {
    let (store, _root) = tmp_store("ctx");
    let agent = mock_agent(&store);
    store
        .write_agent_file(&agent.id, "AGENTS.md", "# Scout\nMARKER-AGENTS-25 recon first")
        .unwrap();
    store
        .write_agent_file(&agent.id, "MEMORY.md", "# Memory\nMARKER-MEMORY-25 vendor fixed SSRF")
        .unwrap();
    let control = TurnControl::new();
    control.set_permission_surface(PermissionSurface::Ui);
    let answer = run_turn(&store, &agent, "halo pertama", &control, &mut |_| {}).unwrap();
    assert!(answer.contains("MARKER-AGENTS-25"), "{answer}");
    assert!(answer.contains("MARKER-MEMORY-25"), "{answer}");
    assert!(answer.contains("[skill: null200ok]"), "skills injected");
    assert!(answer.contains("[current message]\nhalo pertama"), "{answer}");
    // Chat history keeps only the person's exact message.
    let hist = store.history(&agent.id);
    assert_eq!(hist[0].text, "halo pertama");

    // Resumed session + unchanged context: not re-sent (no stacking).
    let answer2 = run_turn(&store, &agent, "halo kedua", &control, &mut |_| {}).unwrap();
    assert!(!answer2.contains("MARKER-AGENTS-25"), "{answer2}");
    assert!(answer2.contains("halo kedua"), "{answer2}");

    // Edited MEMORY applies on the next turn.
    store
        .write_agent_file(&agent.id, "MEMORY.md", "# Memory\nMARKER-MEMORY-EDITED")
        .unwrap();
    let answer3 = run_turn(&store, &agent, "halo ketiga", &control, &mut |_| {}).unwrap();
    assert!(answer3.contains("MARKER-MEMORY-EDITED"), "{answer3}");
}

#[test]
fn background_turn_declines_permission_without_modal() {
    let (store, _root) = tmp_store("bg");
    let agent = mock_agent(&store);
    let control = TurnControl::new();
    // GUI modal surface attached, but background origin must decline.
    control.set_permission_surface(PermissionSurface::Ui);
    let start = Instant::now();
    let answer =
        run_turn_background(&store, &agent, "PERMISSION please", &control, &mut |_| {}).unwrap();
    assert!(answer.contains("permission=reject_once"), "{answer}");
    assert!(control.pending_permission().is_none(), "no modal seeded");
    assert!(start.elapsed() < Duration::from_secs(5), "did not block on a person");
}

#[test]
fn stop_cuts_running_turn() {
    let (store, _root) = tmp_store("stop");
    let agent = mock_agent(&store);
    let control = Arc::new(TurnControl::new());
    assert!(!control.request_stop(), "idle stop is a no-op");
    let c2 = control.clone();
    let start = Instant::now();
    let worker = std::thread::spawn(move || {
        run_turn(&store, &agent, "SLOW recon", &c2, &mut |_| {})
    });
    // Wait until running, then Stop.
    for _ in 0..100 {
        if control.state() == ineedspace::turn::TurnState::Running {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(control.request_stop());
    let err = worker.join().unwrap().unwrap_err();
    assert!(err.contains("Stopped by you"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    assert_eq!(control.state(), ineedspace::turn::TurnState::Idle);
    assert!(!control.stop_requested(), "stop flag cleared for next turn");
}

#[test]
fn mailbox_wake_acks_after_success_and_retries_after_window() {
    let (store, _root) = tmp_store("wake");
    mailbox::deliver(&store, "hunter", "scout-1", "cek finding ini").unwrap();
    // Reserved sender cannot be forged; real routine delivery
    // (internal append) is excluded from wake.
    assert!(mailbox::deliver(&store, "routine:9", "scout-1", "x").is_err());
    assert!(mailbox::deliver(&store, "scout-1", "scout-1", "x").is_err());
    let r = mailbox::routine_create(&store, "scout-1", "routine text", 60).unwrap();
    mailbox::fire_routine(&store, &r).unwrap();

    // Failing wake: mail stays unread, routine mail never wakes.
    let now = ineedspace::store::now_ms();
    let mut fail = |_a: &str, _t: &str| -> Result<String, String> { Err("harness down".into()) };
    let out = mailbox::wake_recipients_at(&store, now, &mut fail);
    assert_eq!(out.len(), 1);
    assert!(out[0].1.is_err());
    assert_eq!(mailbox::inbox(&store, "scout-1").len(), 2, "unread kept");

    // Immediate retry is claimed-out (no spin), later retry runs.
    let mut ok = |a: &str, t: &str| -> Result<String, String> {
        assert_eq!(a, "scout-1");
        assert!(t.contains("cek finding ini"), "{t}");
        Ok("done".into())
    };
    assert!(mailbox::wake_recipients_at(&store, now + 1000, &mut ok).is_empty());
    let out = mailbox::wake_recipients_at(&store, now + 601_000, &mut ok);
    assert_eq!(out.len(), 1);
    assert!(out[0].1.is_ok());
    // Woken mail acked; routine delivery remains for its own lane.
    let inbox = mailbox::inbox(&store, "scout-1");
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].from.starts_with("routine:"));
}
