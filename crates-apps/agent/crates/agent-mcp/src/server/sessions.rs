//! Bound legacy HTTP sessions independently of workspace and job lifetimes.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::Stream;
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::session::{
    ServerSseMessage, SessionId, SessionManager,
};
use tokio::sync::Mutex;

const MAX_SESSIONS: usize = 256;
const SESSION_IDLE: Duration = Duration::from_secs(3_600);

/// Only the eviction order belongs here. The SDK owns each session, its
/// inactivity timer and all request and response streams.
pub(super) struct Sessions {
    local: LocalSessionManager,
    recent: Mutex<VecDeque<SessionId>>,
}

impl Default for Sessions {
    fn default() -> Self {
        let mut local = LocalSessionManager::default();
        local.session_config.keep_alive = Some(SESSION_IDLE);
        local.session_config.sse_retry = None;
        Self {
            local,
            recent: Mutex::default(),
        }
    }
}

impl SessionManager for Sessions {
    type Error = <LocalSessionManager as SessionManager>::Error;
    type Transport = <LocalSessionManager as SessionManager>::Transport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        // Serialize admission so concurrent handshakes cannot exceed the cap.
        let mut recent = self.recent.lock().await;
        if recent.len() >= MAX_SESSIONS
            && let Some(oldest) = recent.front()
        {
            self.local.close_session(oldest).await?;
            recent.pop_front();
        }
        let (id, transport) = self.local.create_session().await?;
        recent.push_back(id.clone());
        Ok((id, transport))
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        let mut recent = self.recent.lock().await;
        if !self.local.has_session(id).await? {
            return Ok(false);
        }
        recent.retain(|entry| entry != id);
        recent.push_back(id.clone());
        Ok(true)
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        self.local.close_session(id).await?;
        self.recent.lock().await.retain(|entry| entry != id);
        Ok(())
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        self.local.initialize_session(id, message).await
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.local.create_stream(id, message).await
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.local.accept_message(id, message).await
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.local.create_standalone_stream(id).await
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.local.resume(id, last_event_id).await
    }
}
