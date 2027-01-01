//! regression GUI lane, live CDP: full keyboard forwarding (arrows,
//! Tab/Shift+Tab, Escape, Ctrl+A) and expand viewport resize
//! against a real Chromium. Skips plainly without one.
#[cfg(feature = "gui")]
#[test]
fn cdp_keyboard_forwarding_and_expand_viewport() {
    use ineedspace::browser::{find_chromium, named_key, BrowserKey, CdpBrowser};
    use std::time::{Duration, Instant};
    if find_chromium().is_none() {
        eprintln!("skip: no chromium");
        return;
    }
    // Nested like a real agent folder: the profile session lock
    // is a sibling of the profile dir.
    let profile = std::env::temp_dir().join(format!(
        "ins-reg-gui-{}-{}",
        ineedspace::store::now_ms(),
        std::process::id()
    )).join("browser-profile");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let page_port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            use std::io::{Read, Write};
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = "<body><input id=a><input id=b><script>\
                window.__keys=[];\
                addEventListener('keydown',e=>__keys.push(\
                e.key+'|'+e.code+'|'+(e.ctrlKey?1:0)+'|'+(e.shiftKey?1:0)));\
                </script></body>";
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let url = format!("http://127.0.0.1:{page_port}/");
    let mut cdp = CdpBrowser::connect(&profile, &url).unwrap();
    cdp.wait_loaded();
    cdp.eval_value("document.getElementById('a').focus()").unwrap();
    cdp.type_text("halo").unwrap();
    // ArrowLeft moves the caret; X lands before the final o.
    cdp.dispatch_key(&named_key("ArrowLeft").unwrap()).unwrap();
    cdp.type_text("X").unwrap();
    assert_eq!(
        cdp.eval_value("document.getElementById('a').value").unwrap(),
        serde_json::json!("halXo"));
    // Ctrl+A selects (no "a" typed); typing replaces selection.
    let mut ctrl_a = named_key("a").unwrap();
    ctrl_a.modifiers = 2;
    ctrl_a.text = None;
    cdp.dispatch_key(&ctrl_a).unwrap();
    cdp.type_text("baru").unwrap();
    assert_eq!(
        cdp.eval_value("document.getElementById('a').value").unwrap(),
        serde_json::json!("baru"));
    // Tab to the second field, type, Shift+Tab back, Escape.
    cdp.dispatch_key(&named_key("Tab").unwrap()).unwrap();
    assert_eq!(cdp.eval_value("document.activeElement.id").unwrap(),
        serde_json::json!("b"));
    cdp.type_text("kedua").unwrap();
    let mut shift_tab = named_key("Tab").unwrap();
    shift_tab.modifiers = 8;
    cdp.dispatch_key(&shift_tab).unwrap();
    assert_eq!(cdp.eval_value("document.activeElement.id").unwrap(),
        serde_json::json!("a"));
    cdp.dispatch_key(&named_key("Escape").unwrap()).unwrap();
    cdp.dispatch_key(&BrowserKey {
        key: "ArrowDown".into(), code: "ArrowDown".into(),
        modifiers: 2, text: None, vk: Some(40),
    }).unwrap();
    let keys = cdp.eval_value("__keys.join(' ')").unwrap();
    let keys = keys.as_str().unwrap_or_default().to_string();
    for want in ["ArrowLeft|ArrowLeft|0|0", "a|KeyA|1|0",
                 "Tab|Tab|0|0", "Tab|Tab|0|1",
                 "Escape|Escape|0|0", "ArrowDown|ArrowDown|1|0"] {
        assert!(keys.contains(want), "missing {want} in {keys}");
    }
    // Expand: page really reflows to 1280x800, frame follows.
    assert_eq!(cdp.eval_value("innerWidth").unwrap(),
        serde_json::json!(480));
    cdp.set_viewport(1280, 800).unwrap();
    assert_eq!(cdp.eval_value("innerWidth").unwrap(),
        serde_json::json!(1280));
    assert_eq!(cdp.eval_value("innerHeight").unwrap(),
        serde_json::json!(800));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        cdp.poll();
        if cdp.frame.as_ref().map(|(w, _, _)| *w > 1000).unwrap_or(false)
            || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let (w, h, _) = cdp.frame.clone().expect("expanded frame");
    assert!(w > 1000 && h > 600, "expanded frame {w}x{h}");
    // Shrink returns to the panel slice size; bad sizes refused.
    cdp.set_viewport(480, 720).unwrap();
    assert_eq!(cdp.eval_value("innerWidth").unwrap(),
        serde_json::json!(480));
    assert!(cdp.set_viewport(10, 10).is_err());
    assert!(cdp.set_viewport(4000, 800).is_err());
    drop(cdp);
    let _ = std::fs::remove_dir_all(profile.parent().unwrap());
}
