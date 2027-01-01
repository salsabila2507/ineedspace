// regression: popup targets, image dedupe/budget/downscale.
use ineedspace::store::Store;
use ineedspace::turn::image_attachments;
use std::io::{Read, Write};
use std::path::PathBuf;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}", ineedspace::store::now_ms()));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

#[test]
fn image_dedupe_and_non_image_budget() {
    let (store, _root) = tmp_store("img");
    let a = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let dir = store.agent_dir(&a.id).join("attachments");
    std::fs::create_dir_all(&dir).unwrap();
    // Big non-image first: must not burn the image budget.
    let big = dir.join("big.bin");
    std::fs::write(&big, vec![7u8; 9_000_000]).unwrap();
    let img = image::DynamicImage::new_rgb8(2000, 500);
    let png = dir.join("shot.png");
    img.save(&png).unwrap();
    let prompt = format!("x\n[attached files]\n{}\n{}\n{}",
        big.display(), png.display(), png.display());
    let imgs = image_attachments(&store, &a, &prompt);
    assert_eq!(imgs.len(), 1, "deduped, non-image skipped");
    assert_eq!(imgs[0].mime, "image/jpeg", "downscaled");
}

#[test]
fn popup_target_is_followed_and_switchable() {
    if ineedspace::browser::find_chromium().is_none() {
        eprintln!("no chromium; popup live test skipped");
        return;
    }
    // Local page that opens a popup on click.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if req.contains("/popup") {
                "<title>PopupSignIn</title><body>popup-body</body>"
            } else {
                "<title>Main</title><body><a id=p href='/popup' target='_blank'>open</a></body>"
            };
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let (store, _root) = tmp_store("popup");
    let a = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let profile = ineedspace::browser::profile_dir(&store.agent_dir(&a.id));
    let mut browser = ineedspace::browser::CdpBrowser::connect(
        &profile, &format!("http://127.0.0.1:{port}/")).unwrap();
    browser.wait_loaded();
    let main_id = browser.current_target().to_string();
    // Real mouse click (user activation): a JS .click() on a
    // target=_blank link is popup-blocked in current Chrome.
    let rect = browser.eval_value(
        "(()=>{const r=document.getElementById('p').getBoundingClientRect();\
         return JSON.stringify({x:(r.left+r.width/2)/innerWidth,\
         y:(r.top+r.height/2)/innerHeight})})()").unwrap();
    let rect: serde_json::Value =
        serde_json::from_str(rect.as_str().unwrap()).unwrap();
    browser.click_ratio(
        rect["x"].as_f64().unwrap() as f32,
        rect["y"].as_f64().unwrap() as f32).unwrap();
    // Popup watch follows the new target.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        browser.poll();
        if browser.current_target() != main_id { break; }
        assert!(std::time::Instant::now() < deadline, "popup never followed");
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    assert!(browser.popup_notice.as_deref().unwrap_or("").contains("Popup"),
        "{:?}", browser.popup_notice);
    browser.wait_loaded();
    let text = browser.page_text(1000).unwrap();
    assert!(text.contains("popup-body"), "{text}");
    assert!(browser.targets().len() >= 2);
    // Switch back to the main tab.
    browser.switch_target(&main_id).unwrap();
    browser.wait_loaded();
    assert!(browser.page_text(1000).unwrap().contains("Main"));
}
