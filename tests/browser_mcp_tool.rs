// regression: browser tool mid-turn via built-in MCP server.
use ineedspace::store::Store;
use ineedspace::turn::{run_turn, run_turn_background,
                      PermissionSurface, TurnControl};
use std::path::PathBuf;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}", ineedspace::store::now_ms()));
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

fn local_page() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(12) {
            if let Ok(mut s) = stream {
                use std::io::{Read, Write};
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let body = "<html><head><title>Recon</title></head>\
                    <body><h1>halo browser tool</h1></body></html>";
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body);
            }
        }
    });
    port
}

#[test]
fn model_calls_browser_mid_turn() {
    if ineedspace::browser::find_chromium().is_none() {
        eprintln!("no chromium; mid-turn browser test skipped");
        return;
    }
    let (store, _root) = tmp_store("midturn");
    let a = mock_agent(&store, "Scout");
    let port = local_page();
    let prompt = format!(
        "BROWSER_MCP http://127.0.0.1:{port}/ baca halaman ini");
    // Person present: server rides into session/new, mock
    // model calls browser_text twice mid-turn (second call
    // reuses the open tab, no URL).
    let control = TurnControl::new();
    control.set_permission_surface(PermissionSurface::Terminal);
    let answer = run_turn(&store, &a, &prompt, &control, &mut |_| {}).unwrap();
    assert!(answer.contains("browser_mcp=init=ineedspace-browser"),
            "{answer}");
    assert!(answer.contains("tools=2"), "{answer}");
    assert!(answer.contains("first_has=true"), "{answer}");
    assert!(answer.contains("second_has=true"), "{answer}");
    // Lease deleted when the turn ended: an orphaned MCP
    // process or a resumed session in a background turn
    // finds no lease and declines.
    assert!(!store.agent_dir(&a.id).join("browser-lease.json").exists());
    assert!(store.agent_dir(&a.id).join("browser-tool.log").exists());
}

#[test]
fn browser_mcp_absent_without_person_or_in_background() {
    let (store, _root) = tmp_store("gate");
    let a = mock_agent(&store, "Scout");
    let prompt = "BROWSER_MCP http://127.0.0.1:9/ baca";
    // Headless interactive (Decline surface): no server.
    let answer = run_turn(&store, &a, prompt,
                          &TurnControl::new(), &mut |_| {}).unwrap();
    assert!(answer.contains("browser_mcp=missing-server"), "{answer}");
    // Background turn: no server even though a surface is set.
    let control = TurnControl::new();
    control.set_permission_surface(PermissionSurface::Ui);
    let answer = run_turn_background(&store, &a, prompt,
                                     &control, &mut |_| {}).unwrap();
    assert!(answer.contains("browser_mcp=missing-server"), "{answer}");
}

#[test]
fn screencast_frames_arrive() {
    if ineedspace::browser::find_chromium().is_none() {
        eprintln!("no chromium; screencast test skipped");
        return;
    }
    let (store, _root) = tmp_store("frames");
    let a = mock_agent(&store, "Scout");
    let port = local_page();
    let profile = ineedspace::browser::profile_dir(&store.agent_dir(&a.id));
    let mut browser = ineedspace::browser::CdpBrowser::connect(
        &profile, &format!("http://127.0.0.1:{port}/")).unwrap();
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(8);
    while browser.frames_seen == 0
        && std::time::Instant::now() < deadline {
        browser.poll();
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(browser.frames_seen > 0, "no screencast frames");
    assert!(browser.frame.is_some());
}
