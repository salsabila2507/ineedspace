// regression: events enforcement checked, symlink/FIFO append guard,
// claim cap + liveness, turn/delete lock order.
use ineedspace::mailbox;
use ineedspace::store::{Message, Store};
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

fn msg(text: &str) -> Message {
    Message {
        role: "user".into(),
        kind: "text".into(),
        text: text.into(),
        ts_ms: 1,
    }
}

#[cfg(unix)]
#[test]
fn append_logs_refuse_symlink_and_fifo() {
    let (store, root) = tmp_store("append-guard");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let victim = root.join("victim.txt");
    std::fs::write(&victim, "keep me\n").unwrap();

    // chat.jsonl symlink: append must error, target untouched.
    let chat = store.chat_path(&a.id);
    std::os::unix::fs::symlink(&victim, &chat).unwrap();
    assert!(store.append_message(&a.id, &msg("secret")).is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    std::fs::remove_file(&chat).unwrap();
    store.append_message(&a.id, &msg("hello")).unwrap();
    assert_eq!(store.history(&a.id).len(), 1);

    // events.jsonl symlink: deliver must error, target untouched.
    let events = root.join("events.jsonl");
    std::os::unix::fs::symlink(&victim, &events).unwrap();
    assert!(mailbox::deliver(&store, "scout", "hunter", "hi").is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    std::fs::remove_file(&events).unwrap();

    // outbox.jsonl symlink: queue must error, target untouched.
    let outbox = root.join("outbox.jsonl");
    std::os::unix::fs::symlink(&victim, &outbox).unwrap();
    assert!(ineedspace::team::outbox_queue(&store, "hook", "x", "hi").is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    std::fs::remove_file(&outbox).unwrap();

    // FIFO at events.jsonl: deliver returns an error instead of
    // hanging forever holding events.lock.
    let status = std::process::Command::new("mkfifo")
        .arg(&events)
        .status()
        .unwrap();
    assert!(status.success());
    let (tx, rx) = std::sync::mpsc::channel();
    let root2 = root.clone();
    std::thread::spawn(move || {
        let store = Store::open(&root2).unwrap();
        let _ = tx.send(mailbox::deliver(&store, "scout", "hunter", "hi").is_err());
    });
    let refused = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("FIFO append must not hang");
    assert!(refused);
    std::fs::remove_file(&events).unwrap();
}

#[test]
fn damaged_delete_line_never_resurrects_routine_or_workflow() {
    let (store, root) = tmp_store("damaged-delete");
    let r = mailbox::routine_create(&store, "scout", "cek", 60).unwrap();
    mailbox::routine_delete(&store, r.id).unwrap();
    mailbox::workflow_create(&store, "flow", vec![mailbox::WorkflowStep {
        agent: "scout".into(),
        prompt: "steps".into(),
    }])
    .unwrap();
    mailbox::workflow_delete(&store, "flow").unwrap();
    // Damage both delete lines (terminated, so not a torn tail):
    // the lossy display reader would hide them and report both
    // live; enforcement must fail closed instead.
    let path = root.join("events.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    let damaged: String = text
        .lines()
        .map(|l| {
            if l.contains("routine_delete") || l.contains("workflow_delete") {
                "{damaged".to_string()
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&path, damaged).unwrap();
    assert!(mailbox::events_checked(&store).is_err());
    assert!(mailbox::fire_routine(&store, &r).is_err());
    assert!(mailbox::routine_delete(&store, r.id).is_err());
    assert!(mailbox::workflow_delete(&store, "flow").is_err());
    let ran = std::cell::Cell::new(false);
    let mut runner = |_: &str, _: &str| {
        ran.set(true);
        Ok("done".to_string())
    };
    assert!(mailbox::workflow_run(&store, "flow", &mut runner).is_err());
    assert!(!ran.get(), "deleted workflow must not run from a damaged log");
    let out = mailbox::run_due_routines(
        &store,
        ineedspace::store::now_ms() + 999_999_999,
        &mut runner,
    );
    assert!(out.is_empty(), "damaged log fires nothing: {out:?}");
    assert!(!ran.get());
}

#[test]
fn claim_due_caps_at_four_and_deleted_after_claim_never_runs() {
    let (store, _root) = tmp_store("claim-cap");
    let mut ids = Vec::new();
    for i in 0..7 {
        let r = mailbox::routine_create(&store, "scout", &format!("cek {i}"), 60)
            .unwrap();
        ids.push(r.id);
    }
    let now = ineedspace::store::now_ms() + 61 * 60_000;
    let mut ran = 0;
    let mut runner = |_: &str, _: &str| {
        ran += 1;
        Ok("done".to_string())
    };
    let out = mailbox::run_due_routines(&store, now, &mut runner);
    assert_eq!(out.len(), 4, "one poll claims at most 4 routines");
    assert_eq!(ran, 4);

    // Delete-after-claim: first runner deletes the second
    // claimed routine; its turn must never execute.
    let (store2, _root2) = tmp_store("claim-liveness");
    let r1 = mailbox::routine_create(&store2, "scout", "first", 60).unwrap();
    let r2 = mailbox::routine_create(&store2, "scout", "second", 60).unwrap();
    let mut prompts: Vec<String> = Vec::new();
    let mut runner2 = |_: &str, prompt: &str| {
        prompts.push(prompt.to_string());
        if prompts.len() == 1 {
            mailbox::routine_delete(&store2, r2.id).unwrap();
        }
        Ok("done".to_string())
    };
    let out2 = mailbox::run_due_routines(&store2, now, &mut runner2);
    // regression claim-one-run-one: r2 is deleted before it is
    // ever claimed, so it does not even enter the results.
    assert_eq!(out2.len(), 1);
    assert_eq!(prompts.len(), 1, "deleted routine ran: {prompts:?}");
    let _ = r1;
}

#[test]
fn delete_refuses_while_turn_lock_held() {
    let (store, _root) = tmp_store("delete-lock");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let lock = ineedspace::store::FileLock::acquire(
        &store.agent_dir(&a.id).join("turn.lock"),
    )
    .unwrap();
    let err = store.delete_agent(&a.id, true).unwrap_err();
    assert!(err.to_string().contains("running"), "{err}");
    assert!(
        store.agents_checked().unwrap().iter().any(|x| x.id == a.id),
        "roster changed under a live turn"
    );
    drop(lock);
    store.delete_agent(&a.id, true).unwrap();
    assert!(store.agents_checked().unwrap().is_empty());
    assert!(!store.agent_dir(&a.id).exists(), "purge left the folder");
}

#[cfg(unix)]
#[test]
fn context_and_image_symlinks_yield_nothing() {
    let (store, root) = tmp_store("context-link");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let outside = root.join("outside.md");
    std::fs::write(&outside, "OUTSIDE SECRET").unwrap();
    let agents_md = store.agent_dir(&a.id).join("AGENTS.md");
    std::fs::remove_file(&agents_md).unwrap();
    std::os::unix::fs::symlink(&outside, &agents_md).unwrap();
    assert_eq!(store.read_agent_file(&a.id, "AGENTS.md"), "");
    assert_eq!(store.read_agent_file_head(&a.id, "AGENTS.md", 4096), "");

    // Image symlink inside attachments/ pointing out: no block.
    let attach_dir = store.agent_dir(&a.id).join("attachments");
    std::fs::create_dir_all(&attach_dir).unwrap();
    let png_outside = root.join("shot.png");
    std::fs::write(&png_outside, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        .unwrap();
    let link = attach_dir.join("shot.png");
    std::os::unix::fs::symlink(&png_outside, &link).unwrap();
    let prompt = format!("lihat\n[attached files]\n{}", link.display());
    assert!(
        ineedspace::turn::image_attachments(&store, &a, &prompt).is_empty(),
        "symlinked image must not inline"
    );
}

#[test]
fn torn_tail_truncated_not_bricked_and_never_acts() {
    let (store, root) = tmp_store("torn-tail");
    let ev = mailbox::deliver(&store, "scout", "hunter", "first").unwrap();
    let path = root.join("events.jsonl");
    // Torn ack prefix that still parses as ack for a different
    // id, no trailing newline: must never act, and the next
    // appends must truncate it instead of terminating it into
    // a damaged middle line that bricks every later writer.
    let torn = format!(
        "{{\"id\":99,\"kind\":\"ack\",\"from\":\"hunter\",\"to\":\"\",\"text\":\"{}\",\"ts_ms\":1,\"every_minutes\":0}}",
        ev.id
    );
    let mut raw = std::fs::read(&path).unwrap();
    raw.extend_from_slice(torn.as_bytes());
    std::fs::write(&path, &raw).unwrap();
    assert_eq!(mailbox::inbox_checked(&store, "hunter").unwrap().len(), 1,
        "unterminated ack must not ack");
    mailbox::deliver(&store, "scout", "hunter", "second").unwrap();
    mailbox::deliver(&store, "scout", "hunter", "third").unwrap();
    mailbox::ack(&store, "hunter", ev.id).unwrap();
    assert!(mailbox::events_checked(&store).is_ok());
    assert!(mailbox::compact(&store).is_ok());
    assert_eq!(mailbox::inbox_checked(&store, "hunter").unwrap().len(), 2);
}

#[test]
fn semantic_damage_and_invalid_utf8_fail_checked() {
    let (store, root) = tmp_store("semantic");
    let ev = mailbox::deliver(&store, "scout", "hunter", "hi").unwrap();
    mailbox::ack(&store, "hunter", ev.id).unwrap();
    let path = root.join("events.jsonl");
    let good = std::fs::read_to_string(&path).unwrap();
    // Valid JSON, broken ack reference: checked readers error
    // instead of resurrecting the mail.
    let bad = good.replace(
        &format!("\"text\":\"{}\"", ev.id),
        "\"text\":\"x\"",
    );
    assert_ne!(bad, good);
    std::fs::write(&path, &bad).unwrap();
    assert!(mailbox::events_checked(&store).is_err());
    assert!(mailbox::inbox_checked(&store, "hunter").is_err());
    assert!(mailbox::delivery_status_checked(&store, ev.id).is_err());
    assert!(mailbox::deliveries_for_checked(&store, "hunter", 50).is_err());
    // Invalid UTF-8 inside text: strict parse errors, no
    // silent U+FFFD prompt mutation.
    let mut bytes = good.into_bytes();
    let pos = bytes.windows(2).position(|w| w == b"hi").unwrap();
    bytes[pos] = 0xff;
    std::fs::write(&path, &bytes).unwrap();
    assert!(mailbox::events_checked(&store).is_err());
}
