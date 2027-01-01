//! regression: history pagination reaches past 200, full-history
//! search finds old messages, Files workspace listing skips
//! build dirs, agent folder listing hides internal state.
use ineedspace::store::{now_ms, Message, Store};
use std::path::PathBuf;

fn tmp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}", now_ms(), std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn history_pagination_and_old_search() {
    let root = tmp("hist");
    let store = Store::open(&root).unwrap();
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    for i in 0..450 {
        store.append_message(&a.id, &Message {
            role: "user".into(), kind: "text".into(),
            text: if i == 3 { "needle-old-finding".into() }
                  else { format!("msg {i}") },
            ts_ms: now_ms(),
        }).unwrap();
    }
    assert_eq!(store.history_tail(&a.id, 200).len(), 200);
    let page2 = store.history_tail(&a.id, 400);
    assert_eq!(page2.len(), 400);
    assert_eq!(page2[0].text, "msg 50");
    assert_eq!(store.history_tail(&a.id, 600).len(), 450);
    assert!(store.history_contains(&a.id, "needle-old-finding"));
    assert!(!store.history_contains(&a.id, "not-there-xyz"));
}

#[test]
fn files_workspace_and_internal_hiding() {
    let root = tmp("files");
    let store = Store::open(&root).unwrap();
    let a = store.create_agent("Scout", 0, "embedded", "", None).unwrap();
    let dir = store.agent_dir(&a.id);
    std::fs::write(dir.join("notes.md"), "n").unwrap();
    // Internal state exists after create/append; must not list.
    store.append_message(&a.id, &Message {
        role: "user".into(), kind: "text".into(),
        text: "hi".into(), ts_ms: now_ms(),
    }).unwrap();
    let names: Vec<String> = store.list_agent_files(&a.id, 500).iter()
        .map(|(p, _, _)| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert!(names.contains(&"notes.md".to_string()), "{names:?}");
    assert!(!names.contains(&"chat.jsonl".to_string()), "{names:?}");
    assert!(!names.contains(&"settings.json".to_string()), "{names:?}");
    assert!(!names.contains(&"todo.json".to_string()), "{names:?}");

    let ws = tmp("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::create_dir_all(ws.join("target")).unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main(){}").unwrap();
    std::fs::write(ws.join(".git/config"), "x").unwrap();
    std::fs::write(ws.join("target/big"), "x").unwrap();
    std::fs::write(ws.join("finding.md"), "f").unwrap();
    let listed: Vec<String> = store.list_files_in(&ws, 500, false).iter()
        .map(|(p, _, _)| p.strip_prefix(&ws).unwrap().display().to_string())
        .collect();
    assert!(listed.iter().any(|n| n.ends_with("main.rs")), "{listed:?}");
    assert!(listed.contains(&"finding.md".to_string()), "{listed:?}");
    assert!(!listed.iter().any(|n| n.contains(".git")), "{listed:?}");
    assert!(!listed.iter().any(|n| n.contains("target")), "{listed:?}");
}
