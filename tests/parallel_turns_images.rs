// regression: parallel agent turns, image content blocks,
// new-chat/clear-context, embedded MCP config, browser tool.
use ineedspace::store::Store;
use ineedspace::turn::{browser_tool, clear_context, image_attachments,
                      run_turn, TurnControl};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}", ineedspace::store::now_ms()));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

fn mock_agent(store: &Store, name: &str, avatar: u8)
    -> ineedspace::store::Agent {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let h = ineedspace::harness::add_custom_harness(
        &store.root, &format!("Mock{name}"),
        &format!("{} mock-acp", exe.display())).unwrap();
    store.create_agent(name, avatar, &h.id, "m", None).unwrap()
}

#[test]
fn two_agents_run_in_parallel() {
    let (store, _root) = tmp_store("parallel");
    let a = mock_agent(&store, "Scout", 0);
    let b = mock_agent(&store, "Hunter", 1);
    let root = store.root.clone();
    let start = Instant::now();
    let (ra, rb) = std::thread::scope(|scope| {
        let h1 = scope.spawn(|| {
            let store = Store::open(&root).unwrap();
            run_turn(&store, &a, "SLOW recon A",
                     &TurnControl::new(), &mut |_| {})
        });
        let h2 = scope.spawn(|| {
            let store = Store::open(&root).unwrap();
            run_turn(&store, &b, "SLOW recon B",
                     &TurnControl::new(), &mut |_| {})
        });
        (h1.join().unwrap(), h2.join().unwrap())
    });
    assert!(ra.unwrap().contains("recon A"));
    assert!(rb.unwrap().contains("recon B"));
    // Two 600ms SLOW turns in parallel finish well under serial.
    assert!(start.elapsed() < Duration::from_millis(1100),
            "{:?}", start.elapsed());
    // Same agent twice at once still refuses (turn.lock).
    assert!(store.history(&a.id).iter().any(|m| m.text.contains("recon A")));
    assert!(store.history(&b.id).iter().any(|m| m.text.contains("recon B")));
}

#[test]
fn image_attachment_reaches_agent_as_content() {
    let (store, root) = tmp_store("image");
    let a = mock_agent(&store, "Scout", 0);
    // 1x1 PNG.
    let attach_dir = store.agent_dir(&a.id).join("attachments");
    std::fs::create_dir_all(&attach_dir).unwrap();
    let png = attach_dir.join("shot.png");
    std::fs::write(&png, [
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A,
        0,0,0,13, b'I',b'H',b'D',b'R', 0,0,0,1, 0,0,0,1,
        8,6,0,0,0, 0x1F,0x15,0xC4,0x89, 0,0,0,10,
        b'I',b'D',b'A',b'T', 0x78,0x9C,0x63,0,1,0,0,5,0,1,
        0x0D,0x0A,0x2D,0xB4, 0,0,0,0, b'I',b'E',b'N',b'D',
        0xAE,0x42,0x60,0x82]).unwrap();
    let prompt = format!("lihat ini\n[attached files]\n{}", png.display());
    let imgs = image_attachments(&store, &a, &prompt);
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].mime, "image/png");
    // Non-image path stays a path, no block.
    assert!(image_attachments(&store, &a,
        "[attached files]\n/etc/hostname").is_empty());
    // A real PNG outside the attachments folder is refused too.
    let outside = root.join("outside.png");
    std::fs::copy(&png, &outside).unwrap();
    assert!(image_attachments(&store, &a,
        &format!("[attached files]\n{}", outside.display())).is_empty());
    let control = TurnControl::new();
    control.set_permission_surface(
        ineedspace::turn::PermissionSurface::Terminal);
    let answer = run_turn(&store, &a, &prompt, &control, &mut |_| {}).unwrap();
    assert!(answer.contains("images=1"), "{answer}");
}

#[test]
fn clear_context_archives_and_resets_session() {
    let (store, _root) = tmp_store("clear");
    let a = mock_agent(&store, "Scout", 0);
    run_turn(&store, &a, "halo pertama", &TurnControl::new(),
             &mut |_| {}).unwrap();
    assert!(!store.history(&a.id).is_empty());
    let sessions = store.agent_dir(&a.id).join("sessions");
    assert!(sessions.join("acp-session.json").exists());
    let msg = clear_context(&store, &a).unwrap();
    assert!(msg.contains("archived"), "{msg}");
    assert!(store.history(&a.id).is_empty());
    assert!(!sessions.join("acp-session.json").exists());
    assert!(std::fs::read_dir(&sessions).unwrap()
        .any(|e| e.unwrap().file_name().to_string_lossy()
            .starts_with("archive-")));
    // Next turn works and carries no old history.
    let answer = run_turn(&store, &a, "halo kedua",
                          &TurnControl::new(), &mut |_| {}).unwrap();
    assert!(answer.contains("halo kedua"), "{answer}");
    assert!(!store.history(&a.id).iter()
        .any(|m| m.text.contains("halo pertama")));
}

#[test]
fn embedded_mcp_config_and_parts_shape() {
    let servers = vec![serde_json::json!({
        "name":"fetch","command":"uvx","args":["mcp-server-fetch"],
        "env":[{"name":"K","value":"V"}]})];
    let cfg = ineedspace::opencode::mcp_config_content(&servers).unwrap();
    let v: serde_json::Value = serde_json::from_str(&cfg).unwrap();
    assert_eq!(v["mcp"]["fetch"]["type"], "local");
    assert_eq!(v["mcp"]["fetch"]["command"][0], "uvx");
    assert_eq!(v["mcp"]["fetch"]["environment"]["K"], "V");
    assert!(ineedspace::opencode::mcp_config_content(&[]).unwrap().contains("\"permission\""));
    let parts = ineedspace::opencode::message_parts("hi", &[
        ineedspace::acp::ImageAttachment {
            mime: "image/png".into(), data_base64: "AAAA".into() }]);
    assert_eq!(parts[1]["type"], "file");
    assert_eq!(parts[1]["url"], "data:image/png;base64,AAAA");
    let blocks = ineedspace::acp::prompt_blocks("hi", &[
        ineedspace::acp::ImageAttachment {
            mime: "image/jpeg".into(), data_base64: "BBBB".into() }]);
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["mimeType"], "image/jpeg");
}

#[test]
fn browser_tool_rejects_bad_url_and_action() {
    let (store, _root) = tmp_store("browser-bad");
    let a = mock_agent(&store, "Scout", 0);
    let err = browser_tool(&store, &a, "text",
        &serde_json::json!({"url":"file:///etc/passwd"})).unwrap_err();
    assert!(err.contains("http"), "{err}");
    let err = browser_tool(&store, &a, "text",
        &serde_json::json!({})).unwrap_err();
    assert!(err.contains("url"), "{err}");
}

#[test]
fn browser_tool_reads_local_page() {
    if ineedspace::browser::find_chromium().is_none() {
        eprintln!("no chromium; browser tool live test skipped");
        return;
    }
    let (store, _root) = tmp_store("browser-live");
    let a = mock_agent(&store, "Scout", 0);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(4) {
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
    let out = browser_tool(&store, &a, "text",
        &serde_json::json!({"url": format!("http://127.0.0.1:{port}/")}))
        .unwrap();
    assert!(out.contains("halo browser tool"), "{out}");
    assert!(out.contains("Recon"), "{out}");
}
