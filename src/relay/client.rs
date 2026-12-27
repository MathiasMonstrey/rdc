use super::{check_relay_url, check_token};
use crate::desktop::{Desktop, remote::RemoteDesktop};
use crate::proto::*;
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::RwLock;

/// A `Desktop` that has no target until [`PairedDesktop::pair`] succeeds.
pub struct PairedDesktop {
    relay: String,
    token: String,
    current: RwLock<Option<Arc<RemoteDesktop>>>,
}

impl PairedDesktop {
    pub fn new(relay: &str, token: &str) -> anyhow::Result<Self> {
        check_relay_url(relay)?;
        check_token(token)?;
        Ok(Self { relay: relay.trim_end_matches('/').into(), token: token.into(), current: RwLock::new(None) })
    }

    pub async fn pair(&self, code: &str) -> Result<()> {
        let paired = RemoteDesktop::with_token(&self.relay, &self.token)?.pair(code).await?;
        let session = format!("{}/s/{}", self.relay, paired.session);
        *self.current.write().await = Some(Arc::new(RemoteDesktop::with_token(&session, &self.token)?));
        Ok(())
    }

    async fn target(&self) -> Result<Arc<RemoteDesktop>> {
        self.current.read().await.clone().ok_or_else(|| {
            RdcError::BadRequest("not connected; ask for the code shown by `rdc share` and use `connect`".into())
        })
    }
}

#[async_trait]
impl Desktop for PairedDesktop {
    async fn displays(&self) -> Result<Vec<Display>> {
        self.target().await?.displays().await
    }
    async fn screenshot(&self, req: ScreenshotReq) -> Result<Screenshot> {
        self.target().await?.screenshot(req).await
    }
    async fn windows(&self) -> Result<Vec<Window>> {
        self.target().await?.windows().await
    }
    async fn focus(&self, target: WindowTarget) -> Result<()> {
        self.target().await?.focus(target).await
    }
    async fn input(&self, action: InputAction) -> Result<()> {
        self.target().await?.input(action).await
    }
    async fn clipboard_get(&self) -> Result<String> {
        self.target().await?.clipboard_get().await
    }
    async fn clipboard_set(&self, text: String) -> Result<()> {
        self.target().await?.clipboard_set(text).await
    }
    async fn state(&self) -> Result<State> {
        self.target().await?.state().await
    }
}
