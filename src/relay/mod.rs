//! Reaching a machine that is not on your tailnet: `rdc share` dials out to an `rdc relay`, and
//! a client holding the relay's token joins it with the one-time code shown on that machine.
//!
//! The relay forwards the daemon's own HTTP requests as WebSocket frames, so `rdc share` runs
//! the same routes, validation and audit log as `rdc serve`.

mod client;
pub mod server;
pub mod share;
#[cfg(test)]
mod tests;

pub use client::PairedDesktop;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::time::Duration;

pub const TOKEN_ENV: &str = "RDC_RELAY_TOKEN";
const MIN_TOKEN_LEN: usize = 32;
/// Room for a full-resolution multi-monitor PNG.
const MAX_FRAME: usize = 64 << 20;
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
    let (head, body) = rest.split_at_checked(u32::from_be_bytes(*len) as usize)?;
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
