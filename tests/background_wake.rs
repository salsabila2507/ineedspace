use ineedspace::mailbox;
use ineedspace::store::Store;
use ineedspace::turn::{background_pass, TurnControl};
use std::path::PathBuf;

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
fn background_pass_wakes_mail_without_gui() {
    let (store, _root) = tmp_store("wake");
    let scout = mock_agent(&store, "Scout");
    mailbox::deliver(&store, "hunter", &scout.id, "cek target ini").unwrap();
    // Routines share this same pass/runner (due-check tested in
    // mailbox unit tests); mail is the wake proven here.
    let control = TurnControl::new();
    let notes = background_pass(&store, &control);
    assert!(
        notes.iter().any(|n| n.contains("Mailbox woke")),
        "{notes:?}"
    );
    // Mail acked after the wake turn: second pass is a no-op.
    assert!(background_pass(&store, &control).is_empty());
    let hist = store.history(&scout.id);
    assert!(
        hist.iter().any(|m| m.text.contains("cek target ini")),
        "wake turn ran on recipient"
    );
}

#[test]
fn cli_background_once_wakes_without_gui() {
    let (store, root) = tmp_store("cli");
    let scout = mock_agent(&store, "Scout");
    mailbox::deliver(&store, "hunter", &scout.id, "halo dari mailbox").unwrap();
    drop(store);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let out = std::process::Command::new(&exe)
        .args(["background", "--once"])
        .env("INEEDSPACE_DATA", &root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text} {}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("Mailbox woke"), "{text}");
    // Unknown option is a usage error, never a silent watcher.
    let out = std::process::Command::new(&exe)
        .args(["background", "--bogus"])
        .env("INEEDSPACE_DATA", &root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    // Help has no side effects.
    let out = std::process::Command::new(&exe)
        .args(["background", "--help"])
        .env("INEEDSPACE_DATA", &root)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("background [--once]"));
}
