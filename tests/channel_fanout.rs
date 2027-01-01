// regression: channel fan-out batch, deliveries single-pass,
// remote frames seq-prefix reads, plugin multi-env + internal
// secret refusal.
use ineedspace::mailbox;
use ineedspace::store::Store;
use ineedspace::team::needs_env_list;
use std::path::PathBuf;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}", ineedspace::store::now_ms(),
        std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

#[test]
fn channel_fanout_is_one_batch_with_consecutive_ids() {
    let (store, _root) = tmp_store("fanout");
    let scout = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
    let recon = store.create_agent("Recon", 2, "embedded", "m", None).unwrap();

    let (post, deliveries) =
        mailbox::channel_post_waking(&store, &scout.id, "hunt", "target baru").unwrap();
    assert_eq!(deliveries.len(), 2);
    // Post + deliveries minted together: consecutive ids, one ts.
    assert_eq!(deliveries[0].id, post.id + 1);
    assert_eq!(deliveries[1].id, post.id + 2);
    assert!(deliveries.iter().all(|d| d.ts_ms == post.ts_ms));
    let mut tos: Vec<&str> = deliveries.iter().map(|d| d.to.as_str()).collect();
    tos.sort();
    let mut want = vec![hunter.id.as_str(), recon.id.as_str()];
    want.sort();
    assert_eq!(tos, want);
    // Next append continues after the batch, no id reuse.
    let ev = mailbox::deliver(&store, &scout.id, &hunter.id, "lanjut").unwrap();
    assert_eq!(ev.id, post.id + 3);
    // deliveries_for sees both, newest first.
    let list = mailbox::deliveries_for(&store, &hunter.id, 50);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, ev.id);
    assert_eq!(list[0].state, "queued");
}

#[test]
fn needs_env_list_multi_and_internal_refused() {
    assert_eq!(needs_env_list("").unwrap(), Vec::<String>::new());
    assert_eq!(
        needs_env_list("AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY,AWS_ACCESS_KEY_ID").unwrap(),
        vec!["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]);
    assert!(needs_env_list("9BAD").is_err());
    assert!(needs_env_list("lower_case").is_err());
    // Internal app secrets are never handed to a plugin.
    assert!(needs_env_list("INEEDSPACE_WEBHOOK_TELEGRAM").is_err());
    assert!(needs_env_list("OPENCODE_SERVER_PASSWORD").is_err());
    let many = (0..9).map(|i| format!("VAR_{i}")).collect::<Vec<_>>().join(",");
    assert!(needs_env_list(&many).is_err(), "over 8 refused");
}

#[test]
fn remote_frames_since_and_newest_seq() {
    let (store, _root) = tmp_store("frames");
    // Hand-written queue in our own line shape (seq first).
    let dir = store.root.join("remote");
    std::fs::create_dir_all(&dir).unwrap();
    let mut text = String::new();
    for seq in 1..=5u64 {
        text.push_str(&format!(
            "{{\"seq\":{seq},\"ts_ms\":1,\"kind\":\"png\",\"data\":\"aGk=\"}}\n"));
    }
    // Torn/foreign line must not break reads.
    text.push_str("not json\n");
    std::fs::write(dir.join("frames.jsonl"), text).unwrap();

    assert_eq!(ineedspace::extras::remote_newest_seq(&store), 5);
    let since = ineedspace::extras::remote_frames_since(&store, 3);
    assert_eq!(since.iter().map(|f| f.seq).collect::<Vec<_>>(), vec![4, 5]);
    assert!(ineedspace::extras::remote_frames_since(&store, 5).is_empty());
    assert_eq!(ineedspace::extras::remote_frames_since(&store, 0).len(), 5);
}

#[test]
fn torn_channel_fanout_repairs_on_identical_retry() {
    let (store, _root) = tmp_store("torn");
    let scout = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
    let recon = store.create_agent("Recon", 2, "embedded", "m", None).unwrap();
    let (post, deliveries) =
        mailbox::channel_post_waking(&store, &scout.id, "hunt", "cek target").unwrap();
    assert_eq!(deliveries.len(), 2);
    // Simulate a torn batch: drop recon's delivery line from the log.
    let path = store.root.join("events.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    let kept: Vec<&str> = text.lines()
        .filter(|l| !l.contains(&format!("\"to\":\"{}\"", recon.id)))
        .collect();
    std::fs::write(&path, kept.join("\n") + "\n").unwrap();
    assert!(mailbox::inbox(&store, &recon.id).is_empty());
    // Identical retry inside cooldown completes only the missing
    // fan-out instead of being refused.
    let (post2, repaired) =
        mailbox::channel_post_waking(&store, &scout.id, "hunt", "cek target").unwrap();
    assert_eq!(post2.id, post.id);
    assert_eq!(repaired.len(), 1);
    assert_eq!(repaired[0].to, recon.id);
    assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 1, "no duplicate wake");
    // Now complete: another identical retry is refused again.
    assert!(mailbox::channel_post_waking(&store, &scout.id, "hunt", "cek target").is_err());
}
