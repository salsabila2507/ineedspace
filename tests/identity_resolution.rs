//! regression (REA/design lane): identity resolution outside the
//! team API. Duplicate names and typos must fail plainly in the
//! CLI instead of silently picking the first agent or queueing
//! work for an agent that does not exist.
use ineedspace::store::Store;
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
fn cli_identity_resolution_refuses_typos_and_duplicate_names() {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{}-{}",
        ineedspace::store::now_ms(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = Store::open(&root).unwrap();
    let a = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let b = store.create_agent("Scout", 1, "embedded", "m", None).unwrap();
    drop(store);

    // Typo recipient / routine / workflow step: error, no queue.
    for args in [
        vec!["mail", "send", "owner", "TypoAgent", "halo"],
        vec!["routine", "add", "TypoAgent", "60", "cek"],
        vec!["workflow", "add", "wf", "TypoAgent:cek"],
        vec!["mail", "inbox", "TypoAgent"],
    ] {
        let out = run(&root, &args);
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("No agent matching"),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Duplicate name is ambiguous everywhere a selector is taken.
    for args in [
        vec!["chat", "--agent", "Scout", "threads"],
        vec!["mail", "send", "owner", "Scout", "halo"],
        vec!["skills", "list", "--agent", "Scout"],
    ] {
        let out = run(&root, &args);
        assert!(!out.status.success(), "{args:?} must fail");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(err.contains(&a.id) && err.contains(&b.id), "{args:?}: {err}");
    }

    // Exact id still works; name-vs-id self-mail is refused.
    let out = run(&root, &["mail", "send", "owner", &a.id, "halo"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = run(&root, &["mail", "inbox", &a.id]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("halo"));
    let out = run(&root, &["mail", "send", &a.id, &a.id, "loop"]);
    assert!(!out.status.success(), "self-mail by id refused");
    // Unknown sender cannot forge a mailbox identity from the CLI.
    let out = run(&root, &["mail", "send", "SomebodyElse", &a.id, "halo"]);
    assert!(!out.status.success(), "unknown sender refused");

    // Catalog query takes every word, not just the first.
    let out = run(&root, &["catalog", "list", "google", "drive"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("google-drive"), "{text}");
    assert!(!text.contains("google-maps"), "second word must narrow: {text}");
}
