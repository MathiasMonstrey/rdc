//! `rdc relay`: pairs one outbound `rdc share` connection with one token-holding client.

use super::*;
use crate::desktop::remote::{H_RECT, H_SIZE};
use crate::proto::{PairRequest, PairResponse, RdcError};
use crate::server::auth::error_response;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        OriginalUri, Path, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// Under the 30 s timeout of `RemoteDesktop`, so the caller sees our error and not its own.
const REPLY_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Clone, Copy)]
pub struct Limits {
    pub code_ttl: Duration,
    pub idle: Duration,
    pub waiting: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { code_ttl: Duration::from_secs(600), idle: Duration::from_secs(1800), waiting: 16 }
    }
}

struct Forward {
    method: Method,
    uri: String,
    body: Bytes,
    reply: oneshot::Sender<(ResponseHead, Vec<u8>)>,
}

struct Waiting {
    session: String,
    requests: mpsc::Sender<Forward>,
    paired: oneshot::Sender<()>,
}

#[derive(Default)]
struct Table {
    waiting: HashMap<String, Waiting>,
    sessions: HashMap<String, mpsc::Sender<Forward>>,
}

struct Relay {
    token: [u8; 32],
    limits: Limits,
    table: Mutex<Table>,
}

pub async fn run(bind: SocketAddr, token: &str) -> Result<()> {
    let app = router(token, Limits::default());
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("bind {bind}"))?;
    tracing::info!("rdc relay on http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

pub fn router(token: &str, limits: Limits) -> Router {
    let relay = Arc::new(Relay { token: Sha256::digest(token).into(), limits, table: Mutex::default() });
    Router::new()
        .route("/v1/pair", post(pair_h))
        .route("/s/{session}/v1/{*path}", any(forward_h))
        .layer(middleware::from_fn_with_state(relay.clone(), require_token))
        .route("/share", get(share_h))
        .with_state(relay)
}

async fn require_token(State(relay): State<Arc<Relay>>, req: Request, next: Next) -> Response {
    let given = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    // Comparing digests keeps the comparison time independent of how much of the token matches.
    let ok = given.is_some_and(|t| <[u8; 32]>::from(Sha256::digest(t)) == relay.token);
    if !ok {
        tracing::warn!(path = req.uri().path(), "rejected: missing or wrong token");
        return error_response(&RdcError::Unauthorized("missing or wrong relay token".into()));
    }
    next.run(req).await
}

async fn pair_h(State(relay): State<Arc<Relay>>, Json(req): Json<PairRequest>) -> Response {
    let code: String = req.code.chars().filter(char::is_ascii_digit).collect();
    match relay.pair(&code) {
        Some(session) => {
            tracing::info!("paired");
            Json(PairResponse { session }).into_response()
        }
        None => error_response(&RdcError::NotFound("that code is wrong, expired or already used".into())),
    }
}

async fn forward_h(
    State(relay): State<Arc<Relay>>,
    Path((session, _)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    body: Bytes,
) -> Response {
    let ended = || error_response(&RdcError::NotFound("the shared computer is no longer connected".into()));
    let Some(requests) = relay.table.lock().unwrap().sessions.get(&session).cloned() else { return ended() };
    let full = uri.path_and_query().map(|p| p.as_str()).unwrap_or_default();
    let Some(uri) = full.strip_prefix(&format!("/s/{session}")).map(str::to_owned) else { return ended() };
    let (reply, answer) = oneshot::channel();
    if requests.send(Forward { method, uri, body, reply }).await.is_err() {
        return ended();
    }
    match tokio::time::timeout(REPLY_TIMEOUT, answer).await {
        Ok(Ok((head, body))) => {
            let status = StatusCode::from_u16(head.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut resp = Response::builder().status(status);
            for name in [header::CONTENT_TYPE.as_str(), H_RECT, H_SIZE] {
                if let Some(v) = head.headers.get(name) {
                    resp = resp.header(name, v);
                }
            }
            resp.body(body.into()).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Ok(Err(_)) => ended(),
        Err(_) => error_response(&RdcError::Backend("the shared computer did not answer in time".into())),
    }
}

async fn share_h(State(relay): State<Arc<Relay>>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(MAX_FRAME).max_frame_size(MAX_FRAME).on_upgrade(move |socket| async move {
        relay.host(socket).await;
    })
}

/// Removes a share's code and session however its connection ends.
struct Registration {
    relay: Arc<Relay>,
    code: String,
    session: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut t = self.relay.table.lock().unwrap();
        // The code may already belong to a later share.
        if t.waiting.get(&self.code).is_some_and(|w| w.session == self.session) {
            t.waiting.remove(&self.code);
        }
        t.sessions.remove(&self.session);
    }
}

impl Relay {
    fn register(
        self: &Arc<Self>,
        requests: mpsc::Sender<Forward>,
        paired: oneshot::Sender<()>,
    ) -> Option<Registration> {
        let mut t = self.table.lock().unwrap();
        if t.waiting.len() >= self.limits.waiting {
            return None;
        }
        let code = loop {
            let c = format!("{:08}", u64::from_be_bytes(random()) % 100_000_000);
            if !t.waiting.contains_key(&c) {
                break c;
            }
        };
        let session: String = random::<32>().iter().map(|b| format!("{b:02x}")).collect();
        t.waiting.insert(code.clone(), Waiting { session: session.clone(), requests, paired });
        Some(Registration { relay: self.clone(), code, session })
    }

    fn pair(&self, code: &str) -> Option<String> {
        let mut t = self.table.lock().unwrap();
        let w = t.waiting.remove(code)?;
        w.paired.send(()).ok()?;
        t.sessions.insert(w.session.clone(), w.requests);
        Some(w.session)
    }

    async fn host(self: Arc<Self>, mut socket: WebSocket) {
        let (tx, requests) = mpsc::channel(8);
        let (paired_tx, paired) = oneshot::channel();
        let reason = match self.register(tx, paired_tx) {
            Some(reg) => self.session(&mut socket, &reg, requests, paired).await,
            None => Some("the relay is busy, try again later"),
        };
        if let Some(reason) = reason {
            tracing::info!(reason, "share ended");
            let _ = send(&mut socket, &Notice::Ended { reason: reason.into() }).await;
            let _ = socket.send(Message::Close(None)).await;
        } else {
            tracing::info!("share disconnected");
        }
    }

    /// Returns why the relay ended the connection, or `None` if the other side did.
    async fn session(
        &self,
        socket: &mut WebSocket,
        reg: &Registration,
        mut requests: mpsc::Receiver<Forward>,
        mut paired: oneshot::Receiver<()>,
    ) -> Option<&'static str> {
        let code = format!("{}-{}", &reg.code[..4], &reg.code[4..]);
        send(socket, &Notice::Code { code, valid_secs: self.limits.code_ttl.as_secs() }).await?;
        let mut is_paired = false;
        let mut pending: HashMap<u64, oneshot::Sender<(ResponseHead, Vec<u8>)>> = HashMap::new();
        let mut next_id = 0;
        let mut ping = tokio::time::interval(PING_EVERY);
        let mut heard = Instant::now();
        let mut deadline = Instant::now() + self.limits.code_ttl;
        loop {
            tokio::select! {
                r = &mut paired, if !is_paired => {
                    r.ok()?;
                    is_paired = true;
                    deadline = Instant::now() + self.limits.idle;
                    send(socket, &Notice::Paired).await?;
                }
                Some(f) = requests.recv(), if is_paired => {
                    deadline = Instant::now() + self.limits.idle;
                    next_id += 1;
                    pending.retain(|_, reply| !reply.is_closed());
                    let head = RequestHead { id: next_id, method: f.method.to_string(), uri: f.uri };
                    socket.send(Message::Binary(encode(&head, &f.body).into())).await.ok()?;
                    pending.insert(next_id, f.reply);
                }
                msg = socket.recv() => {
                    heard = Instant::now();
                    match msg?.ok()? {
                        Message::Binary(frame) => {
                            let Some((head, body)) = decode::<ResponseHead>(&frame) else {
                                return Some("malformed reply");
                            };
                            if let Some(reply) = pending.remove(&head.id) {
                                let _ = reply.send((head, body.to_vec()));
                            }
                        }
                        Message::Close(_) => return None,
                        _ => {}
                    }
                }
                _ = ping.tick() => {
                    if heard.elapsed() > SILENCE_LIMIT {
                        return None;
                    }
                    socket.send(Message::Ping(Bytes::new())).await.ok()?;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Some(if is_paired { "no activity" } else { "the code expired" });
                }
            }
        }
    }
}

async fn send(socket: &mut WebSocket, notice: &Notice) -> Option<()> {
    let json = serde_json::to_string(notice).expect("notices serialize");
    socket.send(Message::Text(json.into())).await.ok()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("the OS random source works");
    b
}
