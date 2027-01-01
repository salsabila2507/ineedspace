// regression: routine poison/orphan/busy guards, wake busy skip,
// Files scan budget honesty.
use ineedspace::mailbox;
use ineedspace::store::{FileLock, Store};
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
fn poison_routine_does_not_fresh_fire_every_interval() {
    let (store, _root) = tmp_store("poison");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let r = mailbox::routine_create(&store, &a.id, "cek", 1).unwrap();
    let calls = std::cell::Cell::new(0);
    let mut runner = |_: &str, _: &str| -> Result<String, String> {
        calls.set(calls.get() + 1);
        Err("harness down".into())
    };
    mailbox::run_due_routines(&store, r.ts_ms + 2 * 60_000, &mut runner);
    assert_eq!(calls.get(), 1, "first fire runs");
    // Unacked latest delivery: no fresh fire at +3m/+9m even
    // though the 1-minute interval elapsed (retry backoff).
    mailbox::run_due_routines(&store, r.ts_ms + 3 * 60_000, &mut runner);
    mailbox::run_due_routines(&store, r.ts_ms + 9 * 60_000, &mut runner);
    assert_eq!(calls.get(), 1, "poison routine must not fresh-fire");
    // Retry window (10 min after delivery) runs it again.
    mailbox::run_due_routines(&store, r.ts_ms + 12 * 60_000, &mut runner);
    assert_eq!(calls.get(), 2, "spaced retry still runs");
}

#[test]
fn orphan_routines_are_tombstoned_not_fired() {
    let (store, _root) = tmp_store("orphan");
    let _scout = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let hunter = store.create_agent("Hunter", 1, "embedded", "", None).unwrap();
    mailbox::routine_create(&store, &hunter.id, "cek", 1).unwrap();
    // Pre-existing orphan: target matches nobody on the roster.
    mailbox::routine_create(&store, "ghost-id", "cek", 1).unwrap();
    store.delete_agent(&hunter.id, false).unwrap();
    assert_eq!(mailbox::routines(&store).len(), 1,
        "delete tombstones the agent's own routine");
    let calls = std::cell::Cell::new(0);
    let mut runner = |_: &str, _: &str| -> Result<String, String> {
        calls.set(calls.get() + 1);
        Ok("ok".into())
    };
    let now = ineedspace::store::now_ms() + 2 * 60_000;
    mailbox::run_due_routines(&store, now, &mut runner);
    assert_eq!(calls.get(), 0, "orphan never fires");
    assert!(mailbox::routines(&store).is_empty(),
        "claim tombstones the pre-existing orphan");
}

#[test]
fn busy_agent_claims_nothing() {
    let (store, _root) = tmp_store("busy");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let r = mailbox::routine_create(&store, &a.id, "cek", 1).unwrap();
    mailbox::routine_create(&store, &a.id, "cek2", 1).unwrap();
    let now = r.ts_ms + 2 * 60_000;
    let calls = std::cell::Cell::new(0);
    let mut runner = |_: &str, _: &str| -> Result<String, String> {
        calls.set(calls.get() + 1);
        Ok("ok".into())
    };
    {
        let _held = FileLock::acquire(
            &store.agent_dir(&a.id).join("turn.lock")).unwrap();
        mailbox::run_due_routines(&store, now, &mut runner);
        assert_eq!(calls.get(), 0, "busy agent: no claim, no burned retry");
        assert!(mailbox::inbox(&store, &a.id).is_empty(),
            "busy agent: no delivery appended");
    }
    mailbox::run_due_routines(&store, now, &mut runner);
    assert_eq!(calls.get(), 2, "serial batch runs both after unlock");
}

#[test]
fn wake_skips_busy_recipient_without_claiming() {
    let (store, _root) = tmp_store("wake-busy");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    mailbox::deliver(&store, "hunter", &a.id, "hi").unwrap();
    let calls = std::cell::Cell::new(0);
    let mut runner = |_: &str, _: &str| -> Result<String, String> {
        calls.set(calls.get() + 1);
        Ok("ok".into())
    };
    {
        let _held = FileLock::acquire(
            &store.agent_dir(&a.id).join("turn.lock")).unwrap();
        mailbox::wake_recipients(&store, &mut runner);
        assert_eq!(calls.get(), 0, "busy recipient not claimed");
    }
    mailbox::wake_recipients(&store, &mut runner);
    assert_eq!(calls.get(), 1, "mail wakes once the turn ends");
    assert!(mailbox::inbox(&store, &a.id).is_empty(), "acked after wake");
}

#[test]
fn files_budget_reports_truncation_honestly() {
    let (store, root) = tmp_store("files");
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    for i in 0..10 {
        std::fs::write(ws.join(format!("f{i}.txt")), "x").unwrap();
    }
    let (listed, truncated) = store.list_files_budget(&ws, 10, false);
    assert_eq!(listed.len(), 10);
    assert!(!truncated, "exactly at cap is not truncated");
    let (listed, truncated) = store.list_files_budget(&ws, 5, false);
    assert_eq!(listed.len(), 5);
    assert!(truncated, "over cap is truncated");
    // Depth budget: a file 20 levels down is not scanned and
    // the listing says so instead of claiming completeness.
    let mut deep = ws.clone();
    for i in 0..20 {
        deep = deep.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("deep.txt"), "x").unwrap();
    let (listed, truncated) = store.list_files_budget(&ws, 5000, false);
    assert!(truncated, "depth budget reports truncation");
    assert!(!listed.iter().any(|(p, _, _)| p.ends_with("deep.txt")));
}
