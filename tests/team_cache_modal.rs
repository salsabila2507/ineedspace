// regression: team panel derives every tab from one cached parse
// of the event log; the *_from helpers must match the direct
// readers exactly, and a fresh parse must see mutations the
// stale snapshot does not (the GUI stamp/invalidate contract).
use ineedspace::mailbox;
use ineedspace::store::Store;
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
fn team_views_derive_from_one_parse_identically() {
    let (store, root) = tmp_store("derive");
    let scout = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let hunter = store.create_agent("Hunter", 1, "embedded", "", None).unwrap();

    let mail = mailbox::deliver(&store, &scout.id, &hunter.id, "recon done").unwrap();
    mailbox::deliver(&store, &hunter.id, &scout.id, "ack soon").unwrap();
    mailbox::channel_post(&store, &scout.id, "hunt", "surface mapped").unwrap();
    let routine = mailbox::routine_create(&store, &hunter.id, "check scope", 60).unwrap();
    let dead = mailbox::routine_create(&store, &hunter.id, "old routine", 30).unwrap();
    mailbox::routine_delete(&store, dead.id).unwrap();
    mailbox::workflow_create(&store, "hunt-flow", vec![
        mailbox::WorkflowStep { agent: hunter.id.clone(), prompt: "recon".into() },
    ]).unwrap();
    mailbox::workflow_create(&store, "gone-flow", vec![
        mailbox::WorkflowStep { agent: hunter.id.clone(), prompt: "x".into() },
    ]).unwrap();
    mailbox::workflow_delete(&store, "gone-flow").unwrap();

    // One parse, every view: identical to the direct readers.
    let all = mailbox::events(&store);
    assert_eq!(mailbox::inbox_from(&all, &hunter.id),
        mailbox::inbox(&store, &hunter.id));
    // Direct mail + channel wake delivery.
    assert_eq!(mailbox::inbox_from(&all, &hunter.id).len(), 2);
    assert_eq!(mailbox::channel_read_from(&all, "hunt"),
        mailbox::channel_read(&store, "hunt"));
    assert_eq!(mailbox::routines_from(&all), mailbox::routines(&store));
    assert_eq!(mailbox::routines_from(&all).len(), 1);
    assert_eq!(mailbox::routines_from(&all)[0].id, routine.id);
    assert_eq!(mailbox::workflows_from(&all), mailbox::workflows(&store));
    assert_eq!(mailbox::workflows_from(&all).len(), 1);
    assert_eq!(mailbox::workflow_runs_from(&all, "hunt-flow"),
        mailbox::workflow_runs(&store, "hunt-flow"));

    // The stamp path is the real log the cache watches.
    assert_eq!(mailbox::events_log_path(&store),
        root.join("events.jsonl"));
    let before = std::fs::metadata(mailbox::events_log_path(&store))
        .unwrap().len();

    // A mutation lands after the snapshot: the stale parse
    // still shows the mail unread (why the GUI invalidates on
    // its own mutations), a fresh parse does not.
    mailbox::ack(&store, &hunter.id, mail.id).unwrap();
    assert_eq!(mailbox::inbox_from(&all, &hunter.id).len(), 2,
        "stale snapshot is a snapshot");
    let fresh = mailbox::events(&store);
    assert_eq!(mailbox::inbox_from(&fresh, &hunter.id).len(), 1,
        "acked mail leaves the fresh inbox");
    let after = std::fs::metadata(mailbox::events_log_path(&store))
        .unwrap().len();
    assert!(after > before, "log grew, stamp must change");
    let _ = std::fs::remove_dir_all(&root);
}
