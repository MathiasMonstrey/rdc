//! `rdc share`: offers this machine's desktop through a relay for as long as it runs.

use super::*;
use crate::config::AuditConfig;
use crate::desktop::Desktop;
use crate::proto::{Capability, Identity, RdcError};
use crate::server::auth::error_response;
use crate::server::{
    AppState,
    audit::{Audit, Entry, sanitize},
    routes,
};
use axum::{Router, body::Body, http::Request, response::Response};
use futures::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use std::sync::Arc;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tower::ServiceExt;

/// Under the relay's own reply timeout. Requests run one at a time, so a capture that never
/// returns would otherwise block the rest of the session.
const ANSWER_LIMIT: Duration = Duration::from_secs(20);

pub async fn run(relay: &str, desktop: Arc<dyn Desktop>, cfg: &AuditConfig, clipboard: bool) -> Result<()> {
    let mut audit = Audit::open(cfg, "shared").context("opening the audit log")?;
    if let Some(p) = audit.path() {
        println!("Every action is logged in {}", p.display());
    }
    if let Some(url) = &cfg.stream {
        audit.stream_to(url, cfg.stream_token.as_deref()).context("audit stream")?;
    }
    for (name, granted) in crate::permissions::request() {
        if !granted {
            println!("Allow \"{name}\" for rdc in System Settings > Privacy & Security, then start it again.");
        }
    }
    let mut caps = vec![Capability::View, Capability::Input];
    if clipboard {
        caps.push(Capability::Clipboard);
    }
    let audit = Arc::new(audit);
    let result = tokio::select! {
        r = share(relay, desktop, audit.clone(), caps, ANSWER_LIMIT, |n| println!("{}", describe(n))) => r,
        _ = tokio::time::sleep(MAX_SESSION) => {
            println!("Stopped after {} hours. Start again if you still need help.", MAX_SESSION.as_secs() / 3600);
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => {
            println!("Stopped. Nobody can control this computer any more.");
            Ok(())
        }
    };
    audit.shutdown().await;
    result
}

fn describe(n: &Notice) -> String {
    match n {
        Notice::Code { code, valid_secs } => format!(
            "\n    Code: {}\n\nIt works once, within {} minutes. Whoever you give it to can see and control this \
             computer.\nClose this window or press Ctrl+C to stop.",
            sanitize(code),
            valid_secs / 60
        ),
        Notice::Paired => "Connected. This computer is now being controlled. Close this window to stop.".into(),
        Notice::Ended { reason } => format!("Ended by the relay: {}.", sanitize(reason)),
    }
}

/// Serve requests until the relay ends the session or the connection drops.
pub(super) async fn share(
    relay: &str,
    desktop: Arc<dyn Desktop>,
    audit: Arc<Audit>,
    caps: Vec<Capability>,
    answer_limit: Duration,
    mut on_notice: impl FnMut(&Notice),
) -> Result<()> {
    let mut url = check_relay_url(relay)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme).map_err(|_| anyhow::anyhow!("invalid relay URL {relay:?}"))?;
    url.set_path(&format!("{}/share", url.path().trim_end_matches('/')));

    let caller = Identity { login: None, node: "relay".into(), tags: vec![], ip: "relay".into(), caps };
    let app = routes::router_for(AppState { desktop, audit: audit.clone() }, caller.clone());
    let limits = WebSocketConfig::default().max_message_size(Some(MAX_FRAME)).max_frame_size(Some(MAX_FRAME));
    let (mut ws, _) = tokio_tungstenite::connect_async_with_config(url.as_str(), Some(limits), false)
        .await
        .with_context(|| format!("connecting to {relay}"))?;
    let mut paired = false;
    loop {
        let msg = tokio::time::timeout(SILENCE_LIMIT, ws.next())
            .await
            .context("the relay stopped responding")?
            .context("the relay closed the connection")?
            .context("lost the connection to the relay")?;
        match msg {
            Message::Text(t) => {
                let notice: Notice = serde_json::from_str(&t).context("unexpected message from the relay")?;
                on_notice(&notice);
                paired |= notice == Notice::Paired;
                if matches!(notice, Notice::Ended { .. }) {
                    return Ok(());
                }
            }
            Message::Binary(_) if !paired => anyhow::bail!("the relay sent a request before anyone entered the code"),
            Message::Binary(frame) => {
                let (head, body) = decode::<RequestHead>(&frame).context("malformed request from the relay")?;
                let (id, method, uri) = (head.id, head.method.clone(), head.uri.clone());
                let reply = match tokio::time::timeout(answer_limit, answer(&app, head, body)).await {
                    Ok(r) => r?,
                    Err(_) => {
                        let e = RdcError::Backend("this computer took too long; the action may still happen".into());
                        let path = uri.split('?').next().unwrap_or_default();
                        audit.record(Entry::new(&caller.ip, Some(&caller), &method, path).error(500, e.message()));
                        reply_frame(id, error_response(&e)).await?
                    }
                };
                ws.send(Message::Binary(reply.into())).await.context("lost the connection to the relay")?;
            }
            Message::Close(_) => anyhow::bail!("the relay closed the connection"),
            _ => {}
        }
    }
}

async fn answer(app: &Router, head: RequestHead, body: &[u8]) -> Result<Vec<u8>> {
    let req = Request::builder()
        .method(head.method.as_str())
        .uri(&head.uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_vec()))
        .context("malformed request from the relay")?;
    reply_frame(head.id, app.clone().oneshot(req).await?).await
}

async fn reply_frame(id: u64, resp: Response) -> Result<Vec<u8>> {
    let (parts, body) = resp.into_parts();
    let headers =
        parts.headers.iter().filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string()))).collect();
    let body = body.collect().await?.to_bytes();
    Ok(encode(&ResponseHead { id, status: parts.status.as_u16(), headers }, &body))
}
