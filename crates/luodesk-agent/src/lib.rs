//! Capability-enforced adapter dispatch shared by REST and approval handling.
use async_trait::async_trait;
use luodesk_core::StateStore;
use luodesk_protocol::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};
#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn summary(&self) -> AgentSummary;
    async fn list_sessions(&self) -> ApiResult<Vec<SessionSummary>>;
    async fn create_session(&self, request: CreateSessionRequest) -> ApiResult<SessionSummary>;
    async fn send_message(&self, session: &str, content: &str) -> ApiResult<()>;
    async fn abort(&self, session: &str) -> ApiResult<()>;
    async fn resolve_approval(
        &self,
        approval: &ApprovalRequestItem,
        payload: &ResolveApprovalPayload,
    ) -> ApiResult<()>;
    async fn load_session_history(&self, _session: &str) -> ApiResult<()> {
        Ok(())
    }
}
#[derive(Clone)]
pub struct AgentRegistry {
    adapters: Arc<RwLock<BTreeMap<String, Arc<dyn AgentAdapter>>>>,
    pub state: StateStore,
}
impl AgentRegistry {
    pub fn new(state: StateStore) -> Self {
        Self {
            adapters: Arc::default(),
            state,
        }
    }
    pub fn register(&self, adapter: Arc<dyn AgentAdapter>) {
        let s = adapter.summary();
        self.state.upsert_agent(s.clone());
        self.adapters
            .write()
            .expect("registry lock")
            .insert(s.id, adapter);
    }
    pub fn get(&self, id: &str) -> ApiResult<Arc<dyn AgentAdapter>> {
        self.adapters
            .read()
            .expect("registry lock")
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::new(ErrorCode::AgentUnavailable, "agent is not registered"))
    }
    pub async fn refresh(&self) {
        let adapters: Vec<_> = self
            .adapters
            .read()
            .expect("registry lock")
            .values()
            .cloned()
            .collect();
        for a in adapters {
            if let Ok(sessions) = a.list_sessions().await {
                for s in sessions {
                    self.state.upsert_session(s);
                }
            }
            self.state.upsert_agent(a.summary());
        }
    }
    pub fn guard_session(&self, agent: &str, id: &str) -> ApiResult<SessionSummary> {
        let s = self.state.detail(id)?.session;
        if s.agent_id != agent {
            return Err(ApiError::new(
                ErrorCode::InvalidArgument,
                "agent/session mismatch",
            ));
        }
        if s.protected_self || s.read_only {
            return Err(ApiError::new(
                ErrorCode::ProtectedSession,
                "session is protected or read only",
            ));
        }
        Ok(s)
    }
    fn capability(
        &self,
        agent: &str,
        check: impl FnOnce(&AgentCapabilities) -> bool,
    ) -> ApiResult<Arc<dyn AgentAdapter>> {
        let a = self.get(agent)?;
        if !check(&a.summary().capabilities) {
            return Err(ApiError::new(
                ErrorCode::CapabilityUnsupported,
                "agent does not support this operation",
            ));
        }
        Ok(a)
    }
    pub async fn create(&self, p: CreateSessionRequest) -> ApiResult<SessionSummary> {
        let a = self.capability(&p.agent_id, |c| c.create_session)?;
        let s = a.create_session(p).await?;
        self.state.upsert_session(s.clone());
        Ok(s)
    }
    pub async fn send(&self, id: &str, p: SendMessageRequest) -> ApiResult<()> {
        self.guard_session(&p.agent_id, id)?;
        let a = self.capability(&p.agent_id, |c| c.send_message)?;
        a.send_message(id, &p.content).await
    }
    pub async fn abort(&self, id: &str, p: AbortSessionRequest) -> ApiResult<()> {
        self.guard_session(&p.agent_id, id)?;
        let a = self.capability(&p.agent_id, |c| c.abort_turn)?;
        a.abort(id).await
    }
    pub async fn resolve(
        &self,
        a: &ApprovalRequestItem,
        p: &ResolveApprovalPayload,
    ) -> ApiResult<()> {
        self.guard_session(&p.agent_id, &p.session_id)?;
        let adapter = self.capability(&p.agent_id, |c| c.approvals)?;
        adapter.resolve_approval(a, p).await
    }
    pub async fn load_session_history(&self, id: &str) -> ApiResult<()> {
        let detail = self.state.detail(id)?;
        if let Ok(adapter) = self.get(&detail.session.agent_id)
            && let Err(error) = adapter.load_session_history(id).await
            && detail.messages.is_empty()
        {
            return Err(error);
        }
        Ok(())
    }
}
