// regression: streaming compaction rescue + backpressure + display read.
use ineedspace::mailbox::{self, CompactionLimits};
use ineedspace::store::Store;
use std::io::Write;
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

fn ev_line(id: u128, kind: &str, from: &str, to: &str, text: &str, ts: u128) -> String {
    format!(
        "{{\"id\":{id},\"kind\":\"{kind}\",\"from\":\"{from}\",\"to\":\"{to}\",\"text\":\"{text}\",\"ts_ms\":{ts},\"every_minutes\":0}}\n"
    )
}

#[test]
fn streaming_compaction_keeps_unread_raw_and_high_water() {
    let (store, root) = tmp_store("stream");
    let path = root.join("events.jsonl");
    let mut raw = String::new();
    // Old acked mail (dropped: age + keep cap 0 below).
    raw.push_str(&ev_line(1, "deliver", "scout", "hunter", "old", 1000));
    raw.push_str(&ev_line(2, "ack", "hunter", "", "1", 1001));
    // Unread mail with an unknown future field: raw line must
    // survive verbatim (no re-serialize dropping the field).
    raw.push_str("{\"id\":3,\"kind\":\"deliver\",\"from\":\"scout\",\"to\":\"hunter\",\"text\":\"keep me\",\"ts_ms\":1002,\"every_minutes\":0,\"future\":123}\n");
    raw.push_str("\n"); // blank line dropped
    // Highest id is a dropped ack: marker must carry id 4.
    raw.push_str(&ev_line(4, "ack", "hunter", "", "1", 1003));
    // Torn tail dropped, never acts.
    raw.push_str("{\"id\":99,\"kind\":\"ack\",\"from\":\"hunter\",\"to\":\"\",\"text\":\"3\",\"ts_ms\":1004,\"every_minutes\":0}");
    std::fs::write(&path, &raw).unwrap();

    let limits = CompactionLimits {
        acked_keep_per_recipient: 0,
        acked_max_age_ms: 0,
        channel_keep_per_channel: 0,
        workflow_history_keep: 0,
    };
    let report = mailbox::compact_at(&store, 10_000_000, limits).unwrap();
    assert_eq!(report.events_before, 4);
    assert!(report.dropped >= 3, "acked+blank+torn dropped: {report:?}");
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("\"future\":123"), "raw kept line verbatim: {after}");
    assert!(after.contains("keep me"));
    assert!(!after.contains("\"old\""));
    assert!(after.contains("\"kind\":\"compacted\""), "high-water marker: {after}");
    assert_eq!(mailbox::inbox_checked(&store, "hunter").unwrap().len(), 1,
        "unread survives, torn ack never acted");
    let next = mailbox::deliver(&store, "scout", "hunter", "next").unwrap();
    assert!(next.id > 4, "id never reused after compaction: {}", next.id);
}

#[test]
fn streaming_compaction_refuses_damaged_middle_unchanged() {
    let (store, root) = tmp_store("damaged");
    let path = root.join("events.jsonl");
    let mut raw = ev_line(1, "deliver", "scout", "hunter", "hi", 1000);
    raw.push_str("{\"id\":2,\"kind\":\"ack\",\"from\":\"hunter\",\"to\":\"\",\"text\":\"x\",\"ts_ms\":1001,\"every_minutes\":0}\n");
    raw.push_str(&ev_line(3, "deliver", "scout", "hunter", "later", 1002));
    std::fs::write(&path, &raw).unwrap();
    let err = mailbox::compact(&store).unwrap_err();
    assert!(err.to_string().contains("line 2"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw,
        "damaged log byte-identical after refused compaction");
}

#[test]
fn display_events_skip_oversized_and_damaged_lines() {
    let (store, root) = tmp_store("display");
    let path = root.join("events.jsonl");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(ev_line(1, "deliver", "scout", "hunter", "first", 1000).as_bytes()).unwrap();
    // Oversized damaged line (>16 MiB, no newline until end).
    let big = vec![b'x'; 17 * 1024 * 1024];
    f.write_all(&big).unwrap();
    f.write_all(b"\nnot json\n").unwrap();
    f.write_all(ev_line(2, "deliver", "scout", "hunter", "second", 1001).as_bytes()).unwrap();
    drop(f);
    let evs = mailbox::events(&store);
    let texts: Vec<&str> = evs.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["first", "second"],
        "display read survives oversized/damaged lines");
}
