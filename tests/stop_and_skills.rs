use ineedspace::acp::AgentEvent;
use ineedspace::store::Store;
use ineedspace::turn::{run_turn, TurnControl, TurnState};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}",
        ineedspace::store::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

fn mock_agent(store: &Store, name: &str) -> ineedspace::store::Agent {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let h = ineedspace::harness::add_custom_harness(
        &store.root,
        &format!("Mock{name}"),
        &format!("{} mock-acp", exe.display()),
    )
    .unwrap();
    store.create_agent(name, 0, &h.id, "m", None).unwrap()
}

#[test]
fn stop_persists_partial_reply_in_history() {
    let (store, _root) = tmp_store("partial");
    let agent = mock_agent(&store, "Scout");
    let control = Arc::new(TurnControl::new());
    let seen_partial = Arc::new(Mutex::new(false));
    let seen2 = seen_partial.clone();
    let c2 = control.clone();
    let store2 = Store::open(&store.root).unwrap();
    let agent2 = agent.clone();
    let start = Instant::now();
    let worker = std::thread::spawn(move || {
        run_turn(&store2, &agent2, "PARTIAL recon", &c2, &mut |ev| {
            if let AgentEvent::Text(t) = ev {
                if t.contains("partial-marker") {
                    *seen2.lock().unwrap() = true;
                }
            }
        })
    });
    // Stop only after the partial chunk actually streamed.
    for _ in 0..200 {
        if *seen_partial.lock().unwrap() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(*seen_partial.lock().unwrap(), "partial streamed");
    assert!(control.request_stop());
    let err = worker.join().unwrap().unwrap_err();
    assert!(err.contains("Stopped by you"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    assert_eq!(control.state(), TurnState::Idle);

    let hist = store.history(&agent.id);
    let partial = hist.iter().find(|m| m.role == "agent" && m.kind == "text")
        .expect("partial reply persisted");
    assert!(partial.text.contains("partial-marker"), "{}", partial.text);
    assert!(partial.text.contains("Partial reply saved"), "{}", partial.text);
    assert!(hist.iter().any(|m| m.role == "system" && m.text.contains("Stopped")),
        "system stop note kept");
}

#[test]
fn per_agent_skill_injected_only_for_that_agent() {
    let (store, _root) = tmp_store("skills");
    let scout = mock_agent(&store, "Scout");
    let hunter = mock_agent(&store, "Hunter");
    let dir = store.agent_dir(&scout.id).join("skills/scout-recon");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), "SCOUT-ONLY-SKILL-26").unwrap();

    let control = TurnControl::new();
    let answer = run_turn(&store, &scout, "halo scout", &control, &mut |_| {}).unwrap();
    assert!(answer.contains("SCOUT-ONLY-SKILL-26"), "{answer}");
    assert!(answer.contains("[skill: null200ok]"), "global skills still apply");

    let answer = run_turn(&store, &hunter, "halo hunter", &control, &mut |_| {}).unwrap();
    assert!(!answer.contains("SCOUT-ONLY-SKILL-26"), "leaked: {answer}");
}
