//! regression: CLI arity is validated before the data folder is
//! created and before any action runs. Extra args must never
//! delete, run, pair, record, or start a turn.
use std::path::PathBuf;
use std::process::{Command, Output};

fn run(root: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ineedspace"))
        .args(args)
        .env("INEEDSPACE_DATA", root)
        .output()
        .unwrap()
}

#[test]
fn cli_arity_errors_exit2_and_create_nothing() {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{}-{}", ineedspace::store::now_ms(), std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for args in [
        vec!["chat"],
        vec!["chat", "clear", "EXTRA"],
        vec!["chat", "threads", "EXTRA"],
        vec!["chat", "open", "x", "EXTRA"],
        vec!["channel", "read", "hunt", "EXTRA"],
        vec!["routine", "delete", "1", "EXTRA"],
        vec!["routine", "list", "EXTRA"],
        vec!["workflow", "run", "wf", "EXTRA"],
        vec!["workflow", "delete", "wf", "EXTRA"],
        vec!["workflow", "list", "EXTRA"],
        vec!["plugins", "list", "EXTRA"],
        vec!["plugins", "call", "onlyname"],
        vec!["outbox", "send", "EXTRA"],
        vec!["voice", "doctor", "EXTRA"],
        vec!["voice", "transcribe"],
        vec!["voice", "speak"],
        vec!["crm", "add", "Cust", "e", "p", "EXTRA"],
        vec!["catalog", "install", "fetch", "EXTRA"],
        vec!["catalog", "pin", "fetch", "1.0", "EXTRA"],
        vec!["cua"],
        vec!["cua", "screenshot", "EXTRA"],
        vec!["cua", "click", "1", "2", "junk", "--yes"],
        vec!["cua", "key", "--yes"],
        vec!["remote"],
        vec!["remote", "pair", "EXTRA"],
        vec!["remote", "redeem"],
        vec!["remote", "approve", "id", "EXTRA"],
        vec!["custom-harness", "list", "EXTRA"],
        vec!["help", "doctor", "EXTRA"],
        vec!["doctor", "--help", "EXTRA"],
        vec!["create", "Third", "embedded", "--help"],
        vec!["mail", "bogus"],
    ] {
        let out = run(&root, &args);
        assert_eq!(out.status.code(), Some(2),
            "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(!root.exists(),
        "usage errors must not create the data folder: {}", root.display());
}
