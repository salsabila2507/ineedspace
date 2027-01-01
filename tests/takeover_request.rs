use ineedspace::acp::{AcpClient, AgentEvent};
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn agent_requests_takeover_and_person_surface_pauses() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let cwd = std::env::temp_dir();

    // Person surface attached: agent is told "paused".
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    client.set_takeover_handler(Box::new(|reason| {
        assert_eq!(reason, "captcha");
        true
    }));
    client.initialize(&cwd).unwrap();
    let mut events = Vec::new();
    let answer = client
        .prompt("TAKEOVER please", Duration::from_secs(10), &mut |ev| events.push(ev))
        .unwrap();
    assert!(answer.contains("takeover=paused"), "{answer}");
    assert!(events.iter().any(|e| matches!(e,
        AgentEvent::TakeoverRequest(r) if r == "captcha")), "{events:?}");

    // No person surface: agent is told "unavailable", never hangs.
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    client.initialize(&cwd).unwrap();
    let answer = client
        .prompt("TAKEOVER please", Duration::from_secs(10), &mut |_| {})
        .unwrap();
    assert!(answer.contains("takeover=unavailable"), "{answer}");
}
