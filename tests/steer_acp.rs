use ineedspace::acp::AcpClient;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Steer injected while a slow turn runs lands in the same session and
/// gets answered, without waiting for the turn to end first.
#[test]
fn steer_injects_into_running_acp_session() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ineedspace"));
    let cwd = std::env::temp_dir();
    let mut client = AcpClient::spawn(&exe, &["mock-acp"], &cwd).unwrap();
    client.initialize(&cwd).unwrap();
    let start = Instant::now();
    let mut sent = false;
    let mut steer_source = || {
        if !sent && start.elapsed() > Duration::from_millis(100) {
            sent = true;
            vec!["fokus recon saja".to_string()]
        } else {
            Vec::new()
        }
    };
    let answer = client
        .prompt_with_steer(
            "SLOW recon program ini",
            Duration::from_secs(15),
            &mut |_| {},
            &mut steer_source,
            &mut || None,
            &mut || true,
            &mut || false,
        )
        .unwrap();
    assert!(answer.contains("mock agent answering: SLOW"), "{answer}");
    assert!(answer.contains("fokus recon saja"), "{answer}");
}

/// Live CDP: launch real Chromium headless, screencast frame arrives,
/// takeover click + typing go into the page.
#[cfg(feature = "gui")]
#[test]
fn cdp_screencast_frame_and_takeover_input() {
    use ineedspace::browser::{find_chromium, CdpBrowser};
    if find_chromium().is_none() {
        eprintln!("skip: no chromium");
        return;
    }
    let profile = std::env::temp_dir().join(format!(
        "ins-cdp-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    // Local HTTP page (file:// is refused by design since
    // the pane URL validation landed; this test predated it).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let page_port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            use std::io::{Read, Write};
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = "<body style='background:#dfe8ff'><h1>pane</h1><input id=i style='width:300px;height:60px;font-size:30px'></body>";
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let url = format!("http://127.0.0.1:{page_port}/");
    let mut cdp = CdpBrowser::connect(&profile, &url).unwrap();
    cdp.wait_loaded();
    // Wait until the data page itself is on screen (blue background),
    // not the browser start page frame that arrives first.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cdp.poll();
        let blue = cdp
            .frame
            .as_ref()
            .map(|(_, _, rgba)| rgba[2] > 200 && rgba[0] > 180 && rgba[0] < 245)
            .unwrap_or(false);
        if blue || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        if let Some((w, h, rgba)) = &cdp.frame {
            eprintln!("frame {} {}x{} px={:?}", cdp.frames_seen, w, h, &rgba[..4]);
        }
    }
    let (w, h, rgba) = cdp.frame.clone().expect("screencast frame");
    assert!(w >= 400 && h >= 400, "frame {w}x{h}");
    assert_eq!(rgba.len(), (w * h * 4) as usize);
    let before = cdp.frames_seen;
    // Takeover input: click the input, type into it.
    cdp.click_ratio(0.30, 0.13).unwrap();
    cdp.type_text("halo takeover").unwrap();
    cdp.press_key("Enter").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while cdp.frames_seen <= before && Instant::now() < deadline {
        cdp.poll();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(cdp.frames_seen > before, "frame after input");
    // Let the typed text paint, then prove dark text pixels in the input.
    for _ in 0..20 {
        cdp.poll();
        std::thread::sleep(Duration::from_millis(100));
    }
    let (_, _, rgba2) = cdp.frame.clone().unwrap();
    let dark = (60..130)
        .flat_map(|y| (10..300).map(move |x| (x, y)))
        .filter(|(x, y)| {
            let i = (y * 480 + x) * 4;
            rgba2[i] < 80 && rgba2[i + 1] < 80 && rgba2[i + 2] < 80
        })
        .count();
    assert!(dark > 50, "typed text pixels: {dark}");
    // Save visual proof of the pane frame.
    let img = image::RgbaImage::from_raw(w, h, rgba2).unwrap();
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("proof/browser-pane.png");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    img.save(&out).unwrap();
}
