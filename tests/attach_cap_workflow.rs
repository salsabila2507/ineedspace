// regression: attach copy cap/create_new, workflow fresh definition.
use ineedspace::mailbox;
use ineedspace::store::Store;
use std::path::PathBuf;
use std::sync::mpsc;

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
fn attach_copies_small_file_and_rejects_dir_and_over_cap() {
    let (store, root) = tmp_store("attach");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let src = root.join("notes.txt");
    std::fs::write(&src, "recon notes").unwrap();
    let dst = store.attach(&a.id, &src).unwrap();
    assert_eq!(std::fs::read_to_string(&dst).unwrap(), "recon notes");
    assert!(dst.starts_with(store.agent_dir(&a.id).join("attachments")));
    // Second attach of the same name never truncates the first.
    std::fs::write(&src, "v2").unwrap();
    let dst2 = store.attach(&a.id, &src).unwrap();
    assert_ne!(dst, dst2);
    assert_eq!(std::fs::read_to_string(&dst).unwrap(), "recon notes");
    // Directory is a plain error, not a copy attempt.
    let err = store.attach(&a.id, &root).unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
    // Over-cap sparse file rejected, nothing stored.
    let big = root.join("big.bin");
    let f = std::fs::File::create(&big).unwrap();
    f.set_len(51 * 1024 * 1024).unwrap();
    drop(f);
    let before = std::fs::read_dir(store.agent_dir(&a.id).join("attachments"))
        .unwrap().count();
    let err = store.attach(&a.id, &big).unwrap_err();
    assert!(err.to_string().contains("limit is 50 MB"), "{err}");
    let after = std::fs::read_dir(store.agent_dir(&a.id).join("attachments"))
        .unwrap().count();
    assert_eq!(before, after, "over-cap attach left a file behind");
}

#[cfg(unix)]
#[test]
fn attach_refuses_symlinked_attachments_dir() {
    let (store, root) = tmp_store("attach-link");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside,
        store.agent_dir(&a.id).join("attachments")).unwrap();
    let src = root.join("x.txt");
    std::fs::write(&src, "secret").unwrap();
    let err = store.attach(&a.id, &src).unwrap_err();
    assert!(err.to_string().contains("not a real directory"), "{err}");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0,
        "copy escaped through the symlink");
}

#[test]
fn queued_workflow_run_reads_fresh_definition_after_lock() {
    let (store, root) = tmp_store("wf-fresh");
    let step = |prompt: &str| vec![mailbox::WorkflowStep {
        agent: "scout".into(), prompt: prompt.into(),
    }];
    mailbox::workflow_create(&store, "flow", step("old steps")).unwrap();
    // First run blocks inside its runner holding the run lock.
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let root1 = root.clone();
    let first = std::thread::spawn(move || {
        let store = Store::open(&root1).unwrap();
        let mut runner = |_: &str, _: &str| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            Ok("done".to_string())
        };
        mailbox::workflow_run(&store, "flow", &mut runner)
    });
    started_rx.recv().unwrap();
    // Redefine while run 1 holds the lock, then queue run 2
    // behind it. Run 2 read its definition before waiting in
    // the old code and executed "old steps".
    mailbox::workflow_create(&store, "flow", step("new steps")).unwrap();
    let root2 = root.clone();
    let second = std::thread::spawn(move || {
        let store = Store::open(&root2).unwrap();
        let mut seen = Vec::new();
        let mut runner = |_: &str, prompt: &str| {
            seen.push(prompt.to_string());
            Ok("done".to_string())
        };
        let out = mailbox::workflow_run(&store, "flow", &mut runner);
        (out, seen)
    });
    // Give run 2 time to reach the lock wait, then release run 1.
    std::thread::sleep(std::time::Duration::from_millis(300));
    release_tx.send(()).unwrap();
    first.join().unwrap().unwrap();
    let (out, seen) = second.join().unwrap();
    out.unwrap();
    assert_eq!(seen, vec!["new steps".to_string()],
        "queued run must execute the fresh definition");
}

#[test]
fn workflow_deleted_while_queued_does_not_run_stale_steps() {
    let (store, root) = tmp_store("wf-deleted");
    mailbox::workflow_create(&store, "flow", vec![mailbox::WorkflowStep {
        agent: "scout".into(), prompt: "steps".into(),
    }]).unwrap();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let root1 = root.clone();
    let first = std::thread::spawn(move || {
        let store = Store::open(&root1).unwrap();
        let mut runner = |_: &str, _: &str| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            Ok("done".to_string())
        };
        mailbox::workflow_run(&store, "flow", &mut runner)
    });
    started_rx.recv().unwrap();
    mailbox::workflow_delete(&store, "flow").unwrap();
    let root2 = root.clone();
    let second = std::thread::spawn(move || {
        let store = Store::open(&root2).unwrap();
        let mut ran = false;
        let mut runner = |_: &str, _: &str| {
            ran = true;
            Ok("done".to_string())
        };
        (mailbox::workflow_run(&store, "flow", &mut runner), ran)
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    release_tx.send(()).unwrap();
    first.join().unwrap().unwrap();
    let (out, ran) = second.join().unwrap();
    assert!(!ran, "deleted workflow steps must not run");
    // Depending on scheduling run 2 either queued before the
    // delete ("deleted before this run started") or started
    // after it ("No workflow named"); both are the plain error.
    let err = out.unwrap_err();
    assert!(err.contains("deleted") || err.contains("No workflow named"),
        "{err}");
}

#[test]
fn create_caps_and_screenshot_bytes_are_safe() {
    let (store, root) = tmp_store("caps");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    // Screenshot bytes: unique create_new names, content intact.
    let p1 = store.save_attachment_bytes(&a.id, "browser.png", b"png1").unwrap();
    let p2 = store.save_attachment_bytes(&a.id, "browser.png", b"png2").unwrap();
    assert_ne!(p1, p2);
    assert_eq!(std::fs::read(&p1).unwrap(), b"png1");
    // Unbounded create inputs are capped plainly.
    assert!(mailbox::workflow_create(&store, &"x".repeat(101),
        vec![mailbox::WorkflowStep { agent: "a".into(), prompt: "p".into() }])
        .is_err());
    assert!(mailbox::routine_create(&store, "scout",
        &"x".repeat(100_001), 60).is_err());
    assert!(mailbox::routine_create(&store, "scout", "cek", 60).is_ok());
    let _ = root;
}
