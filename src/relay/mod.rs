//! Reaching a machine that is not on your tailnet: `rdc share` dials out to an `rdc relay`, and
//! a client holding the relay's token joins it with the one-time code shown on that machine.
//!
//! The relay forwards the daemon's own HTTP requests as WebSocket frames, so `rdc share` runs
//! the same routes, validation and audit log as `rdc serve`.

mod cidr;
mod client;
mod mcp;
pub mod server;
pub mod share;
#[cfg(test)]
mod tests;
mod text;

pub use cidr::Cidr;
pub use client::PairedDesktop;
pub use text::Lang;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::time::Duration;

pub const TOKEN_ENV: &str = "RDC_RELAY_TOKEN";
pub const TOKEN_HASH_ENV: &str = "RDC_RELAY_TOKEN_SHA256";
pub const MCP_TOKEN_HASH_ENV: &str = "RDC_RELAY_MCP_TOKEN_SHA256";
const MIN_TOKEN_LEN: usize = 32;
/// Room for a full-resolution multi-monitor PNG.
const MAX_FRAME: usize = 32 << 20;
/// Both ends enforce this, so neither has to trust the other to end a forgotten session.
const MAX_SESSION: Duration = Duration::from_secs(2 * 3600);
/// Bounds what parsing a frame from an untrusted peer can allocate.
const MAX_HEAD: usize = 16 << 10;
const PING_EVERY: Duration = Duration::from_secs(20);
/// Either side gives up on a peer that has been silent this long.
const SILENCE_LIMIT: Duration = Duration::from_secs(60);

/// Relay to `rdc share`, as text frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Notice {
    Code { code: String, valid_secs: u64 },
    Paired,
    Ended { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct RequestHead {
    id: u64,
    method: String,
    uri: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResponseHead {
    id: u64,
    status: u16,
    headers: BTreeMap<String, String>,
}

/// Binary frame: big-endian u32 head length, JSON head, raw body.
fn encode(head: &impl Serialize, body: &[u8]) -> Vec<u8> {
    let head = serde_json::to_vec(head).expect("frame heads serialize");
    let mut out = Vec::with_capacity(4 + head.len() + body.len());
    out.extend((head.len() as u32).to_be_bytes());
    out.extend(head);
    out.extend(body);
    out
}

fn decode<H: DeserializeOwned>(frame: &[u8]) -> Option<(H, &[u8])> {
    let (len, rest) = frame.split_first_chunk::<4>()?;
    let len = u32::from_be_bytes(*len) as usize;
    if len > MAX_HEAD {
        return None;
    }
    let (head, body) = rest.split_at_checked(len)?;
    Some((serde_json::from_slice(head).ok()?, body))
}

/// The relay compiled in with `RDC_DEFAULT_RELAY`, so `rdc` can be started by double-clicking it.
pub fn default_url() -> Option<String> {
    option_env!("RDC_DEFAULT_RELAY").filter(|u| !u.is_empty()).map(str::to_owned)
}

pub fn token_from_env() -> Result<String> {
    let token = std::env::var(TOKEN_ENV).with_context(|| format!("{TOKEN_ENV} is not set"))?;
    check_token(&token)?;
    Ok(token)
}

fn check_token(token: &str) -> Result<()> {
    if token.len() < MIN_TOKEN_LEN {
        anyhow::bail!("{TOKEN_ENV} must be at least {MIN_TOKEN_LEN} characters");
    }
    Ok(())
}

/// The relay only ever holds SHA-256 digests; its tokens are random, so a digest reveals nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TokenHash([u8; 32]);

impl TokenHash {
    fn of(token: impl AsRef<[u8]>) -> Self {
        use sha2::{Digest, Sha256};
        Self(Sha256::digest(token).into())
    }

    fn from_hex(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = [0; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(Self(out))
    }

    pub fn from_env(name: &str) -> Result<Option<Self>> {
        match std::env::var(name) {
            Ok(v) => Self::from_hex(&v).map(Some).with_context(|| format!("{name} must be 64 hex characters")),
            Err(_) => Ok(None),
        }
    }
}

fn random_hex<const N: usize>() -> String {
    random::<N>().iter().map(|b| format!("{b:02x}")).collect()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("the OS random source works");
    b
}

/// Screens, keystrokes and the token cross this link, so plain HTTP is for loopback only.
fn check_relay_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("invalid relay URL {url:?}"))?;
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if loopback => Ok(parsed),
        _ => anyhow::bail!("relay URL must start with https:// (http:// only for localhost), got {url:?}"),
    }
}
