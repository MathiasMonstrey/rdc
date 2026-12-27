//! The real relay on a loopback port, a real `share` connection and the real client, with a
//! fake desktop at the far end.

use super::server::{Limits, router};
use super::*;
use crate::config::AuditConfig;
use crate::desktop::{Desktop, remote::RemoteDesktop};
use crate::proto::{InputAction, RdcError, ScreenshotReq};
use crate::server::audit::{Audit, tail};
use crate::server::tests::FakeDesktop;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const TOKEN: &str = "test-token-test-token-test-token-test";

async fn relay(limits: Limits) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, router(TOKEN, limits)).await });
    url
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
            share::share(&url, d, audit, Duration::from_millis(500), |n| {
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
    assert_eq!(c.clipboard_get().await.unwrap(), "clip");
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
    assert!(matches!(third.notice().await, Notice::Ended { reason } if reason.contains("busy")));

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
