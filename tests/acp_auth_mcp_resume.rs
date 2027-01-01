use ineedspace::acp::AcpClient;
use std::path::PathBuf;
use std::time::Duration;

/// regression: ACP authenticate-on-demand, mcpServers passed through,
/// session/load resume, stale session falls back to session/new.
#[test]
fn acp_auth_mcp_and_resume() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let cwd = std::env::temp_dir();

    // Fresh session: mock demands auth first, client authenticates
    // and retries; two MCP servers ride along in session/new.
    let mcp = vec![
        serde_json::json!({"name":"fetch","command":"uvx","args":["mcp-server-fetch"],"env":[]}),
        serde_json::json!({"name":"git","command":"uvx","args":["mcp-server-git"],"env":[]}),
    ];
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    let outcome = client.initialize_with(&cwd, &mcp, None).unwrap();
    assert_eq!(outcome.authenticated_with.as_deref(), Some("mock-login"));
    assert!(!outcome.resumed);
    assert_eq!(client.session_id, "mock-session-mcp2");

    // Resume: saved session loads instead of a new one.
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    let outcome = client
        .initialize_with(&cwd, &[], Some("mock-session"))
        .unwrap();
    assert!(outcome.resumed, "{outcome:?}");
    assert_eq!(client.session_id, "mock-session");
    let answer = client
        .prompt("lanjut recon", Duration::from_secs(10), &mut |_| {})
        .unwrap();
    assert!(answer.contains("lanjut recon"), "{answer}");

    // Stale saved session: falls back to fresh, error reported.
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    let outcome = client
        .initialize_with(&cwd, &[], Some("gone-session"))
        .unwrap();
    assert!(!outcome.resumed);
    assert!(outcome.resume_error.is_some(), "{outcome:?}");
    assert_eq!(client.session_id, "mock-session");
}
