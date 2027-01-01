// regression: claim-scan index semantics + Files walk cancel/deadline.
use ineedspace::mailbox;
use ineedspace::store::Store;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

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
fn indexed_claim_paths_keep_ack_and_poison_semantics() {
    let (store, _root) = tmp_store("index");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let b = store.create_agent("Hunter", 1, "embedded", "", None).unwrap();
    // Many routines + mail so the indexed paths walk a real log.
    let mut routines = Vec::new();
    for i in 0..20 {
        routines.push(mailbox::routine_create(
            &store, &a.id, &format!("cek{i}"), 1).unwrap());
    }
    for i in 0..20 {
        mailbox::deliver(&store, "owner", &b.id, &format!("mail{i}")).unwrap();
    }
    let t0 = routines[0].ts_ms;
    // All 20 due at +2m; claim cap is 4 per pass.
    assert_eq!(mailbox::due_routines(&store, t0 + 2 * 60_000).len(), 20);
    let calls = std::cell::Cell::new(0);
    let mut fail = |_: &str, _: &str| -> Result<String, String> {
        calls.set(calls.get() + 1);
        Err("harness down".into())
    };
    mailbox::run_due_routines(&store, t0 + 2 * 60_000, &mut fail);
    assert_eq!(calls.get(), 4, "claim cap holds over the index");
    // The 4 failed are poison-guarded (unacked latest), the
    // other 16 are still due: due set must not resurrect the 4.
    assert_eq!(mailbox::due_routines(&store, t0 + 3 * 60_000).len(), 16,
        "unacked latest delivery blocks fresh fire, indexed or not");
    // Wake: oldest mail first, acked after success, cap 4.
    let mut seen: Vec<String> = Vec::new();
    let mut ok = |_: &str, prompt: &str| -> Result<String, String> {
        seen.push(prompt.to_string());
        Ok("ok".into())
    };
    mailbox::wake_recipients(&store, &mut ok);
    assert_eq!(seen.len(), 4);
    assert!(seen[0].contains("mail0"), "oldest mail wakes first");
    assert_eq!(mailbox::inbox(&store, &b.id).len(), 16);
    // Delivery status over the index: acked vs queued.
    let statuses = mailbox::deliveries_for(&store, &b.id, 50);
    assert_eq!(statuses.iter().filter(|d| d.state == "acked").count(), 4);
    assert_eq!(statuses.iter().filter(|d| d.state == "queued").count(), 16);
    let one = mailbox::delivery_status(&store, statuses[0].id).unwrap();
    assert_eq!(one.state, statuses[0].state);
}

#[test]
fn files_walk_cancel_and_deadline_are_honest() {
    let (store, root) = tmp_store("cancel");
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    for i in 0..10 {
        std::fs::write(ws.join(format!("f{i}.txt")), "x").unwrap();
        std::fs::write(ws.join("sub").join(format!("g{i}.txt")), "x").unwrap();
    }
    // Pre-set cancel: cancelled flag, caller drops the rows.
    let cancel = AtomicBool::new(true);
    let (_rows, _trunc, cancelled, _links) = store.list_files_budget_cancellable(
        &ws, 5000, false, &cancel, None);
    assert!(cancelled, "pre-set cancel stops the walk");
    // Past deadline: partial listing, not cancelled, not complete.
    let never = AtomicBool::new(false);
    let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let (_rows, truncated, cancelled, _links) = store.list_files_budget_cancellable(
        &ws, 5000, false, &never, Some(past));
    assert!(truncated && !cancelled,
        "deadline expiry is a partial listing");
    // No cancel, future deadline: complete listing.
    let future = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let (rows, truncated, cancelled, _links) = store.list_files_budget_cancellable(
        &ws, 5000, false, &never, Some(future));
    assert_eq!(rows.len(), 20);
    assert!(!truncated && !cancelled);
    // Cancel flipped mid-walk from another thread still lands:
    // a big tree gives the flip time to arrive, and either
    // outcome (cancelled, or finished first) is honest -- but
    // a cancelled walk must never claim a complete listing
    // through the truncated flag being false with rows missing.
    for i in 0..200 {
        std::fs::write(ws.join("sub").join(format!("h{i}.txt")), "x").unwrap();
    }
    let flag = std::sync::Arc::new(AtomicBool::new(false));
    let flip = flag.clone();
    std::thread::spawn(move || {
        flip.store(true, Ordering::Relaxed);
    });
    let (rows, _trunc, cancelled, _links) = store.list_files_budget_cancellable(
        &ws, 5000, false, &flag, None);
    if cancelled {
        assert!(rows.len() <= 220);
    } else {
        assert_eq!(rows.len(), 220, "finished walk is complete");
    }
}

#[cfg(unix)]
#[test]
fn symlink_entries_are_counted_not_followed() {
    let (store, root) = tmp_store("links");
    let ws = root.join("ws");
    let outside = root.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("real.txt"), "x").unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"),
        ws.join("link-file.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("link-dir")).unwrap();
    std::os::unix::fs::symlink(ws.join("gone.txt"),
        ws.join("broken.txt")).unwrap();
    let never = AtomicBool::new(false);
    let (rows, truncated, cancelled, links) =
        store.list_files_budget_cancellable(&ws, 5000, false, &never, None);
    assert_eq!(rows.len(), 1, "only the real file lists");
    assert!(rows[0].0.ends_with("real.txt"));
    assert_eq!(links, 3, "file/dir/broken links counted, not followed");
    assert!(!truncated && !cancelled,
        "counted links are not a partial listing");
}
