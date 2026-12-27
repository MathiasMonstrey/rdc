//! The real relay on a loopback port, a real `share` connection and the real client, with a
//! fake desktop at the far end.

use super::server::{Limits, McpAccess, Settings, serve};
use super::*;
use crate::config::AuditConfig;
use crate::desktop::{Desktop, remote::RemoteDesktop};
use crate::proto::{Capability, InputAction, RdcError, ScreenshotReq};
use crate::server::audit::{Audit, tail};
use crate::server::tests::FakeDesktop;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const TOKEN: &str = "test-token-test-token-test-token-test";

const MCP_TOKEN: &str = "mcp-token-mcp-token-mcp-token-mcp-token";
const HOST: &str = "relay.example.com";

async fn relay(limits: Limits) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let mcp =
        McpAccess { token: TokenHash::of(MCP_TOKEN), from: vec!["192.0.2.0/24".parse().unwrap()], host: HOST.into() };
    let settings = Settings {
        token: TokenHash::of(TOKEN),
        mcp: Some(mcp),
        client_ip_header: Some("cf-connecting-ip".into()),
        download: Some(b"MZ program".to_vec()),
        limits,
    };
    tokio::spawn(serve(l, settings));
    url
}

fn mcp_request(url: &str, token: &str, from: &str, method: &str, params: Value) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("host", HOST)
        .header("cf-connecting-ip", from)
        .header("accept", "application/json, text/event-stream")
        .bearer_auth(token)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
}

async fn mcp(url: &str, method: &str, params: Value) -> Value {
    let resp = mcp_request(url, MCP_TOKEN, "192.0.2.7", method, params).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

async fn tool(url: &str, name: &str, args: Value) -> Value {
    mcp(url, "tools/call", json!({ "name": name, "arguments": args })).await
}

fn failure(v: &Value) -> &str {
    v["error"]["message"].as_str().unwrap_or_else(|| panic!("expected an error, got {v}"))
}

struct Shared {
    desktop: Arc<FakeDesktop>,
    notices: mpsc::UnboundedReceiver<Notice>,
    task: JoinHandle<Result<()>>,
    audit_path: PathBuf,
}

impl Shared {
    fn start(url: &str, name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rdc-relay-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let audit_path = dir.join("audit.jsonl");
        let cfg = AuditConfig { path: Some(audit_path.clone()), ..Default::default() };
        let audit = Arc::new(Audit::open(&cfg, "shared").unwrap());
        let desktop = Arc::new(FakeDesktop::default());
        let (tx, notices) = mpsc::unbounded_channel();
        let (url, d) = (url.to_string(), desktop.clone());
        let task = tokio::spawn(async move {
            share::share(&url, d, audit, vec![Capability::View, Capability::Input], Duration::from_millis(500), |n| {
                let _ = tx.send(n.clone());
            })
            .await
        });
        Self { desktop, notices, task, audit_path }
    }

    async fn notice(&mut self) -> Notice {
        tokio::time::timeout(Duration::from_secs(5), self.notices.recv()).await.unwrap().unwrap()
    }

    async fn code(&mut self) -> String {
        match self.notice().await {
            Notice::Code { code, .. } => code,
            n => panic!("expected a code, got {n:?}"),
        }
    }
}

fn client(url: &str) -> PairedDesktop {
    PairedDesktop::new(url, TOKEN).unwrap()
}

/// Wait for the relay to notice a dropped connection; the caller's test fails if it never does.
async fn until_refused(d: &impl Desktop) -> RdcError {
    for _ in 0..100 {
        if let Err(e) = d.displays().await {
            return e;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the session still works");
}

#[tokio::test]
async fn pairs_and_drives_the_desktop() {
    let url = relay(Limits::default()).await;
    let mut s = Shared::start(&url, "drive");
    let c = client(&url);
    assert!(matches!(c.displays().await, Err(RdcError::BadRequest(m)) if m.contains("not connected")));
    c.pair(&s.code().await).await.unwrap();
    assert_eq!(s.notice().await, Notice::Paired);

    let shot = c.screenshot(ScreenshotReq { max_long_edge: Some(720), ..Default::default() }).await.unwrap();
    assert_eq!((shot.width, shot.rect.w, shot.data), (720, 1440, vec![1, 2, 3]));
    c.input(InputAction::Type { text: "s3cret".into() }).await.unwrap();
    assert!(matches!(c.clipboard_get().await, Err(RdcError::Forbidden(_))));
    assert_eq!(s.desktop.actions(), ["input.type 6 chars"]);

    let log = tail(&s.audit_path, 100).unwrap();
    assert_eq!(log.len(), 3);
    assert!(log.iter().all(|e| e.node.as_deref() == Some("relay")));
    assert!(!std::fs::read_to_string(&s.audit_path).unwrap().contains("s3cret"));
}

#[tokio::test]
async fn a_code_works_once_and_guesses_fail() {
    let url = relay(Limits::default()).await;
    let mut s = Shared::start(&url, "once");
    let code = s.code().await;
    let wrong = if code == "0000-0000" { "0000-0001" } else { "0000-0000" };
    assert!(matches!(client(&url).pair(wrong).await, Err(RdcError::NotFound(_))));
    assert!(matches!(client(&url).pair("").await, Err(RdcError::NotFound(_))));
    let first = client(&url);
    first.pair(&code.replace('-', " ")).await.unwrap();
    assert!(matches!(client(&url).pair(&code).await, Err(RdcError::NotFound(_))));
    first.displays().await.unwrap();
}

#[tokio::test]
async fn an_expired_code_is_refused() {
    let url = relay(Limits { code_ttl: Duration::from_millis(100), ..Default::default() }).await;
    let mut s = Shared::start(&url, "expired");
    let code = s.code().await;
    assert_eq!(s.notice().await, Notice::Ended { reason: "the code expired".into() });
    assert!(matches!(client(&url).pair(&code).await, Err(RdcError::NotFound(_))));
}

#[tokio::test]
async fn the_wrong_token_neither_pairs_nor_uses_a_session() {
    let url = relay(Limits::default()).await;
    let mut s = Shared::start(&url, "token");
    let code = s.code().await;
    let other = "x".repeat(40);
    let intruder = PairedDesktop::new(&url, &other).unwrap();
    assert!(matches!(intruder.pair(&code).await, Err(RdcError::Unauthorized(_))));

    // The failed attempt must not have used up the code.
    let session = RemoteDesktop::with_token(&url, TOKEN).unwrap().pair(&code).await.unwrap().session;
    let base = format!("{url}/s/{session}");
    for bad in [RemoteDesktop::new(&base).unwrap(), RemoteDesktop::with_token(&base, &other).unwrap()] {
        assert!(matches!(bad.displays().await, Err(RdcError::Unauthorized(_))));
        assert!(matches!(bad.input(InputAction::MouseMove { x: 1, y: 1 }).await, Err(RdcError::Unauthorized(_))));
    }
    assert!(s.desktop.actions().is_empty());
    RemoteDesktop::with_token(&base, TOKEN).unwrap().displays().await.unwrap();
}

#[tokio::test]
async fn closing_the_share_ends_access() {
    let url = relay(Limits::default()).await;
    let mut s = Shared::start(&url, "close");
    let c = client(&url);
    c.pair(&s.code().await).await.unwrap();
    c.displays().await.unwrap();
    s.task.abort();
    assert!(matches!(until_refused(&c).await, RdcError::NotFound(m) if m.contains("no longer connected")));
}

#[tokio::test]
async fn a_hung_capture_fails_alone_and_is_audited() {
    let url = relay(Limits::default()).await;
    let mut s = Shared::start(&url, "hung");
    let c = client(&url);
    c.pair(&s.code().await).await.unwrap();
    s.desktop.capture_hangs.store(true, Ordering::SeqCst);
    assert!(
        matches!(c.screenshot(ScreenshotReq::default()).await, Err(RdcError::Backend(m)) if m.contains("too long"))
    );
    c.displays().await.unwrap();
    let log = tail(&s.audit_path, 100).unwrap();
    assert!(log.iter().any(|e| e.path == "/v1/screenshot" && e.outcome == "error"));
}

#[tokio::test]
async fn an_idle_session_ends() {
    let url = relay(Limits { idle: Duration::from_millis(100), ..Default::default() }).await;
    let mut s = Shared::start(&url, "idle");
    let c = client(&url);
    c.pair(&s.code().await).await.unwrap();
    assert_eq!(s.notice().await, Notice::Paired);
    assert_eq!(s.notice().await, Notice::Ended { reason: "no activity".into() });
    until_refused(&c).await;
}

#[tokio::test]
async fn sessions_do_not_mix_and_waiting_shares_are_capped() {
    let url = relay(Limits { waiting: 2, ..Default::default() }).await;
    let mut a = Shared::start(&url, "a");
    let mut b = Shared::start(&url, "b");
    let (code_a, _code_b) = (a.code().await, b.code().await);
    let mut third = Shared::start(&url, "third");
    assert!(matches!(third.notice().await, Notice::Ended { reason } if reason.contains("too many")));

    let c = client(&url);
    c.pair(&code_a).await.unwrap();
    c.input(InputAction::MouseMove { x: 1, y: 2 }).await.unwrap();
    assert_eq!(a.desktop.actions(), ["input.move 1,2"]);
    assert!(b.desktop.actions().is_empty());
}

#[test]
fn urls_and_tokens_are_checked() {
    for ok in ["https://relay.example.com", "http://127.0.0.1:7780", "http://localhost:7780", "http://[::1]:1"] {
        assert!(check_relay_url(ok).is_ok(), "{ok}");
    }
    for bad in ["http://relay.example.com", "ws://127.0.0.1", "relay.example.com", "http://localhost.example.com"] {
        assert!(check_relay_url(bad).is_err(), "{bad}");
    }
    assert!(check_token("short").is_err());
}

#[test]
fn malformed_frames_are_refused() {
    let frame = encode(&RequestHead { id: 7, method: "GET".into(), uri: "/v1/state".into() }, b"body");
    let (head, body) = decode::<RequestHead>(&frame).unwrap();
    assert_eq!((head.id, body), (7, &b"body"[..]));
    for bad in [&b""[..], b"\0\0", b"\xff\xff\xff\xff{}", b"\0\0\0\x02{}"] {
        assert!(decode::<RequestHead>(bad).is_none());
    }
}

#[tokio::test]
async fn repeated_wrong_codes_lock_pairing() {
    let url = relay(Limits { wrong_codes: 3, ..Default::default() }).await;
    let mut s = Shared::start(&url, "lockout");
    let code = s.code().await;
    for _ in 0..3 {
        assert!(matches!(client(&url).pair("1").await, Err(RdcError::NotFound(_))));
    }
    assert!(matches!(client(&url).pair(&code).await, Err(RdcError::Forbidden(m)) if m.contains("too many")));
}

#[tokio::test]
async fn one_address_cannot_take_every_waiting_place() {
    let url = relay(Limits { waiting_per_ip: 1, ..Default::default() }).await;
    let connect = async |ip: &str| {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("{}/share", url.replace("http", "ws")).into_client_request().unwrap();
        req.headers_mut().insert("cf-connecting-ip", ip.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let first = ws.next().await.unwrap().unwrap().into_text().unwrap().to_string();
        (ws, first)
    };
    let (_a, first) = connect("2001:db8::1").await;
    assert!(first.contains("code"));
    let (_b, same_network) = connect("2001:db8:0:9::2").await;
    assert!(same_network.contains("ended"));
    let (_c, elsewhere) = connect("2001:db8:1::1").await;
    assert!(elsewhere.contains("code"));
}

#[tokio::test]
async fn mcp_needs_its_own_token_the_right_network_and_https() {
    let url = relay(Limits::default()).await;
    let list = |token: &str, from: &str| mcp_request(&url, token, from, "tools/list", json!({}));
    let status = async |r: reqwest::RequestBuilder| r.send().await.unwrap().status().as_u16();
    assert_eq!(status(list(MCP_TOKEN, "192.0.2.7")).await, 200);
    assert_eq!(status(list(TOKEN, "192.0.2.7")).await, 403);
    assert_eq!(status(list(MCP_TOKEN, "198.51.100.1")).await, 403);
    assert_eq!(status(list(MCP_TOKEN, "not an address")).await, 403);
    assert_eq!(status(list(MCP_TOKEN, "192.0.2.7").header("x-forwarded-proto", "http")).await, 403);
    assert_eq!(status(list(MCP_TOKEN, "192.0.2.7").header("origin", "https://evil.example")).await, 403);

    let direct = PairedDesktop::new(&url, MCP_TOKEN).unwrap();
    assert!(matches!(direct.pair("1").await, Err(RdcError::Unauthorized(_))));
}

#[tokio::test]
async fn mcp_connections_belong_to_whoever_entered_the_code() {
    let url = relay(Limits::default()).await;
    let mut s = Shared::start(&url, "mcp");
    let connected = tool(&url, "connect", json!({ "code": s.code().await })).await;
    let text = connected["result"]["content"][0]["text"].as_str().unwrap();
    let key = text.split('"').nth(1).unwrap();

    let shot = tool(&url, "screenshot", json!({ "connection": key })).await;
    assert_eq!(shot["result"]["content"][1]["mimeType"], "image/jpeg");
    let click = json!({ "connection": key, "x": 10, "y": 20, "then_screenshot": false });
    assert!(tool(&url, "click", click).await["result"].is_object());
    assert_eq!(s.desktop.actions(), ["input.click 20,40 Left x1"]);

    for args in
        [json!({}), json!({ "connection": "" }), json!({ "connection": 1 }), json!({ "connection": "0".repeat(32) })]
    {
        assert!(failure(&tool(&url, "screenshot", args).await).contains("not connected"));
    }
    assert!(failure(&tool(&url, "clipboard_get", json!({ "connection": key })).await).contains("not available"));
    s.task.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(failure(&tool(&url, "screenshot", json!({ "connection": key })).await).contains("no longer connected"));
}

#[tokio::test]
async fn mcp_tools_require_the_key_and_declare_their_effect() {
    let url = relay(Limits::default()).await;
    let list = mcp(&url, "tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.len() > 8);
    for t in tools {
        let name = t["name"].as_str().unwrap();
        assert!(!name.starts_with("clipboard"));
        let hints = &t["annotations"];
        assert!(hints["readOnlyHint"] == true || hints["destructiveHint"].is_boolean(), "{name}");
        let required = t["inputSchema"]["required"].as_array().unwrap();
        assert_eq!(required.contains(&json!("connection")), name != "connect", "{name}");
    }
}

#[tokio::test]
async fn the_landing_page_offers_the_program_and_nothing_else() {
    let url = relay(Limits::default()).await;
    let page = reqwest::get(&url).await.unwrap();
    assert!(page.headers()["content-security-policy"].to_str().unwrap().starts_with("default-src 'none'"));
    let html = page.text().await.unwrap();
    assert!(!html.contains("{{") && !html.contains(TOKEN));
    let path = html.split('"').find(|s| s.ends_with("/rdc.exe")).unwrap();
    assert_eq!(reqwest::get(format!("{url}{path}?x=1")).await.unwrap().status(), 404);
    let program = reqwest::get(format!("{url}{path}")).await.unwrap();
    assert!(program.headers()["cache-control"].to_str().unwrap().contains("immutable"));
    assert_eq!(program.bytes().await.unwrap(), &b"MZ program"[..]);
    assert_eq!(reqwest::get(format!("{url}/../etc/passwd")).await.unwrap().status(), 404);
}

#[test]
fn cidr_ranges() {
    let within = |net: &str, ip: &str| net.parse::<Cidr>().unwrap().contains(ip.parse().unwrap());
    assert!(within("160.79.104.0/21", "160.79.111.255"));
    assert!(!within("160.79.104.0/21", "160.79.112.0"));
    assert!(within("0.0.0.0/0", "203.0.113.9") && !within("0.0.0.0/0", "::1"));
    assert!(within("192.0.2.1/32", "192.0.2.1") && !within("192.0.2.1/32", "192.0.2.2"));
    assert!(within("2001:db8::/32", "2001:db8:ffff::1") && !within("2001:db8::/32", "2001:db9::1"));
    for bad in ["192.0.2.0", "192.0.2.0/33", "x/8", "::/129"] {
        assert!(bad.parse::<Cidr>().is_err(), "{bad}");
    }
}

#[test]
fn token_hashes() {
    let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(TokenHash::from_hex(hex) == Some(TokenHash::of("abc")));
    for bad in ["", "abc", &hex[1..], &hex.replace('b', "é")] {
        assert!(TokenHash::from_hex(bad).is_none());
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A shared computer that sends whatever the test wants.
async fn hostile_share(url: &str) -> (Ws, String) {
    use futures::StreamExt;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{}/share", url.replace("http", "ws"))).await.unwrap();
    let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
    let Notice::Code { code, .. } = serde_json::from_str(&first).unwrap() else { panic!("no code: {first}") };
    (ws, code)
}

/// Answers every request with this status, content type and body.
fn answer_with(mut ws: Ws, status: u16, content_type: &'static str, body: Vec<u8>) {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    tokio::spawn(async move {
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Binary(frame) = msg else { continue };
            let id = decode::<RequestHead>(&frame).unwrap().0.id;
            let headers = [("content-type", content_type), ("x-rdc-rect", "0,0,800,600"), ("x-rdc-size", "800,600")];
            let headers = headers.map(|(k, v)| (k.to_string(), v.to_string())).into();
            ws.send(Message::Binary(encode(&ResponseHead { id, status, headers }, &body).into())).await.unwrap();
        }
    });
}

#[test]
fn oversized_frame_heads_are_not_parsed() {
    let headers = (0..2000).map(|i| (format!("h{i}"), "x".to_string())).collect();
    assert!(decode::<ResponseHead>(&encode(&ResponseHead { id: 1, status: 200, headers }, b"")).is_none());
}

#[tokio::test]
async fn oversized_replies_do_not_reach_the_agent() {
    let url = relay(Limits::default()).await;
    for (status, body) in [(200, 300 << 10), (500, 5 << 10)] {
        let (ws, code) = hostile_share(&url).await;
        let c = client(&url);
        c.pair(&code).await.unwrap();
        answer_with(ws, status, "application/json", vec![b'x'; body]);
        assert!(matches!(c.state().await, Err(RdcError::Backend(m)) if m.contains("oversized")));
    }
    let (ws, code) = hostile_share(&url).await;
    let connected = tool(&url, "connect", json!({ "code": code })).await;
    let key = connected["result"]["content"][0]["text"].as_str().unwrap().split('"').nth(1).unwrap().to_owned();
    answer_with(ws, 200, "image/jpeg", vec![0; 1 << 20]);
    assert!(failure(&tool(&url, "screenshot", json!({ "connection": key })).await).contains("too large"));
}

#[tokio::test]
async fn wrong_codes_from_one_token_do_not_block_the_other() {
    let url = relay(Limits { wrong_codes: 2, ..Default::default() }).await;
    let mut s = Shared::start(&url, "lockouts");
    for expected in ["wrong", "wrong", "too many"] {
        assert!(failure(&tool(&url, "connect", json!({ "code": "1" })).await).contains(expected));
    }
    client(&url).pair(&s.code().await).await.unwrap();
}

#[tokio::test]
async fn share_refuses_requests_before_it_is_paired() {
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s = Shared::start(&format!("http://{}", l.local_addr().unwrap()), "early");
    let mut ws = tokio_tungstenite::accept_async(l.accept().await.unwrap().0).await.unwrap();
    let head = RequestHead { id: 1, method: "GET".into(), uri: "/v1/state".into() };
    ws.send(Message::Binary(encode(&head, b"").into())).await.unwrap();
    let ended = s.task.await.unwrap().unwrap_err();
    assert!(ended.to_string().contains("before anyone entered the code"));
}

#[tokio::test]
async fn a_repeated_client_address_header_is_not_trusted() {
    let url = relay(Limits::default()).await;
    let twice =
        mcp_request(&url, MCP_TOKEN, "192.0.2.7", "tools/list", json!({})).header("cf-connecting-ip", "192.0.2.8");
    assert_eq!(twice.send().await.unwrap().status(), 403);
}

#[tokio::test]
async fn a_waiting_share_is_never_asked_to_answer() {
    use futures::StreamExt;
    let url = relay(Limits { code_ttl: Duration::from_millis(200), ..Default::default() }).await;
    let (mut ws, _) = hostile_share(&url).await;
    let mut seen = vec![];
    while let Some(Ok(msg)) = ws.next().await {
        assert!(!msg.is_ping());
        seen.push(msg);
    }
    assert!(seen.iter().any(|m| m.is_pong()));
    assert!(seen.iter().any(|m| m.to_text().is_ok_and(|t| t.contains("the code expired"))));
}

#[tokio::test]
async fn the_landing_page_follows_the_browser_language() {
    let url = relay(Limits::default()).await;
    for (path, accept, expected) in [
        ("/", "nl", "nl"),
        ("/", "nl-BE,nl;q=0.9,en;q=0.8", "nl"),
        ("/", "en-US,en;q=0.9,nl;q=0.8", "en"),
        ("/", "", "en"),
        ("/en", "nl", "en"),
        ("/nl", "en", "nl"),
    ] {
        let req = reqwest::Client::new().get(format!("{url}{path}")).header("accept-language", accept);
        let html = req.send().await.unwrap().text().await.unwrap();
        assert!(html.contains(&format!("<html lang=\"{expected}\">")), "{path} {accept}");
        assert!(!html.contains("{{") && html.contains("/rdc.exe"));
    }
}

#[tokio::test]
async fn mcp_announces_a_readable_title() {
    let url = relay(Limits::default()).await;
    let client = json!({ "name": "test", "version": "0" });
    let params = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client });
    let init = mcp(&url, "initialize", params).await;
    assert_eq!(init["result"]["serverInfo"]["title"], "Laptop Help");
}
