//! `rdc relay`: pairs one outbound `rdc share` connection with one token-holding client.

use super::cidr::Cidr;
use super::*;
use crate::desktop::remote::{H_RECT, H_SIZE};
use crate::proto::{PairRequest, PairResponse, RdcError};
use crate::server::auth::error_response;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        ConnectInfo, OriginalUri, Path, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{any, get, post},
};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// Under the 30 s timeout of `RemoteDesktop`, so the caller sees our error and not its own.
const REPLY_TIMEOUT: Duration = Duration::from_secs(25);
/// A computer that stops reading must not be able to hold up the session's own time limits.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Replies other than images: what a computer may make us relay to an agent and its chat history.
const MAX_JSON_REPLY: usize = 256 << 10;
const MAX_ERROR_REPLY: usize = 4 << 10;

#[derive(Clone, Copy)]
pub struct Limits {
    pub code_ttl: Duration,
    pub idle: Duration,
    pub waiting: usize,
    pub waiting_per_ip: usize,
    /// Wrong codes accepted within `code_ttl` before pairing is refused altogether.
    pub wrong_codes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            code_ttl: Duration::from_secs(600),
            idle: Duration::from_secs(900),
            waiting: 64,
            waiting_per_ip: 3,
            wrong_codes: 10,
        }
    }
}

/// Who may use `/mcp`. Every condition has to hold.
#[derive(Clone)]
pub struct McpAccess {
    pub token: TokenHash,
    pub from: Vec<Cidr>,
    pub host: String,
}

#[derive(Clone)]
pub struct Settings {
    pub token: TokenHash,
    pub mcp: Option<McpAccess>,
    /// Header in which the proxy reports the client address. Without it the TCP peer is used.
    pub client_ip_header: Option<String>,
    /// Contents of the Windows program offered on the landing page.
    pub download: Option<Vec<u8>>,
    pub limits: Limits,
}

struct Forward {
    method: Method,
    uri: String,
    body: Bytes,
    reply: oneshot::Sender<(ResponseHead, Vec<u8>)>,
}

struct Waiting {
    session: String,
    from: Option<IpAddr>,
    requests: mpsc::Sender<Forward>,
    paired: oneshot::Sender<()>,
}

#[derive(Default)]
struct Table {
    waiting: HashMap<String, Waiting>,
    sessions: HashMap<String, mpsc::Sender<Forward>>,
    wrong_codes: HashMap<Caller, Vec<Instant>>,
}

/// Counted apart, so that one leaked token cannot block pairing for the other.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Caller {
    Client,
    Hosted,
}

struct Relay {
    settings: Settings,
    /// Lets `/mcp` use the relay's own session routes; it never leaves this process.
    internal: TokenHash,
    table: Mutex<Table>,
}

pub async fn run(bind: SocketAddr, settings: Settings) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("bind {bind}"))?;
    serve(listener, settings).await
}

pub(super) async fn serve(listener: tokio::net::TcpListener, settings: Settings) -> Result<()> {
    let mut addr = listener.local_addr()?;
    tracing::info!(mcp = settings.mcp.is_some(), "rdc relay on http://{addr}");
    if settings.client_ip_header.is_none() {
        tracing::warn!("no --client-ip-header: behind a proxy, all clients share the limits of one address");
    }
    if addr.ip().is_unspecified() {
        addr.set_ip([127, 0, 0, 1].into());
    }
    let app = router(settings, &format!("http://{addr}"))?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

fn router(mut settings: Settings, own_url: &str) -> Result<Router> {
    let landing = settings.download.take().map(landing);
    let internal = random_hex::<32>();
    let mcp = match &settings.mcp {
        Some(access) => Some(mcp::route(own_url, &internal, &access.host)?),
        None => None,
    };
    let relay = Arc::new(Relay { settings, internal: TokenHash::of(&internal), table: Mutex::default() });
    let mut app = Router::new()
        .route("/v1/pair", post(pair_h))
        .route("/s/{session}/v1/{*path}", any(forward_h))
        .layer(middleware::from_fn_with_state(relay.clone(), require_token))
        .route("/share", get(share_h))
        .with_state(relay.clone());
    if let Some(route) = mcp {
        let gate = middleware::from_fn_with_state(relay, require_mcp_access);
        app = app.merge(Router::new().route("/mcp", route).layer(gate));
    }
    if let Some(landing) = landing {
        app = app.merge(landing);
    }
    Ok(app.layer(middleware::from_fn(require_tls)))
}

/// A page to download the program from, so the shared computer needs no address or file by hand.
fn landing(program: Vec<u8>) -> Router {
    let sha: String = TokenHash::of(&program).0.iter().map(|b| format!("{b:02x}")).collect();
    let size = format!("{:.0}", program.len() as f64 / 1e6);
    let path = format!("/{}/rdc.exe", &sha[..16]);
    let program = Bytes::from(program);
    let common = [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ];
    // The path changes with the contents, so a proxy can absorb repeated downloads.
    let file = [
        (header::CACHE_CONTROL, "public, max-age=604800, immutable"),
        (header::CONTENT_TYPE, "application/vnd.microsoft.portable-executable"),
        (header::CONTENT_DISPOSITION, "attachment; filename=\"rdc.exe\""),
    ];
    let page = |html: &str| {
        let html = html.replace("{{SHA256}}", &sha).replace("{{SIZE}}", &size).replace("{{PATH}}", &path);
        ([(header::CACHE_CONTROL, "no-store")], common.clone(), Html(html))
    };
    let (en, nl) = (page(include_str!("landing.html")), page(include_str!("landing.nl.html")));
    let by_language = {
        let (en, nl) = (en.clone(), nl.clone());
        move |h: HeaderMap| async move { if prefers_dutch(&h) { nl } else { en } }
    };
    Router::new()
        .route("/", get(by_language))
        .route("/en", get(move || async move { en }))
        .route("/nl", get(move || async move { nl }))
        .route(
            &path,
            get(move |uri: Uri| async move {
                // A query string would give every request its own cache entry.
                if uri.query().is_some() {
                    return StatusCode::NOT_FOUND.into_response();
                }
                (common, file, program).into_response()
            }),
        )
}

/// Browsers list their languages in order of preference.
fn prefers_dutch(headers: &HeaderMap) -> bool {
    let languages = headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let first = languages.split([',', ';', '-']).next().unwrap_or_default();
    first.trim().eq_ignore_ascii_case("nl")
}

/// The proxy accepts plain HTTP too; refuse it before a token can be used that way.
async fn require_tls(req: Request, next: Next) -> Response {
    if req.headers().get("x-forwarded-proto").is_some_and(|p| p != "https") {
        let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok());
        if let (Some(host), path @ ("/" | "/en" | "/nl"), &Method::GET) = (host, req.uri().path(), req.method()) {
            return Redirect::permanent(&format!("https://{host}{path}")).into_response();
        }
        return error_response(&RdcError::Forbidden("use https".into()));
    }
    next.run(req).await
}

fn bearer(headers: &HeaderMap) -> Option<TokenHash> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(TokenHash::of)
}

fn refused(path: &str, from: Option<IpAddr>) -> Response {
    tracing::warn!(path, ?from, "rejected");
    error_response(&RdcError::Unauthorized("missing or wrong relay token".into()))
}

async fn require_token(State(relay): State<Arc<Relay>>, mut req: Request, next: Next) -> Response {
    // Comparing digests keeps the comparison time independent of how much of the token matches.
    let caller = match bearer(req.headers()) {
        Some(t) if t == relay.settings.token => Caller::Client,
        Some(t) if t == relay.internal => Caller::Hosted,
        _ => return refused(req.uri().path(), relay.client_ip(&req)),
    };
    req.extensions_mut().insert(caller);
    next.run(req).await
}

async fn require_mcp_access(State(relay): State<Arc<Relay>>, req: Request, next: Next) -> Response {
    let from = relay.client_ip(&req);
    let ok = relay.settings.mcp.as_ref().is_some_and(|a| {
        bearer(req.headers()) == Some(a.token) && from.is_some_and(|ip| a.from.iter().any(|c| c.contains(ip)))
    });
    if ok { next.run(req).await } else { refused("/mcp", from) }
}

async fn pair_h(
    State(relay): State<Arc<Relay>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<PairRequest>,
) -> Response {
    let code: String = req.code.chars().filter(char::is_ascii_digit).collect();
    match relay.pair(caller, &code) {
        Err(e) => {
            tracing::warn!("pairing refused: {e}");
            error_response(&e)
        }
        Ok(session) => {
            tracing::info!("paired");
            Json(PairResponse { session }).into_response()
        }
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
    let exchange = async {
        requests.send(Forward { method, uri, body, reply }).await.ok()?;
        answer.await.ok()
    };
    match tokio::time::timeout(REPLY_TIMEOUT, exchange).await {
        Ok(Some((head, body))) => {
            let status = StatusCode::from_u16(head.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let image = head.headers.get("content-type").is_some_and(|t| t.starts_with("image/"));
            let limit = match (status.is_success(), image) {
                (true, true) => MAX_FRAME,
                (true, false) => MAX_JSON_REPLY,
                (false, _) => MAX_ERROR_REPLY,
            };
            if body.len() > limit {
                return error_response(&RdcError::Backend("the shared computer sent an oversized reply".into()));
            }
            let mut resp = Response::builder().status(status);
            for name in [header::CONTENT_TYPE.as_str(), H_RECT, H_SIZE] {
                if let Some(v) = head.headers.get(name) {
                    resp = resp.header(name, v);
                }
            }
            resp.body(body.into()).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Ok(None) => ended(),
        Err(_) => error_response(&RdcError::Backend("the shared computer did not answer in time".into())),
    }
}

async fn share_h(State(relay): State<Arc<Relay>>, ws: WebSocketUpgrade, req: Request) -> Response {
    // One subscriber can hold a whole IPv6 /48.
    let from = relay.client_ip(&req).map(|ip| match ip {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() >> 80 << 80)),
        v4 => v4,
    });
    ws.max_message_size(MAX_FRAME).max_frame_size(MAX_FRAME).on_upgrade(move |socket| async move {
        relay.host(socket, from).await;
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
    fn client_ip(&self, req: &Request) -> Option<IpAddr> {
        match &self.settings.client_ip_header {
            Some(name) => {
                let mut values = req.headers().get_all(name).iter();
                let value = values.next()?;
                if values.next().is_some() {
                    return None;
                }
                value.to_str().ok()?.parse().ok()
            }
            None => req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()),
        }
    }

    fn register(
        self: &Arc<Self>,
        from: Option<IpAddr>,
        requests: mpsc::Sender<Forward>,
        paired: oneshot::Sender<()>,
    ) -> Option<Registration> {
        let mut t = self.table.lock().unwrap();
        let limits = &self.settings.limits;
        let same_ip = t.waiting.values().filter(|w| w.from == from).count();
        if t.waiting.len() >= limits.waiting || same_ip >= limits.waiting_per_ip {
            return None;
        }
        let code = loop {
            let c = format!("{:08}", u64::from_be_bytes(random()) % 100_000_000);
            if !t.waiting.contains_key(&c) {
                break c;
            }
        };
        let session = random_hex::<32>();
        t.waiting.insert(code.clone(), Waiting { session: session.clone(), from, requests, paired });
        Some(Registration { relay: self.clone(), code, session })
    }

    fn pair(&self, caller: Caller, code: &str) -> std::result::Result<String, RdcError> {
        let limits = &self.settings.limits;
        let mut t = self.table.lock().unwrap();
        let wrong = t.wrong_codes.entry(caller).or_default();
        wrong.retain(|at| at.elapsed() < limits.code_ttl);
        if wrong.len() >= limits.wrong_codes {
            return Err(RdcError::Forbidden("too many wrong codes; wait 10 minutes and use a new code".into()));
        }
        let Some(w) = t.waiting.remove(code) else {
            t.wrong_codes.entry(caller).or_default().push(Instant::now());
            return Err(RdcError::NotFound("that code is wrong, expired or already used".into()));
        };
        if w.paired.send(()).is_err() {
            return Err(RdcError::NotFound("that computer is no longer connected".into()));
        }
        t.sessions.insert(w.session.clone(), w.requests);
        Ok(w.session)
    }

    async fn host(self: Arc<Self>, mut socket: WebSocket, from: Option<IpAddr>) {
        let (tx, requests) = mpsc::channel(8);
        let (paired_tx, paired) = oneshot::channel();
        let reason = match self.register(from, tx, paired_tx) {
            Some(reg) => self.session(&mut socket, &reg, requests, paired).await,
            None => Some("too many computers are waiting, try again in a minute"),
        };
        if let Some(reason) = reason {
            tracing::info!(reason, "share ended");
            let _ = send(&mut socket, &Notice::Ended { reason: reason.into() }).await;
            let _ = deliver(&mut socket, Message::Close(None)).await;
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
        let limits = &self.settings.limits;
        let code = format!("{}-{}", &reg.code[..4], &reg.code[4..]);
        send(socket, &Notice::Code { code, valid_secs: limits.code_ttl.as_secs() }).await?;
        let mut ping = tokio::time::interval(PING_EVERY);
        let expiry = Instant::now() + limits.code_ttl;
        // Nothing is read until a token holder has paired, so strangers cannot make us buffer data.
        // The heartbeat is a pong because it gets no answer: closing with unread data loses the reason.
        loop {
            tokio::select! {
                r = &mut paired => {
                    r.ok()?;
                    break;
                }
                _ = ping.tick() => deliver(socket, Message::Pong(Bytes::new())).await?,
                _ = tokio::time::sleep_until(expiry) => return Some("the code expired"),
            }
        }
        send(socket, &Notice::Paired).await?;

        let mut pending: HashMap<u64, oneshot::Sender<(ResponseHead, Vec<u8>)>> = HashMap::new();
        let mut next_id = 0;
        let mut heard = Instant::now();
        let end = Instant::now() + MAX_SESSION;
        let mut idle = Instant::now() + limits.idle;
        loop {
            tokio::select! {
                Some(f) = requests.recv() => {
                    idle = Instant::now() + limits.idle;
                    next_id += 1;
                    pending.retain(|_, reply| !reply.is_closed());
                    let head = RequestHead { id: next_id, method: f.method.to_string(), uri: f.uri };
                    deliver(socket, Message::Binary(encode(&head, &f.body).into())).await?;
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
                    deliver(socket, Message::Ping(Bytes::new())).await?;
                }
                _ = tokio::time::sleep_until(idle) => return Some("no activity"),
                _ = tokio::time::sleep_until(end) => return Some("the time limit was reached"),
            }
        }
    }
}

async fn send(socket: &mut WebSocket, notice: &Notice) -> Option<()> {
    let json = serde_json::to_string(notice).expect("notices serialize");
    deliver(socket, Message::Text(json.into())).await
}

async fn deliver(socket: &mut WebSocket, msg: Message) -> Option<()> {
    tokio::time::timeout(SEND_TIMEOUT, socket.send(msg)).await.ok()?.ok()
}
