// regression: todo mutate-fresh, custom-harness damage surfaced,
// catalog search still exact with cached haystacks.
use ineedspace::store::{Store, TodoItem};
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
fn mutate_todos_sees_external_edit_not_stale_snapshot() {
    let (store, _root) = tmp_store("todo");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    store.save_todos(&a.id, &[TodoItem {
        text: "first".into(), status: "pending".into(),
    }]).unwrap();
    // External edit after the GUI snapshot was taken.
    store.save_todos(&a.id, &[
        TodoItem { text: "first".into(), status: "pending".into() },
        TodoItem { text: "external".into(), status: "pending".into() },
    ]).unwrap();
    // Toggle from the stale view must keep the external item.
    let out = store.mutate_todos(&a.id, |fresh| {
        fresh[0].status = "done".into();
        Ok(())
    }).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].status, "done");
    assert_eq!(out[1].text, "external");
    // Err closure writes nothing.
    assert!(store.mutate_todos(&a.id, |_| Err("nope".into())).is_err());
    assert_eq!(store.todos_checked(&a.id).unwrap().len(), 2);
    // Damaged file: mutate refuses, never overwrites.
    std::fs::write(store.agent_dir(&a.id).join("todo.json"), "{bad").unwrap();
    assert!(store.mutate_todos(&a.id, |_| Ok(())).is_err());
    assert_eq!(
        std::fs::read_to_string(store.agent_dir(&a.id).join("todo.json")).unwrap(),
        "{bad");
}

#[test]
fn custom_harness_damage_is_an_error_not_empty() {
    let (store, root) = tmp_store("harness");
    assert!(ineedspace::harness::custom_harnesses_checked(&root)
        .unwrap().is_empty());
    std::fs::write(root.join("custom-harnesses.json"), "[{bad").unwrap();
    let err = ineedspace::harness::custom_harnesses_checked(&root)
        .unwrap_err();
    assert!(err.contains("damaged"), "{err}");
    // Add refuses too, file untouched.
    assert!(ineedspace::harness::add_custom_harness(
        &store.root, "My CLI", "my-cli acp").is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("custom-harnesses.json")).unwrap(),
        "[{bad");
}

#[test]
fn catalog_search_cached_haystacks_stay_exact() {
    let hits = ineedspace::extras::catalog_search("github");
    assert!(hits.iter().any(|e| e.slug == "github"));
    assert!(!ineedspace::extras::catalog_search("gi")
        .iter().any(|e| e.slug == "github"));
    assert_eq!(ineedspace::extras::catalog_search("").len(),
        ineedspace::extras::catalog().len());
    // Second call hits the cache, same answer.
    assert_eq!(ineedspace::extras::catalog_search("github").len(),
        hits.len());
}

#[test]
fn channel_fanout_total_byte_cap() {
    let (store, _root) = tmp_store("fanout");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    for i in 0..70 {
        store.create_agent(&format!("Agent{i}"), 1, "embedded", "", None).unwrap();
    }
    // 64KB x 70 recipients > 4MB total: refused, nothing posted.
    let big = "x".repeat(65_000);
    assert!(ineedspace::mailbox::channel_post(&store, &a.id, "hunt", &big).is_err());
    assert!(ineedspace::mailbox::channel_read(&store, "hunt").is_empty());
    // Small post still fans out.
    ineedspace::mailbox::channel_post(&store, &a.id, "hunt", "hi").unwrap();
    assert_eq!(ineedspace::mailbox::channel_read(&store, "hunt").len(), 1);
}

#[test]
fn third_duplicate_plugin_also_refused() {
    let (store, root) = tmp_store("dup3");
    let dir = root.join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    for n in ["a", "b", "c"] {
        std::fs::write(dir.join(format!("{n}.json")), format!(
            r#"{{"name":"fetch","command":"{n}-cmd","args":[],"needs_env":"","tool":"","keywords":[],"description":""}}"#)).unwrap();
    }
    let (ok, bad) = ineedspace::team::plugins(&store);
    assert!(ok.is_empty(), "third duplicate ran: {ok:?}");
    assert_eq!(bad.len(), 3, "{bad:?}");
}

#[test]
fn channel_name_cap_and_catalog_env_search() {
    let (store, _root) = tmp_store("chname");
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    assert!(ineedspace::mailbox::channel_post(
        &store, &a.id, &"x".repeat(900), "hi").is_err());
    assert!(ineedspace::mailbox::channel_post(
        &store, &a.id, "bad name!", "hi").is_err());
    ineedspace::mailbox::channel_post(&store, &a.id, "hunt-1", "hi").unwrap();
    // Env-var / package search finds entries now.
    assert!(!ineedspace::extras::catalog_search("BRAVE_API_KEY").is_empty()
        || ineedspace::extras::catalog().iter()
            .all(|e| !e.needs_env.contains("BRAVE")));
    assert!(ineedspace::extras::catalog_search("server-filesystem")
        .iter().any(|e| e.slug == "filesystem"));
}

#[test]
fn custom_harness_semantic_damage_refused() {
    let (_store, root) = tmp_store("hsem");
    std::fs::write(root.join("custom-harnesses.json"),
        r#"[{"id":"embedded","label":"X","command":"x"}]"#).unwrap();
    assert!(ineedspace::harness::custom_harnesses_checked(&root).is_err());
    std::fs::write(root.join("custom-harnesses.json"),
        r#"[{"id":"custom-a","label":"A","command":"a"},{"id":"custom-a","label":"B","command":"b"}]"#).unwrap();
    assert!(ineedspace::harness::custom_harnesses_checked(&root).is_err());
}
