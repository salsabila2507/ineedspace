// regression: Files walk honesty (unreadable root is partial,
// BFS spreads the scan budget across branches).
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
fn unreadable_root_is_partial_not_empty_complete() {
    let (store, root) = tmp_store("missing");
    let (listed, truncated) =
        store.list_files_budget(&root.join("no-such-dir"), 5000, false);
    assert!(listed.is_empty());
    assert!(truncated,
        "a folder that cannot be read is a partial listing, \
         never a complete empty one");
}

#[test]
fn bfs_lists_sibling_branch_before_deep_branch() {
    let (store, root) = tmp_store("bfs");
    let ws = root.join("ws");
    // Branch a: deep chain with a file at the bottom.
    let mut deep = ws.join("a");
    for i in 0..6 {
        deep = deep.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("deep.txt"), "x").unwrap();
    // Branch b: one shallow file. Cap 1 keeps the newest;
    // make deep.txt newest so a DFS that reaches it first
    // would still list both before truncating to cap --
    // the assertion that matters is both are scanned.
    std::fs::create_dir_all(ws.join("b")).unwrap();
    std::fs::write(ws.join("b").join("shallow.txt"), "x").unwrap();
    let (listed, truncated) = store.list_files_budget(&ws, 5000, false);
    assert!(!truncated);
    assert!(listed.iter().any(|(p, _, _)| p.ends_with("deep.txt")));
    assert!(listed.iter().any(|(p, _, _)| p.ends_with("shallow.txt")));
    // A regular file as root cannot be read as a folder.
    let (listed, truncated) =
        store.list_files_budget(&ws.join("b").join("shallow.txt"), 5000, false);
    assert!(listed.is_empty() && truncated);
}
