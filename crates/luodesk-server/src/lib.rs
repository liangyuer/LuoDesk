//! Embeddable Axum server, authenticated REST API and replayable WebSocket stream.
use axum::{
    Json, Router,
    body::Body,
    extract::{
        ConnectInfo, Path, Query, Request, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use luodesk_agent::AgentRegistry;
use luodesk_core::StateStore;
use luodesk_music::MusicService;
use luodesk_protocol::*;
use luodesk_security::{PairingManager, ReplayGuard, TokenManager, internal, now_ms};
use luodesk_storage::Storage;
use luodesk_system::{MetricsCollector, TransportProbe};
use serde::Deserialize;
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Instant};
use tokio::sync::{broadcast, oneshot};
use tower_http::{
    cors::CorsLayer,
    services::{ServeDir, ServeFile},
};
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: String,
    pub port: u16,
    pub static_dir: Option<PathBuf>,
    pub db_path: String,
    pub no_adapters: bool,
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0".into(),
            port: 17890,
            static_dir: None,
            db_path: "luodesk.sqlite3".into(),
            no_adapters: false,
        }
    }
}
#[derive(Clone)]
pub struct AppState {
    pub store: StateStore,
    pub storage: Storage,
    pub tokens: TokenManager,
    pub registry: AgentRegistry,
    pub music: MusicService,
    pub transports: TransportProbe,
    pairing: Arc<PairingManager>,
    replay: Arc<ReplayGuard>,
    revocations: broadcast::Sender<String>,
    started: Instant,
}
impl AppState {
    pub async fn new(config: &ServerConfig) -> ApiResult<Self> {
        let storage = Storage::open(config.db_path.clone())
            .await
            .map_err(internal)?;
        let host = sys_hostname();
        let store = StateStore::new(host);
        let registry = AgentRegistry::new(store.clone());
        let (revocations, _) = broadcast::channel(64);
        Ok(Self {
            tokens: TokenManager::new(storage.clone()),
            music: MusicService::new(store.clone(), storage.clone()),
            store,
            storage,
            registry,
            transports: TransportProbe::new(config.bind.clone(), config.port),
            pairing: Arc::default(),
            replay: Arc::default(),
            revocations,
            started: Instant::now(),
        })
    }
    pub async fn create_pairing_session(&self) -> PairingSessionInfo {
        self.pairing
            .create(self.transports.probe().await.endpoints, now_ms())
    }
    pub async fn revoke_device(&self, id: &str) -> ApiResult<bool> {
        let removed = self.tokens.revoke(id).await?;
        if removed {
            let _ = self.revocations.send(id.to_string());
        }
        Ok(removed)
    }
    pub fn uptime_seconds(&self) -> u64 {
        self.started.elapsed().as_secs()
    }
}
fn sys_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".into())
}
pub struct AppServerHandle {
    pub address: SocketAddr,
    pub state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    background: Vec<tokio::task::JoinHandle<()>>,
}
impl AppServerHandle {
    pub async fn shutdown(mut self) -> std::io::Result<()> {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        for task in self.background.drain(..) {
            task.abort();
        }
        if let Some(task) = self.task.take() {
            task.await.map_err(std::io::Error::other)??;
        }
        Ok(())
    }
}
impl Drop for AppServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        for task in &self.background {
            task.abort();
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
pub async fn start_server(config: ServerConfig) -> ApiResult<AppServerHandle> {
    let mut state = AppState::new(&config).await?;
    let listener = tokio::net::TcpListener::bind((config.bind.as_str(), config.port))
        .await
        .map_err(internal)?;
    let address = listener.local_addr().map_err(internal)?;
    state.transports.port = address.port();
    let mut background = Vec::new();
    background.push(tokio::spawn(
        MetricsCollector::default().run(state.store.clone()),
    ));
    if !config.no_adapters {
        state.registry.register(Arc::new(
            luodesk_codex::CodexAdapter::connect(state.store.clone()).await,
        ));
        state
            .registry
            .register(Arc::new(luodesk_antigravity::AntigravityAdapter::new(
                state.store.clone(),
            )));
        state.registry.refresh().await;
        let registry = state.registry.clone();
        background.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                tick.tick().await;
                registry.refresh().await;
            }
        }));
        background.push(tokio::spawn(state.music.clone().run()));
    }
    let router = build_router(state.clone(), config.static_dir);
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = rx.await;
        })
        .await
    });
    Ok(AppServerHandle {
        address,
        state,
        shutdown: Some(tx),
        task: Some(task),
        background,
    })
}
pub fn build_router(state: AppState, static_dir: Option<PathBuf>) -> Router {
    let mut router = Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/transports", get(transports))
        .route("/api/v1/transports/usb/bind", post(bind_usb))
        .route("/api/v1/pairing/session", post(pairing_session))
        .route("/api/v1/pairing/complete", post(pairing_complete))
        .route("/api/v1/devices", get(devices))
        .route("/api/v1/devices/{deviceId}", delete(revoke))
        .route("/api/v1/agents", get(agents))
        .route("/api/v1/sessions", get(sessions).post(create_session))
        .route("/api/v1/sessions/{sessionId}", get(session_detail))
        .route("/api/v1/sessions/{sessionId}/messages", post(send_message))
        .route("/api/v1/sessions/{sessionId}/abort", post(abort_session))
        .route("/api/v1/approvals", get(approvals))
        .route(
            "/api/v1/approvals/{approvalId}/resolve",
            post(resolve_approval),
        )
        .route("/api/v1/music/state", get(music_state))
        .route("/api/v1/music/playlist", get(music_playlist))
        .route("/api/v1/music/cover/{trackKey}", get(cover))
        .route("/api/v1/music/control", post(music_control))
        .route("/api/v1/system/metrics", get(metrics))
        .route("/api/v1/audit/approvals", get(audits))
        .route("/api/v1/snapshot", get(snapshot))
        .route("/ws/v1", get(websocket))
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(CorsLayer::permissive())
        .with_state(state);
    if let Some(dir) = static_dir {
        router = router
            .fallback_service(ServeDir::new(&dir).fallback(ServeFile::new(dir.join("index.html"))));
    }
    router
}
#[derive(Clone)]
struct Identity(String);
struct HttpError(ApiError);
impl From<ApiError> for HttpError {
    fn from(e: ApiError) -> Self {
        Self(e)
    }
}
impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let status = match self.0.code {
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden | ErrorCode::ProtectedSession => StatusCode::FORBIDDEN,
            ErrorCode::NotFound | ErrorCode::ApprovalNotFound => StatusCode::NOT_FOUND,
            ErrorCode::ApprovalSessionMismatch
            | ErrorCode::ApprovalAlreadyResolved
            | ErrorCode::ReplayDetected => StatusCode::CONFLICT,
            ErrorCode::AgentUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::BAD_REQUEST,
        };
        (status, Json(ApiErrorResponse { error: self.0 })).into_response()
    }
}
type Result<T> = std::result::Result<T, HttpError>;
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|v| !v.is_empty())
}
async fn authorize(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let method = request.method().clone();
    let public = method == axum::http::Method::OPTIONS
        || path == "/api/v1/health"
        || path == "/api/v1/transports"
        || path == "/api/v1/pairing/complete"
        || path.starts_with("/api/v1/music/cover/")
        || path == "/ws/v1"
        || !path.starts_with("/api/");
    let admin = path == "/api/v1/pairing/session"
        || path == "/api/v1/transports/usb/bind"
        || path == "/api/v1/devices"
        || path.starts_with("/api/v1/devices/")
        || path == "/api/v1/audit/approvals";
    let local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|c| c.0.ip().is_loopback());
    let identity = if public || admin && local {
        if admin && local {
            "local-admin".into()
        } else {
            request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip().to_string())
                .unwrap_or_else(|| "anonymous".into())
        }
    } else {
        match bearer(request.headers()) {
            Some(token) => match state.tokens.authenticate(token).await {
                Ok(device) => device.device_id,
                Err(e) => return HttpError(e).into_response(),
            },
            None => {
                return HttpError(ApiError::new(
                    ErrorCode::Unauthorized,
                    "Bearer device token required",
                ))
                .into_response();
            }
        }
    };
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        let h = request.headers();
        let rid = h.get("X-Request-Id");
        let timestamp = h.get("X-Timestamp-Ms");
        if (rid.is_some_and(|v| v.to_str().is_err()))
            || (timestamp.is_some_and(|v| v.to_str().is_err()))
        {
            return HttpError(ApiError::new(
                ErrorCode::ReplayDetected,
                "invalid replay headers",
            ))
            .into_response();
        }
        if let Err(e) = state.replay.check(
            &identity,
            rid.and_then(|v| v.to_str().ok()),
            timestamp.and_then(|v| v.to_str().ok()),
            now_ms(),
        ) {
            return HttpError(e).into_response();
        }
    }
    request.extensions_mut().insert(Identity(identity));
    next.run(request).await
}
async fn health(State(s): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".into(),
        protocol_version: PROTOCOL_VERSION.into(),
        uptime_seconds: s.started.elapsed().as_secs(),
        host_name: s.store.snapshot().host_name,
    })
}
async fn transports(State(s): State<AppState>) -> Json<TransportStatus> {
    Json(s.transports.probe().await)
}
async fn bind_usb(State(s): State<AppState>) -> Result<Json<TransportStatus>> {
    Ok(Json(s.transports.bind_usb_adb_reverse().await?))
}
async fn pairing_session(State(s): State<AppState>) -> Json<PairingSessionInfo> {
    Json(
        s.pairing
            .create(s.transports.probe().await.endpoints, now_ms()),
    )
}
async fn pairing_complete(
    State(s): State<AppState>,
    Json(p): Json<PairingCompleteRequest>,
) -> Result<Json<PairingCompleteResponse>> {
    if p.device_name.trim().is_empty() || p.platform.trim().is_empty() {
        return Err(ApiError::new(
            ErrorCode::InvalidArgument,
            "deviceName and platform are required",
        )
        .into());
    }
    s.pairing.consume(
        p.pairing_code.as_deref(),
        p.pairing_token.as_deref(),
        now_ms(),
    )?;
    let (d, t) = s.tokens.issue(p.device_name, p.platform).await?;
    Ok(Json(PairingCompleteResponse {
        device_id: d.device_id,
        device_token: t,
        server_info: PairingServerInfo {
            host_name: s.store.snapshot().host_name,
            protocol_version: PROTOCOL_VERSION.into(),
        },
    }))
}
async fn devices(State(s): State<AppState>) -> Result<Json<Vec<PairedDevice>>> {
    Ok(Json(s.storage.list_devices().await.map_err(internal)?))
}
async fn revoke(State(s): State<AppState>, Path(id): Path<String>) -> Result<StatusCode> {
    if !s.tokens.revoke(&id).await? {
        return Err(
            ApiError::new(ErrorCode::NotFound, "device not found or already revoked").into(),
        );
    }
    let _ = s.revocations.send(id);
    Ok(StatusCode::NO_CONTENT)
}
async fn snapshot(State(s): State<AppState>) -> Json<StateSnapshot> {
    Json(s.store.snapshot())
}
async fn agents(State(s): State<AppState>) -> Json<Vec<AgentSummary>> {
    Json(s.store.snapshot().agents)
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SessionFilter {
    agent_id: Option<String>,
}
async fn sessions(
    State(s): State<AppState>,
    Query(q): Query<SessionFilter>,
) -> Json<Vec<SessionSummary>> {
    Json(
        s.store
            .snapshot()
            .sessions
            .into_iter()
            .filter(|x| q.agent_id.as_ref().is_none_or(|id| *id == x.agent_id))
            .collect(),
    )
}
async fn create_session(
    State(s): State<AppState>,
    Json(p): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<SessionSummary>)> {
    Ok((StatusCode::CREATED, Json(s.registry.create(p).await?)))
}
async fn session_detail(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<SessionDetailResponse>> {
    s.registry.load_session_history(&id).await?;
    Ok(Json(s.store.detail(&id)?))
}
async fn send_message(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(p): Json<SendMessageRequest>,
) -> Result<StatusCode> {
    s.registry.send(&id, p).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn abort_session(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(p): Json<AbortSessionRequest>,
) -> Result<StatusCode> {
    s.registry.abort(&id, p).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize, Default)]
struct ApprovalFilter {
    status: Option<ApprovalStatus>,
}
async fn approvals(
    State(s): State<AppState>,
    Query(q): Query<ApprovalFilter>,
) -> Json<Vec<ApprovalRequestItem>> {
    Json(
        s.store
            .approvals()
            .into_iter()
            .filter(|a| q.status.is_none_or(|v| v == a.status))
            .collect(),
    )
}
async fn resolve_approval(
    State(s): State<AppState>,
    Path(id): Path<String>,
    axum::Extension(Identity(device)): axum::Extension<Identity>,
    Json(p): Json<ResolveApprovalPayload>,
) -> Result<Json<ApprovalRequestItem>> {
    Ok(Json(
        s.store
            .resolve_approval(
                &s.storage,
                &id,
                &p,
                &device,
                |approval, payload| async move { s.registry.resolve(&approval, &payload).await },
            )
            .await?,
    ))
}
async fn music_state(State(s): State<AppState>) -> Json<MusicState> {
    Json(s.store.snapshot().music)
}
async fn music_playlist(State(s): State<AppState>) -> Result<Json<MusicPlaylistResponse>> {
    tokio::task::spawn_blocking(move || Json(s.music.playlist()))
        .await
        .map_err(|e| HttpError(internal(e)))
}
async fn cover(State(s): State<AppState>, Path(key): Path<String>) -> Result<Response> {
    let (mime, bytes) = s
        .store
        .cover(&key)
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "cover not found"))?;
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(bytes))
        .map_err(|e| HttpError(internal(e)))
}
async fn music_control(
    State(s): State<AppState>,
    Json(p): Json<MusicControlPayload>,
) -> Result<StatusCode> {
    s.music.control(p).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn metrics(State(s): State<AppState>) -> Json<SystemMetrics> {
    Json(s.store.snapshot().system)
}
async fn audits(State(s): State<AppState>) -> Result<Json<Vec<ApprovalAuditEntry>>> {
    let a = s.storage.list_audits().await.map_err(internal)?;
    Ok(Json(
        a.into_iter()
            .map(|a| ApprovalAuditEntry {
                id: a.id,
                approval_id: a.approval_id,
                request_id: a.request_id,
                agent_id: a.agent_id,
                session_id: a.session_id,
                kind: a.kind,
                risk_level: a.risk_level,
                decision: a.decision,
                resolved_by_device_id: a.resolved_by_device_id,
                note: a.note,
                idempotency_key: a.idempotency_key,
                created_at_ms: a.created_at_ms,
            })
            .collect(),
    ))
}
#[derive(Deserialize, Default)]
struct WsQuery {
    token: Option<String>,
}
async fn websocket(
    State(s): State<AppState>,
    Query(q): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| ws_loop(socket, s, q.token))
}
async fn send_frame(socket: &mut WebSocket, frame: WsServerFrame) -> bool {
    match serde_json::to_string(&frame) {
        Ok(s) => socket.send(Message::Text(s.into())).await.is_ok(),
        Err(_) => false,
    }
}
async fn ws_error(socket: &mut WebSocket, message: &str) {
    send_frame(
        socket,
        WsServerFrame::Error {
            code: ErrorCode::Unauthorized,
            message: message.into(),
        },
    )
    .await;
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 4001,
            reason: message.to_owned().into(),
        })))
        .await;
}
async fn ws_loop(mut socket: WebSocket, s: AppState, query_token: Option<String>) {
    let mut revocations = s.revocations.subscribe();
    let mut events = s.store.events.subscribe();
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), socket.recv()).await;
    let mut last = None;
    let mut first_ping = None;
    let token = match first {
        Ok(Some(Ok(Message::Text(raw)))) => match serde_json::from_str::<WsClientFrame>(&raw) {
            Ok(WsClientFrame::Hello {
                protocol_version,
                token,
                last_seq,
            }) => {
                if protocol_version != PROTOCOL_VERSION {
                    ws_error(&mut socket, "unsupported protocol version").await;
                    return;
                }
                last = last_seq;
                Some(token)
            }
            Ok(WsClientFrame::Ping { client_time_ms }) => {
                first_ping = Some(client_time_ms);
                query_token
            }
            Err(_) => {
                ws_error(&mut socket, "invalid first frame").await;
                return;
            }
        },
        Err(_) if query_token.is_some() => query_token,
        _ => {
            ws_error(&mut socket, "hello frame required").await;
            return;
        }
    };
    let Some(token) = token else {
        ws_error(&mut socket, "device token required").await;
        return;
    };
    let device = match s.tokens.authenticate(&token).await {
        Ok(d) => d,
        Err(_) => {
            ws_error(&mut socket, "invalid or revoked token").await;
            return;
        }
    };
    let mut sent_seq;
    if let Some(replay) = last.and_then(|seq| s.store.events.events_since(seq)) {
        sent_seq = last.unwrap_or_default();
        for envelope in replay {
            sent_seq = envelope.seq;
            if !send_frame(&mut socket, WsServerFrame::Event { envelope }).await {
                return;
            }
        }
    } else {
        let snapshot = s.store.snapshot();
        sent_seq = snapshot.seq;
        if !send_frame(&mut socket, WsServerFrame::Snapshot { snapshot }).await {
            return;
        }
    }
    if let Some(client_time_ms) = first_ping
        && !send_frame(
            &mut socket,
            WsServerFrame::Pong {
                client_time_ms,
                server_time_ms: now_ms(),
            },
        )
        .await
    {
        return;
    }
    let mut recheck = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        tokio::select! {
            revoked=revocations.recv()=>{if (revoked.as_ref().is_ok_and(|id|id==&device.device_id)||matches!(revoked,Err(broadcast::error::RecvError::Lagged(_))))&& s.tokens.authenticate(&token).await.is_err(){ws_error(&mut socket,"device revoked").await;break;}},
            _=recheck.tick()=>{if s.tokens.authenticate(&token).await.is_err(){ws_error(&mut socket,"device revoked").await;break;}},
            next=events.recv()=>{match next{Ok(envelope) if envelope.seq>sent_seq=>{sent_seq=envelope.seq;if !send_frame(&mut socket,WsServerFrame::Event{envelope}).await{break;}},Ok(_)=>{},Err(broadcast::error::RecvError::Lagged(_))=>{let snapshot=s.store.snapshot();sent_seq=snapshot.seq;if !send_frame(&mut socket,WsServerFrame::Snapshot{snapshot}).await{break;}},Err(_)=>break}},
            frame=socket.recv()=>{match frame{Some(Ok(Message::Text(raw)))=>match serde_json::from_str::<WsClientFrame>(&raw){Ok(WsClientFrame::Ping{client_time_ms})=>{if !send_frame(&mut socket,WsServerFrame::Pong{client_time_ms,server_time_ms:now_ms()}).await{break;}},_=>{send_frame(&mut socket,WsServerFrame::Error{code:ErrorCode::InvalidArgument,message:"expected ping frame".into()}).await;}},Some(Ok(Message::Ping(data)))=>{if socket.send(Message::Pong(data)).await.is_err(){break;}},Some(Ok(Message::Close(_)))|None|Some(Err(_))=>break,_=>{}}
            }
        }
    }
}
