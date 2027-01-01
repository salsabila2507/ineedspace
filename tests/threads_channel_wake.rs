// regression: thread list/open, channel wake, delivery status,
// team API run agent.
use ineedspace::mailbox;
use ineedspace::store::{Message, Store};
use ineedspace::turn::{clear_context, open_thread};
use std::io::{Read, Write};
use std::path::PathBuf;

fn tmp_store(tag: &str) -> (Store, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "ins-reg-{tag}-{}-{}", ineedspace::store::now_ms(),
        std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    (Store::open(&root).unwrap(), root)
}

fn msg(role: &str, text: &str) -> Message {
    Message { role: role.into(), kind: "text".into(),
              text: text.into(), ts_ms: ineedspace::store::now_ms() }
}

#[test]
fn thread_list_and_open_swaps_without_deleting() {
    let (store, _root) = tmp_store("threads");
    let a = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    store.append_message(&a.id, &msg("user", "hunt target pertama")).unwrap();
    store.append_message(&a.id, &msg("agent", "siap")).unwrap();
    clear_context(&store, &a).unwrap();
    store.append_message(&a.id, &msg("user", "chat kedua")).unwrap();

    let threads = store.threads(&a.id);
    assert_eq!(threads.len(), 2, "{threads:?}");
    assert!(threads[0].current);
    assert_eq!(threads[0].title, "chat kedua");
    assert_eq!(threads[1].title, "hunt target pertama");
    assert_eq!(threads[1].messages, 2);

    // Opening the archive swaps it in; the chat we left is archived.
    open_thread(&store, &a, &threads[1].id).unwrap();
    let history = store.history(&a.id);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].text, "hunt target pertama");
    let threads = store.threads(&a.id);
    assert_eq!(threads.len(), 2);
    assert!(threads.iter().any(|t| !t.current && t.title == "chat kedua"));

    // Forged/traversal ids never open.
    assert!(open_thread(&store, &a, "../chat.jsonl").is_err());
    assert!(open_thread(&store, &a, "archive-1-2-zz.jsonl").is_err());
    assert!(open_thread(&store, &a, "archive-1-2-ab.jsonl").is_err());
}

#[test]
fn channel_post_wakes_other_agents_only() {
    let (store, _root) = tmp_store("channel");
    let scout = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let hunter = store.create_agent("Hunter", 1, "embedded", "m", None).unwrap();
    let recon = store.create_agent("Recon", 2, "embedded", "m", None).unwrap();

    let (_post, deliveries) = mailbox::channel_post_waking(
        &store, &scout.id, "hunt", "target baru di scope").unwrap();
    assert_eq!(deliveries.len(), 2);
    assert!(mailbox::inbox(&store, &scout.id).is_empty(), "sender not woken");
    assert_eq!(mailbox::inbox(&store, &hunter.id).len(), 1);
    assert_eq!(mailbox::inbox(&store, &recon.id).len(), 1);
    assert!(mailbox::inbox(&store, &hunter.id)[0].from.starts_with("channel:"));

    // Forged channel sender via deliver is refused.
    assert!(mailbox::deliver(&store, "channel:hunt", &hunter.id, "spoof").is_err());

    // Wake runs recipients and acks; status flips queued -> acked.
    let d = &deliveries[0];
    assert_eq!(mailbox::delivery_status(&store, d.id).unwrap().state, "queued");
    let mut ran: Vec<String> = Vec::new();
    let out = mailbox::wake_recipients(&store, &mut |agent, prompt| {
        ran.push(agent.to_string());
        assert!(prompt.contains("do not post back"), "{prompt}");
        Ok("done".into())
    });
    assert_eq!(out.len(), 2);
    assert_eq!(ran.len(), 2);
    assert_eq!(mailbox::delivery_status(&store, d.id).unwrap().state, "acked");
    assert!(mailbox::inbox(&store, &hunter.id).is_empty());

    // Owner post wakes everyone.
    let (_p, all) = mailbox::channel_post_waking(
        &store, "owner", "hunt", "gas semua").unwrap();
    assert_eq!(all.len(), 3);
}

fn req(port: u16, method: &str, path: &str, token: &str, body: &str)
    -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _ = write!(s,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len());
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let code: u16 = out.split_whitespace().nth(1)
        .and_then(|c| c.parse().ok()).unwrap_or(0);
    (code, out)
}

#[test]
fn team_api_run_and_delivery_status() {
    let (store, _root) = tmp_store("api");
    let scout = store.create_agent("Scout", 0, "embedded", "m", None).unwrap();
    let (port, _h) = ineedspace::team::serve(
        Store::open(&store.root).unwrap(), 0).unwrap();
    let token = std::fs::read_to_string(
        ineedspace::team::token_path(&store)).unwrap().trim().to_string();

    // Unknown agent: 404, nothing queued.
    let (code, _) = req(port, "POST", "/run", &token,
        r#"{"agent":"nope","text":"halo"}"#);
    assert_eq!(code, 404);
    // Sender is forced to api: claiming another sender is ignored.
    let (code, _) = req(port, "POST", "/run", &token,
        r#"{"agent":"Scout","from":"owner","text":"halo"}"#);
    assert_eq!(code, 202);

    let (code, body) = req(port, "POST", "/run", &token,
        r#"{"agent":"Scout","text":"cek scope"}"#);
    assert_eq!(code, 202, "{body}");
    let json: serde_json::Value = serde_json::from_str(
        body.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let id = json["delivery"].as_str().unwrap().to_string();
    assert_eq!(json["agent"], scout.id);
    assert_eq!(json["status"], "queued");

    let (code, body) = req(port, "GET", &format!("/delivery?id={id}"), &token, "");
    assert_eq!(code, 200);
    assert!(body.contains("\"queued\""), "{body}");
    let (code, body) = req(port, "GET", "/deliveries?agent=Scout", &token, "");
    assert_eq!(code, 200);
    assert!(body.contains(&id), "{body}");
    let (code, _) = req(port, "GET", "/delivery?id=999999", &token, "");
    assert_eq!(code, 404);

    // Mail to a typo agent is 404 now, not a silent queue.
    let (code, _) = req(port, "POST", "/mail", &token,
        r#"{"from":"api","to":"ghost","text":"halo"}"#);
    assert_eq!(code, 404);
}
