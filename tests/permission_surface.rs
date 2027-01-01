use ineedspace::acp::{AcpClient, AgentEvent};
use std::path::PathBuf;
use std::time::Duration;

fn ask(handler: Option<Box<dyn FnMut(&ineedspace::acp::PermissionRequest) -> Option<String> + Send>>) -> (String, Vec<AgentEvent>) {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let cwd = std::env::temp_dir();
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    if let Some(h) = handler {
        client.set_permission_handler(h);
    }
    client.initialize(&cwd).unwrap();
    let mut events = Vec::new();
    let answer = client
        .prompt("PERMISSION please", Duration::from_secs(10), &mut |ev| events.push(ev))
        .unwrap();
    (answer, events)
}

#[test]
fn permission_waits_for_person_approve_deny_and_no_surface() {
    // Person approves once: agent proceeds with that exact option.
    let (answer, events) = ask(Some(Box::new(|req| {
        assert_eq!(req.title, "Run shell command");
        assert!(req.detail.contains("ls -la"));
        Some("allow_once".to_string())
    })));
    assert!(answer.contains("permission=allow_once"), "{answer}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Tool(t) if t.contains("Permission requested"))));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Tool(t) if t.contains("decided by you"))));

    // Person denies: reject option is selected, never allow.
    let (answer, _) = ask(Some(Box::new(|_| None)));
    assert!(answer.contains("permission=reject_once"), "{answer}");

    // Unknown option id from a buggy surface also declines.
    let (answer, _) = ask(Some(Box::new(|_| Some("bogus".to_string()))));
    assert!(answer.contains("permission=reject_once"), "{answer}");

    // No person surface attached: decline, never auto-approve.
    let (answer, _) = ask(None);
    assert!(answer.contains("permission=reject_once"), "{answer}");
}
