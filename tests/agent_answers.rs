use ineedspace::acp::{AcpClient, AgentEvent};
use std::path::PathBuf;
use std::time::Duration;

/// End-to-end: spawn the built binary as a mock ACP agent and prove a
/// prompt comes back as streamed text, reasoning, tool and plan events.
#[test]
fn agent_answers_over_acp_stdio() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let cwd = std::env::temp_dir();
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    client.initialize(&cwd).unwrap();
    let mut events = Vec::new();
    let answer = client
        .prompt("halo dari tes", Duration::from_secs(10), &mut |ev| {
            events.push(ev)
        })
        .unwrap();
    assert_eq!(answer, "mock agent answering: halo dari tes");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Plan(_))));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Reasoning(_))));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Tool(_))));
}
