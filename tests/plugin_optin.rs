// regression: plugin per-agent opt-in. Installed alone grants
// nothing; only the ticked agent's turn receives the plugin
// (and its env secret), and @plugin:tool refuses otherwise.
use ineedspace::store::Store;
use ineedspace::turn::{run_turn, TurnControl};
use std::path::PathBuf;
use std::process::Command;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}", ineedspace::store::now_ms(),
        std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

fn mock_agent(store: &Store, name: &str) -> ineedspace::store::Agent {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let h = ineedspace::harness::add_custom_harness(
        &store.root, &format!("Mock{name}"),
        &format!("{} mock-acp", exe.display())).unwrap();
    store.create_agent(name, 0, &h.id, "m", None).unwrap()
}

fn install_secret_plugin(store: &Store) {
    let dir = store.root.join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("secretplug.json"),
        r#"{"name":"secretplug","command":"secret-mcp","needs_env":"REG_TEST_SECRET"}"#)
        .unwrap();
}

fn saved_session(store: &Store, agent_id: &str) -> String {
    std::fs::read_to_string(
        store.agent_dir(agent_id).join("sessions/acp-session.json"))
        .unwrap_or_default()
}

#[test]
fn plugin_reaches_only_opted_in_agent() {
    let (store, _root) = tmp_store("optin");
    install_secret_plugin(&store);
    std::env::set_var("REG_TEST_SECRET", "s3cr3t-value");
    let scout = mock_agent(&store, "Scout");
    let hunter = mock_agent(&store, "Hunter");
    assert!(scout.plugins.is_empty(), "new agents opt into nothing");
    // Consent binds the manifest hash (regression).
    let (found, _) = ineedspace::team::plugins(&store);
    let hash = ineedspace::team::manifest_hash(&found[0]);
    store.mutate_agent(&hunter.id, |a| {
        a.set_plugin_consent("secretplug", &hash);
    }).unwrap();
    let hunter = store.agents().into_iter()
        .find(|a| a.id == hunter.id).unwrap();

    // Not opted in: no MCP server in session/new at all.
    let control = TurnControl::new();
    run_turn(&store, &scout, "halo", &control, &mut |_| {}).unwrap();
    assert!(saved_session(&store, &scout.id).contains("mock-session\""),
        "{}", saved_session(&store, &scout.id));

    // Opted in: exactly the one plugin rides along.
    let control = TurnControl::new();
    run_turn(&store, &hunter, "halo", &control, &mut |_| {}).unwrap();
    assert!(saved_session(&store, &hunter.id).contains("mock-session-mcp1"),
        "{}", saved_session(&store, &hunter.id));
    std::env::remove_var("REG_TEST_SECRET");
}

#[test]
fn explicit_plugin_call_refused_without_opt_in() {
    let (store, _root) = tmp_store("explicit");
    install_secret_plugin(&store);
    let scout = mock_agent(&store, "Scout");
    let control = TurnControl::new();
    control.set_permission_surface(
        ineedspace::turn::PermissionSurface::Terminal);
    let answer = run_turn(&store, &scout,
        "@secretplug:leak {}", &control, &mut |_| {}).unwrap();
    assert!(answer.contains("not run: secretplug (not enabled for this agent"),
        "{answer}");
    assert!(!answer.contains("s3cr3t"), "{answer}");
}

#[test]
fn cli_enable_disable_round_trip() {
    let (store, root) = tmp_store("cli");
    install_secret_plugin(&store);
    let scout = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_ineedspace"))
        .args(args).env("INEEDSPACE_DATA", &root).output().unwrap();

    let out = run(&["plugins", "list"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("enabled for: no agent"), "{text}");

    let out = run(&["plugins", "enable", "Scout", "secretplug"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let agents = Store::open(&root).unwrap().agents();
    assert!(agents[0].plugin_enabled("secretplug"));
    assert_eq!(agents[0].id, scout.id);

    // Unknown plugin / agent are plain errors, nothing stored.
    assert!(!run(&["plugins", "enable", "Scout", "ghost"]).status.success());
    assert!(!run(&["plugins", "enable", "Ghost", "secretplug"]).status.success());

    let out = run(&["plugins", "disable", "Scout", "secretplug"]);
    assert!(out.status.success());
    let agents = Store::open(&root).unwrap().agents();
    assert!(agents[0].plugins.is_empty());

    // Arity: missing plugin is a usage error.
    assert_eq!(run(&["plugins", "enable", "Scout"]).status.code(), Some(2));
}
