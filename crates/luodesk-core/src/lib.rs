//! Ordered replayable events, materialized state and serialized approval resolution.
use luodesk_protocol::*;
use luodesk_security::{internal, now_ms};
use luodesk_storage::{ApprovalAudit, Storage};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{Arc, Mutex, RwLock},
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

#[derive(Clone)]
pub struct EventBus {
    inner: Arc<Mutex<BusInner>>,
    sender: broadcast::Sender<EventEnvelope>,
}
struct BusInner {
    seq: u64,
    events: VecDeque<EventEnvelope>,
}
impl Default for EventBus {
    fn default() -> Self {
        let (sender, _) = broadcast::channel(512);
        Self {
            inner: Arc::new(Mutex::new(BusInner {
                seq: 0,
                events: VecDeque::new(),
            })),
            sender,
        }
    }
}
impl EventBus {
    pub fn publish(&self, event: DomainEvent) -> EventEnvelope {
        let mut b = self.inner.lock().expect("event lock");
        b.seq = b.seq.checked_add(1).expect("event sequence exhausted");
        let e = EventEnvelope {
            seq: b.seq,
            event_id: uuid::Uuid::new_v4().to_string(),
            timestamp_ms: now_ms(),
            event,
        };
        b.events.push_back(e.clone());
        if b.events.len() > 512 {
            b.events.pop_front();
        }
        let _ = self.sender.send(e.clone());
        e
    }
    pub fn seq(&self) -> u64 {
        self.inner.lock().expect("event lock").seq
    }
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.sender.subscribe()
    }
    pub fn events_since(&self, last: u64) -> Option<Vec<EventEnvelope>> {
        let b = self.inner.lock().expect("event lock");
        if last > b.seq || b.events.front().is_some_and(|e| last < e.seq - 1) {
            None
        } else {
            Some(b.events.iter().filter(|e| e.seq > last).cloned().collect())
        }
    }
}
#[derive(Clone)]
pub struct StateStore {
    inner: Arc<RwLock<State>>,
    pub events: EventBus,
    approval_lock: Arc<AsyncMutex<()>>,
}
struct State {
    host: String,
    agents: BTreeMap<String, AgentSummary>,
    sessions: BTreeMap<String, SessionDetail>,
    approvals: BTreeMap<String, ApprovalRequestItem>,
    resolved: BTreeMap<String, String>,
    music: MusicState,
    system: SystemMetrics,
    covers: BTreeMap<String, (String, Vec<u8>)>,
}
impl StateStore {
    pub fn new(host: String) -> Self {
        Self {
            inner: Arc::new(RwLock::new(State {
                host,
                agents: BTreeMap::new(),
                sessions: BTreeMap::new(),
                approvals: BTreeMap::new(),
                resolved: BTreeMap::new(),
                music: MusicState::default(),
                system: SystemMetrics::default(),
                covers: BTreeMap::new(),
            })),
            events: EventBus::default(),
            approval_lock: Arc::new(AsyncMutex::new(())),
        }
    }
    pub fn snapshot(&self) -> StateSnapshot {
        let s = self.inner.read().expect("state lock");
        let mut sessions: Vec<_> = s
            .sessions
            .values()
            .map(|detail| {
                let mut session = detail.session.clone();
                session.pending_approval_count = s
                    .approvals
                    .values()
                    .filter(|a| a.session_id == session.id && a.status == ApprovalStatus::Pending)
                    .count() as u32;
                if session.pending_approval_count > 0 {
                    session.work_state = AgentWorkState::WaitingApproval;
                }
                session
            })
            .collect();
        // Both tablet clients use the first session when an agent is selected.
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at_ms));
        let agents = s
            .agents
            .values()
            .map(|summary| {
                let mut agent = summary.clone();
                agent.active_session_count = sessions
                    .iter()
                    .filter(|session| {
                        session.agent_id == agent.id
                            && matches!(
                                session.work_state,
                                AgentWorkState::Working | AgentWorkState::WaitingApproval
                            )
                    })
                    .count() as u32;
                agent.pending_approval_count = s
                    .approvals
                    .values()
                    .filter(|a| a.agent_id == agent.id && a.status == ApprovalStatus::Pending)
                    .count() as u32;
                agent.work_state = if agent.pending_approval_count > 0 {
                    AgentWorkState::WaitingApproval
                } else if agent.active_session_count > 0 {
                    AgentWorkState::Working
                } else {
                    AgentWorkState::Idle
                };
                agent
            })
            .collect();
        StateSnapshot {
            protocol_version: PROTOCOL_VERSION.into(),
            seq: self.events.seq(),
            server_time_ms: now_ms(),
            host_name: s.host.clone(),
            agents,
            sessions,
            pending_approvals: s
                .approvals
                .values()
                .filter(|a| a.status == ApprovalStatus::Pending)
                .cloned()
                .collect(),
            music: s.music.clone(),
            system: s.system.clone(),
        }
    }
    pub fn upsert_agent(&self, a: AgentSummary) {
        self.inner
            .write()
            .expect("state lock")
            .agents
            .insert(a.id.clone(), a);
    }
    pub fn upsert_session(&self, s: SessionSummary) {
        let mut state = self.inner.write().expect("state lock");
        state
            .sessions
            .entry(s.id.clone())
            .and_modify(|d| d.session = s.clone())
            .or_insert(SessionDetail {
                session: s,
                messages: vec![],
                tools: vec![],
                diffs: vec![],
                approvals: vec![],
            });
    }
    // A history read must not replay old messages as new WebSocket activity,
    // advance the session timestamp, or overwrite live items received mid-read.
    pub fn merge_history(
        &self,
        id: &str,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolExecutionRecord>,
    ) -> ApiResult<()> {
        let mut state = self.inner.write().expect("state lock");
        let detail = state
            .sessions
            .get_mut(id)
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "session not found"))?;
        let mut seen: HashSet<_> = detail.messages.iter().map(|m| m.id.clone()).collect();
        detail
            .messages
            .extend(messages.into_iter().filter(|m| seen.insert(m.id.clone())));
        detail.messages.sort_by_key(|m| m.created_at_ms);
        let mut seen: HashSet<_> = detail.tools.iter().map(|t| t.id.clone()).collect();
        detail
            .tools
            .extend(tools.into_iter().filter(|t| seen.insert(t.id.clone())));
        detail.tools.sort_by_key(|t| t.started_at_ms);
        Ok(())
    }

    pub fn detail(&self, id: &str) -> ApiResult<SessionDetail> {
        let s = self.inner.read().expect("state lock");
        let mut d = s
            .sessions
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "session not found"))?;
        d.approvals = s
            .approvals
            .values()
            .filter(|a| a.session_id == id)
            .cloned()
            .collect();
        d.session.pending_approval_count = d
            .approvals
            .iter()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .count() as u32;
        Ok(d)
    }
    pub fn approvals(&self) -> Vec<ApprovalRequestItem> {
        self.inner
            .read()
            .expect("state lock")
            .approvals
            .values()
            .cloned()
            .collect()
    }
    pub fn add_approval(&self, a: ApprovalRequestItem) {
        let mut s = self.inner.write().expect("state lock");
        if s.approvals.contains_key(&a.id) {
            return;
        }
        s.approvals.insert(a.id.clone(), a.clone());
        self.events
            .publish(DomainEvent::ApprovalRequested { approval: a });
    }
    pub fn message_delta(
        &self,
        session: &str,
        id: &str,
        role: MessageRole,
        delta: &str,
        reasoning: Option<String>,
        done: bool,
    ) {
        let mut s = self.inner.write().expect("state lock");
        if let Some(d) = s.sessions.get_mut(session) {
            let now = now_ms();
            let index = d.messages.iter().position(|m| m.id == id);
            let m = if let Some(i) = index {
                &mut d.messages[i]
            } else {
                d.messages.push(ChatMessage {
                    id: id.into(),
                    session_id: session.into(),
                    agent_id: d.session.agent_id.clone(),
                    role,
                    content: String::new(),
                    reasoning: None,
                    is_streaming: true,
                    created_at_ms: now,
                    updated_at_ms: now,
                });
                d.messages.last_mut().expect("inserted")
            };
            m.content.push_str(delta);
            if let Some(r) = &reasoning {
                m.reasoning.get_or_insert_default().push_str(r);
            }
            m.is_streaming = !done;
            m.updated_at_ms = now;
            d.session.last_message_preview = Some(m.content.chars().take(160).collect());
            d.session.updated_at_ms = now;
            self.events.publish(DomainEvent::AgentMessageDelta {
                agent_id: d.session.agent_id.clone(),
                session_id: session.into(),
                message_id: id.into(),
                role,
                delta: delta.into(),
                reasoning_delta: reasoning,
                done,
            });
        }
    }
    pub fn tool(&self, t: ToolExecutionRecord, diff: Option<FileDiffRecord>) {
        let mut s = self.inner.write().expect("state lock");
        if let Some(d) = s.sessions.get_mut(&t.session_id) {
            if let Some(old) = d.tools.iter_mut().find(|x| x.id == t.id) {
                *old = t.clone();
            } else {
                d.tools.push(t.clone());
            }
            if let Some(f) = &diff {
                if let Some(old) = d.diffs.iter_mut().find(|x| x.id == f.id) {
                    *old = f.clone();
                } else {
                    d.diffs.push(f.clone());
                }
            }
            self.events.publish(DomainEvent::AgentToolExecuted {
                agent_id: t.agent_id.clone(),
                session_id: t.session_id.clone(),
                tool: t,
                diff,
            });
        }
    }
    pub fn set_work(&self, id: &str, work: AgentWorkState) {
        if let Some(d) = self.inner.write().expect("state lock").sessions.get_mut(id) {
            d.session.work_state = work;
            d.session.updated_at_ms = now_ms();
        }
    }
    pub fn put_cover(&self, key: String, mime: String, bytes: Vec<u8>) {
        let mut s = self.inner.write().expect("state lock");
        if s.covers.len() >= 16 {
            s.covers.clear();
        }
        s.covers.insert(key, (mime, bytes));
    }
    pub fn cover(&self, key: &str) -> Option<(String, Vec<u8>)> {
        self.inner
            .read()
            .expect("state lock")
            .covers
            .get(key)
            .cloned()
    }
    pub fn set_music(&self, music: MusicState, event: Option<DomainEvent>) {
        let mut s = self.inner.write().expect("state lock");
        s.music = music;
        if let Some(e) = event {
            self.events.publish(e);
        }
    }
    pub fn set_metrics(&self, metrics: SystemMetrics) {
        let mut s = self.inner.write().expect("state lock");
        s.system = metrics.clone();
        self.events
            .publish(DomainEvent::SystemMetricsUpdated { metrics });
    }
    pub fn validate_resolution(
        &self,
        id: &str,
        p: &ResolveApprovalPayload,
    ) -> ApiResult<Option<ApprovalRequestItem>> {
        let s = self.inner.read().map_err(internal)?;
        let a = s
            .approvals
            .get(id)
            .ok_or_else(|| ApiError::new(ErrorCode::ApprovalNotFound, "approval not found"))?;
        if a.agent_id != p.agent_id || a.session_id != p.session_id || a.request_id != p.request_id
        {
            return Err(ApiError::new(
                ErrorCode::ApprovalSessionMismatch,
                "approval identity mismatch",
            ));
        }
        if s.sessions
            .get(&a.session_id)
            .is_some_and(|d| d.session.protected_self || d.session.read_only)
        {
            return Err(ApiError::new(
                ErrorCode::ProtectedSession,
                "protected session",
            ));
        }
        if a.status != ApprovalStatus::Pending {
            if s.resolved.get(id) == Some(&p.idempotency_key) {
                return Ok(Some(a.clone()));
            }
            return Err(ApiError::new(
                ErrorCode::ApprovalAlreadyResolved,
                "approval already resolved",
            ));
        }
        if p.idempotency_key.trim().is_empty() {
            return Err(ApiError::new(
                ErrorCode::InvalidArgument,
                "idempotencyKey is required",
            ));
        }
        Ok(None)
    }
    /// Serialize validation, upstream acknowledgement, audit and publication.
    pub async fn resolve_approval<F, Fut>(
        &self,
        db: &Storage,
        id: &str,
        payload: &ResolveApprovalPayload,
        device: &str,
        upstream: F,
    ) -> ApiResult<ApprovalRequestItem>
    where
        F: FnOnce(ApprovalRequestItem, ResolveApprovalPayload) -> Fut,
        Fut: std::future::Future<Output = ApiResult<()>>,
    {
        let _guard = self.approval_lock.lock().await;
        if let Some(existing) = self.validate_resolution(id, payload)? {
            return Ok(existing);
        }
        let approval = self
            .inner
            .read()
            .map_err(internal)?
            .approvals
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::new(ErrorCode::ApprovalNotFound, "approval not found"))?;
        upstream(approval, payload.clone()).await?;
        self.commit_resolution(db, id, payload, device).await
    }
    async fn commit_resolution(
        &self,
        db: &Storage,
        id: &str,
        p: &ResolveApprovalPayload,
        device: &str,
    ) -> ApiResult<ApprovalRequestItem> {
        let mut a = self
            .inner
            .read()
            .map_err(internal)?
            .approvals
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::new(ErrorCode::ApprovalNotFound, "approval not found"))?;
        let now = now_ms();
        db.append_audit(ApprovalAudit {
            id: uuid::Uuid::new_v4().to_string(),
            approval_id: id.into(),
            request_id: a.request_id.clone(),
            agent_id: a.agent_id.clone(),
            session_id: a.session_id.clone(),
            kind: a.kind,
            risk_level: a.risk_level,
            decision: p.decision,
            resolved_by_device_id: device.into(),
            note: p.note.clone(),
            idempotency_key: p.idempotency_key.clone(),
            created_at_ms: now,
        })
        .await
        .map_err(internal)?;
        a.status = match p.decision {
            ApprovalDecision::Approve => ApprovalStatus::Approved,
            ApprovalDecision::Deny => ApprovalStatus::Denied,
        };
        a.resolved_at_ms = Some(now);
        a.resolved_by_device_id = Some(device.into());
        a.resolution_note = p.note.clone();
        let mut s = self.inner.write().map_err(internal)?;
        s.approvals.insert(id.into(), a.clone());
        s.resolved.insert(id.into(), p.idempotency_key.clone());
        self.events.publish(DomainEvent::ApprovalResolved {
            approval_id: id.into(),
            request_id: a.request_id.clone(),
            agent_id: a.agent_id.clone(),
            session_id: a.session_id.clone(),
            status: a.status,
            resolved_by_device_id: Some(device.into()),
            resolved_at_ms: now,
        });
        Ok(a)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_replay_and_order() {
        let b = EventBus::default();
        let mut rx = b.subscribe();
        for i in 1..=513 {
            assert_eq!(
                b.publish(DomainEvent::ConnectionLost {
                    reason: "test".into()
                })
                .seq,
                i
            );
        }
        assert!(b.events_since(0).is_none());
        assert_eq!(b.events_since(1).unwrap().len(), 512);
        assert!(b.events_since(514).is_none());
        assert!(b.events_since(513).unwrap().is_empty());
        assert_eq!(
            rx.try_recv().unwrap_err(),
            broadcast::error::TryRecvError::Lagged(1)
        );
    }
}
