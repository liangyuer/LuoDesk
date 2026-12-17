//! Newline-delimited, bidirectional Codex app-server JSON-RPC transport.
use async_trait::async_trait;
use luodesk_agent::AgentAdapter;
use luodesk_core::StateStore;
use luodesk_protocol::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
};
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
fn unavailable(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(ErrorCode::AgentUnavailable, e.to_string())
}
const OVERSIZED: &str = "Codex RPC frame exceeds 8 MiB";
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<ApiResult<Value>>>>>;
struct Outgoing {
    value: Value,
    flushed: oneshot::Sender<ApiResult<()>>,
}
#[derive(Clone)]
pub struct RpcClient {
    tx: mpsc::Sender<Outgoing>,
    pending: Pending,
    next: Arc<AtomicU64>,
}
impl RpcClient {
    pub fn from_io<R, W>(reader: R, mut writer: W) -> (Self, mpsc::UnboundedReceiver<Value>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::channel::<Outgoing>(128);
        let (notifications, received) = mpsc::unbounded_channel();
        let pending: Pending = Arc::default();
        let read_pending = pending.clone();
        let write_pending = pending.clone();
        tokio::spawn(async move {
            while let Some(outgoing) = rx.recv().await {
                let mut bytes = match serde_json::to_vec(&outgoing.value) {
                    Ok(b) => b,
                    Err(error) => {
                        let _ = outgoing.flushed.send(Err(unavailable(error)));
                        continue;
                    }
                };
                bytes.push(b'\n');
                if let Err(e) = writer.write_all(&bytes).await {
                    let _ = outgoing.flushed.send(Err(unavailable(&e)));
                    fail_pending(&write_pending, &e.to_string());
                    break;
                }
                if let Err(e) = writer.flush().await {
                    let _ = outgoing.flushed.send(Err(unavailable(&e)));
                    fail_pending(&write_pending, &e.to_string());
                    break;
                }
                let _ = outgoing.flushed.send(Ok(()));
            }
        });
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            loop {
                let mut bytes = Vec::new();
                let result = tokio::io::AsyncReadExt::take(&mut reader, 8 * 1024 * 1024 + 1)
                    .read_until(b'\n', &mut bytes)
                    .await;
                match result {
                    Ok(0) => {
                        fail_pending(&read_pending, "app-server closed stdout");
                        let _=notifications.send(json!({"method":"luodesk/disconnected","params":{"message":"app-server closed stdout"}}));
                        break;
                    }
                    Ok(_) if bytes.len() <= 8 * 1024 * 1024 => {
                        match serde_json::from_slice::<Value>(&bytes) {
                            Ok(mut v) => {
                                if v.get("method").is_none() {
                                    if let Some(id) = v["id"].as_u64()
                                        && let Some(sender) =
                                            read_pending.lock().expect("RPC lock").remove(&id)
                                    {
                                        let result = if let Some(e) = v.get("error") {
                                            if e["code"] == -32601 {
                                                Err(ApiError::new(
                                                    ErrorCode::CapabilityUnsupported,
                                                    e.to_string(),
                                                ))
                                            } else {
                                                Err(unavailable(e))
                                            }
                                        } else {
                                            Ok(v["result"].take())
                                        };
                                        let _ = sender.send(result);
                                    }
                                } else if notifications.send(v).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                fail_pending(&read_pending, &e.to_string());
                                break;
                            }
                        }
                    }
                    Ok(_) => {
                        // Drain only this line. Dropping the reader here used to
                        // strand every later request until the desktop restarted.
                        // Codex writes the numeric request id first on replies.
                        let id = bytes
                            .strip_prefix(br#"{"id":"#)
                            .and_then(|rest| rest.split(|b| *b == b',').next())
                            .and_then(|n| serde_json::from_slice::<u64>(n).ok());
                        while !bytes.ends_with(b"\n") {
                            bytes.clear();
                            match tokio::io::AsyncReadExt::take(&mut reader, 64 * 1024)
                                .read_until(b'\n', &mut bytes)
                                .await
                            {
                                Ok(0) | Err(_) => {
                                    fail_pending(&read_pending, "app-server closed stdout");
                                    let _ = notifications
                                        .send(json!({"method":"luodesk/disconnected"}));
                                    return;
                                }
                                Ok(_) => {}
                            }
                        }
                        if let Some(id) = id {
                            if let Some(tx) = read_pending.lock().expect("RPC lock").remove(&id) {
                                let _ = tx.send(Err(unavailable(OVERSIZED)));
                            }
                        } else {
                            fail_pending(&read_pending, OVERSIZED);
                        }
                    }
                    Err(e) => {
                        fail_pending(&read_pending, &e.to_string());
                        break;
                    }
                }
            }
        });
        (
            Self {
                tx,
                pending,
                next: Arc::new(AtomicU64::new(1)),
            },
            received,
        )
    }
    pub async fn request(&self, method: &str, params: Value) -> ApiResult<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("RPC lock").insert(id, tx);
        if let Err(error) = self
            .send(json!({"id":id,"method":method,"params":params}))
            .await
        {
            self.pending.lock().expect("RPC lock").remove(&id);
            return Err(error);
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), rx).await;
        self.pending.lock().expect("RPC lock").remove(&id);
        result.map_err(unavailable)?.map_err(unavailable)?
    }
    pub async fn notify(&self, method: &str, params: Value) -> ApiResult<()> {
        self.send(json!({"method":method,"params":params})).await
    }
    pub async fn respond(&self, id: Value, result: Value) -> ApiResult<()> {
        self.send(json!({"id":id,"result":result})).await
    }
    async fn send(&self, value: Value) -> ApiResult<()> {
        let (flushed, ack) = oneshot::channel();
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            self.tx
                .send(Outgoing { value, flushed })
                .await
                .map_err(unavailable)?;
            ack.await.map_err(unavailable)?
        })
        .await
        .map_err(unavailable)?
    }
}
fn fail_pending(p: &Pending, message: &str) {
    for (_, tx) in p.lock().expect("RPC lock").drain() {
        let _ = tx.send(Err(unavailable(message)));
    }
}
#[derive(Clone)]
struct ApprovalRpc {
    id: Value,
    method: String,
    params: Value,
}
pub struct CodexAdapter {
    rpc: Option<RpcClient>,
    state: StateStore,
    status: Arc<Mutex<AgentSummary>>,
    approvals: Arc<Mutex<HashMap<String, ApprovalRpc>>>,
    turns: Arc<Mutex<HashMap<String, String>>>,
    _child: Option<Child>,
}
fn summary() -> AgentSummary {
    AgentSummary {
        id: "codex".into(),
        kind: AgentKind::Codex,
        display_name: "Codex".into(),
        version: None,
        connection_state: AgentConnectionState::Connecting,
        work_state: AgentWorkState::Idle,
        active_session_count: 0,
        pending_approval_count: 0,
        capabilities: AgentCapabilities {
            list_sessions: true,
            create_session: true,
            send_message: true,
            abort_turn: true,
            stream_messages: true,
            tool_events: true,
            file_diffs: true,
            approvals: true,
            user_input_choices: true,
            attach_existing_sessions: true,
            notes: None,
        },
        last_error: None,
        updated_at_ms: now(),
    }
}
// WindowsApps is normally not enumerable by a desktop user. Ask Windows for
// the registered package, not the Electron launcher or the separate runtime.
#[cfg(windows)]
fn store_codex() -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    let shell = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let output = std::process::Command::new(shell)
        .creation_flags(0x0800_0000)
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(concat!(
            "[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); ",
            "Get-AppxPackage -Name OpenAI.Codex | Select-Object -ExpandProperty InstallLocation"
        ))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| root.join("app/resources/codex.exe"))
        .find(|path| path.is_file())
}

pub fn locate_codex() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_BINARY")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
    {
        return Some(path);
    }
    let name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join(name)).collect())
        .unwrap_or_default();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        candidates.push(local.join("Programs/OpenAI/Codex/bin/codex.exe"));
        candidates.push(local.join("Programs/Codex/resources/codex.exe"));
        candidates.push(local.join("Microsoft/WindowsApps/codex.exe"));
    }
    if let Some(path) = candidates.drain(..).find(|path| path.is_file()) {
        return Some(path);
    }
    #[cfg(windows)]
    if let Some(path) = store_codex() {
        return Some(path);
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        let apps = PathBuf::from(program_files).join("WindowsApps");
        if let Ok(packages) = std::fs::read_dir(apps) {
            let mut packages: Vec<_> = packages
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("OpenAI.Codex_")
                })
                .map(|entry| entry.path().join("app/resources/codex.exe"))
                .collect();
            packages.sort();
            candidates.extend(packages.into_iter().rev());
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let root = PathBuf::from(appdata).join("npm/node_modules/@openai/codex/vendor");
        for target in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
            candidates.push(root.join(target).join("codex/codex.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}
impl CodexAdapter {
    pub async fn connect(state: StateStore) -> Self {
        let mut adapter = Self {
            rpc: None,
            state,
            status: Arc::new(Mutex::new(summary())),
            approvals: Arc::default(),
            turns: Arc::default(),
            _child: None,
        };
        let result = async {
            let executable = tokio::task::spawn_blocking(locate_codex)
                .await
                .map_err(unavailable)?
                .ok_or_else(|| unavailable("找不到 Codex CLI，请安装 Codex 或设置 CODEX_BINARY 指向 CLI 可执行文件"))?;
            let mut cmd = Command::new(executable);
            cmd.arg("app-server")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            let mut child = cmd.spawn().map_err(unavailable)?;
            let reader = child
                .stdout
                .take()
                .ok_or_else(|| unavailable("missing stdout"))?;
            let writer = child
                .stdin
                .take()
                .ok_or_else(|| unavailable("missing stdin"))?;
            let (rpc, notifications) = RpcClient::from_io(reader, writer);
            adapter._child = Some(child);
            adapter.rpc = Some(rpc.clone());
            rpc.request(
                "initialize",
                json!({"clientInfo":{"name":"luodesk","title":"LuoDesk","version":"0.1.0"},"capabilities":{"experimentalApi":true}}),
            )
            .await?;
            rpc.notify("initialized", json!({})).await?;
            adapter.listen(notifications);
            Ok::<(), ApiError>(())
        }
        .await;
        let mut s = adapter.status.lock().expect("status lock");
        match result {
            Ok(()) => s.connection_state = AgentConnectionState::Connected,
            Err(e) => {
                s.connection_state = AgentConnectionState::Unavailable;
                s.last_error = Some(e.message);
            }
        }
        drop(s);
        adapter.state.upsert_agent(adapter.summary());
        adapter
    }
    pub async fn from_io<R, W>(state: StateStore, reader: R, writer: W) -> ApiResult<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (rpc, rx) = RpcClient::from_io(reader, writer);
        let adapter = Self {
            rpc: Some(rpc.clone()),
            state,
            status: Arc::new(Mutex::new(summary())),
            approvals: Arc::default(),
            turns: Arc::default(),
            _child: None,
        };
        rpc.request("initialize",json!({"clientInfo":{"name":"luodesk","version":"0.1.0"},"capabilities":{"experimentalApi":true}})).await?;
        rpc.notify("initialized", json!({})).await?;
        adapter.status.lock().expect("status lock").connection_state =
            AgentConnectionState::Connected;
        adapter.listen(rx);
        Ok(adapter)
    }
    fn client(&self) -> ApiResult<&RpcClient> {
        let summary = self.summary();
        if summary.connection_state != AgentConnectionState::Connected {
            return Err(unavailable(
                summary
                    .last_error
                    .unwrap_or_else(|| "app-server is not connected".into()),
            ));
        }
        self.rpc.as_ref().ok_or_else(|| {
            unavailable(
                self.summary()
                    .last_error
                    .unwrap_or_else(|| "app-server disconnected".into()),
            )
        })
    }
    fn listen(&self, mut rx: mpsc::UnboundedReceiver<Value>) {
        let state = self.state.clone();
        let approvals = self.approvals.clone();
        let turns = self.turns.clone();
        let status = self.status.clone();
        tokio::spawn(async move {
            while let Some(v) = rx.recv().await {
                handle_notification(&state, &approvals, &turns, &status, v);
            }
        });
    }
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
fn extract_project_name(path: &str) -> Option<String> {
    path.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn session(v: &Value) -> SessionSummary {
    let id = text(v, "id").to_owned();
    let cwd = v["cwd"].as_str().map(str::to_owned);
    SessionSummary {
        id: id.clone(),
        agent_id: "codex".into(),
        title: v["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| v["preview"].as_str().filter(|s| !s.trim().is_empty()))
            .unwrap_or(&id)
            .to_owned(),
        project_name: cwd.as_deref().and_then(extract_project_name),
        project_path: cwd,
        work_state: AgentWorkState::Idle,
        read_only: false,
        protected_self: false,
        pending_approval_count: 0,
        last_message_preview: v["preview"].as_str().map(str::to_owned),
        created_at_ms: v["createdAt"].as_i64().unwrap_or(0).saturating_mul(1000),
        updated_at_ms: v["updatedAt"].as_i64().unwrap_or(0).saturating_mul(1000),
    }
}
fn handle_notification(
    state: &StateStore,
    approvals: &Mutex<HashMap<String, ApprovalRpc>>,
    turns: &Mutex<HashMap<String, String>>,
    status: &Mutex<AgentSummary>,
    v: Value,
) {
    let method = text(&v, "method");
    let p = &v["params"];
    let sid = text(p, "threadId");
    let item = text(p, "itemId");
    match method {
        "thread/started" => state.upsert_session(session(&p["thread"])),
        "turn/started" => {
            turns
                .lock()
                .expect("turn lock")
                .insert(sid.into(), text(&p["turn"], "id").into());
            state.set_work(sid, AgentWorkState::Working);
            state.events.publish(DomainEvent::AgentWorking {
                agent_id: "codex".into(),
                session_id: sid.into(),
                detail: None,
            });
        }
        "item/agentMessage/delta" => state.message_delta(
            sid,
            item,
            MessageRole::Assistant,
            text(p, "delta"),
            None,
            false,
        ),
        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => state.message_delta(
            sid,
            item,
            MessageRole::Assistant,
            "",
            Some(text(p, "delta").into()),
            false,
        ),
        "item/completed" if p["item"]["type"] == "agentMessage" => state.message_delta(
            sid,
            text(&p["item"], "id"),
            MessageRole::Assistant,
            "",
            None,
            true,
        ),
        "item/commandExecution/outputDelta" => {
            let mut t = state
                .detail(sid)
                .ok()
                .and_then(|d| d.tools.into_iter().find(|t| t.id == item))
                .unwrap_or_else(|| tool(sid, item, "commandExecution", "", ToolStatus::Running));
            t.output_preview
                .get_or_insert_default()
                .push_str(text(p, "delta"));
            if t.output_preview.as_ref().is_some_and(|s| s.len() > 65536) {
                t.output_preview = Some(
                    t.output_preview
                        .as_ref()
                        .expect("output")
                        .chars()
                        .rev()
                        .take(32768)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect(),
                );
            }
            state.tool(t, None);
        }
        "item/started" | "item/completed" if p["item"]["type"] == "commandExecution" => {
            let i = &p["item"];
            let mut t = tool(
                sid,
                text(i, "id"),
                "commandExecution",
                text(i, "command"),
                if method == "item/started" {
                    ToolStatus::Running
                } else if i["exitCode"].as_i64().is_some_and(|c| c != 0) {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Succeeded
                },
            );
            t.output_preview = i["aggregatedOutput"].as_str().map(str::to_owned);
            state.tool(t, None);
        }
        "turn/diff/updated" => {
            let diff = text(p, "diff");
            let record = FileDiffRecord {
                id: format!("{}:diff", text(p, "turnId")),
                session_id: sid.into(),
                agent_id: "codex".into(),
                file_path: diff
                    .lines()
                    .find_map(|l| l.strip_prefix("+++ b/"))
                    .unwrap_or("")
                    .into(),
                change_type: ChangeType::Modify,
                unified_diff: diff.into(),
                added_lines: diff
                    .lines()
                    .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                    .count() as u32,
                removed_lines: diff
                    .lines()
                    .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                    .count() as u32,
                updated_at_ms: now(),
            };
            state.tool(
                tool(sid, &record.id, "fileChange", "", ToolStatus::Succeeded),
                Some(record),
            );
        }
        "turn/completed" => {
            turns.lock().expect("turn lock").remove(sid);
            let failed = p["turn"]["status"] == "failed";
            state.set_work(
                sid,
                if failed {
                    AgentWorkState::Failed
                } else {
                    AgentWorkState::Completed
                },
            );
            if failed {
                state.events.publish(DomainEvent::AgentFailed {
                    agent_id: "codex".into(),
                    session_id: sid.into(),
                    error_code: "TURN_FAILED".into(),
                    message: p["turn"]["error"].to_string(),
                });
            } else {
                state.events.publish(DomainEvent::AgentCompleted {
                    agent_id: "codex".into(),
                    session_id: sid.into(),
                    summary: String::new(),
                    changed_files: vec![],
                    duration_ms: None,
                });
            }
        }
        "error" | "luodesk/disconnected" => {
            let message = p.to_string();
            let mut s = status.lock().expect("status lock");
            s.last_error = Some(message.clone());
            s.connection_state = AgentConnectionState::Unavailable;
            state.upsert_agent(s.clone());
            state.events.publish(DomainEvent::AgentFailed {
                agent_id: "codex".into(),
                session_id: sid.into(),
                error_code: "AGENT_UNAVAILABLE".into(),
                message,
            });
        }
        _ if v.get("id").is_some() => {
            let kind = match method {
                "item/commandExecution/requestApproval" => ApprovalKind::CommandExecution,
                "item/fileChange/requestApproval" => ApprovalKind::FileChange,
                "item/permissions/requestApproval" => ApprovalKind::PermissionEscalation,
                "item/tool/requestUserInput" => ApprovalKind::UserChoice,
                _ => ApprovalKind::Other,
            };
            let id = uuid::Uuid::new_v4().to_string();
            let request_id = v["id"].to_string();
            let choices = if kind == ApprovalKind::UserChoice {
                Some(
                    p["questions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .flat_map(|q| q["options"].as_array().into_iter().flatten())
                        .filter_map(|o| {
                            o["label"].as_str().map(|label| ApprovalChoiceOption {
                                id: label.into(),
                                label: label.into(),
                                description: o["description"].as_str().map(str::to_owned),
                            })
                        })
                        .collect(),
                )
            } else {
                None
            };
            approvals.lock().expect("approval lock").insert(
                request_id.clone(),
                ApprovalRpc {
                    id: v["id"].clone(),
                    method: method.into(),
                    params: p.clone(),
                },
            );
            state.set_work(sid, AgentWorkState::WaitingApproval);
            state.add_approval(ApprovalRequestItem {
                id,
                request_id,
                agent_id: "codex".into(),
                session_id: sid.into(),
                kind,
                title: method.into(),
                description: p["reason"]
                    .as_str()
                    .unwrap_or("Upstream approval required")
                    .into(),
                command: p["command"].as_str().map(str::to_owned),
                file_paths: vec![],
                diff_preview: None,
                risk_level: RiskLevel::High,
                choices,
                status: ApprovalStatus::Pending,
                created_at_ms: now(),
                resolved_at_ms: None,
                resolved_by_device_id: None,
                resolution_note: None,
            });
        }
        _ => {}
    }
}
fn tool(sid: &str, id: &str, name: &str, command: &str, status: ToolStatus) -> ToolExecutionRecord {
    ToolExecutionRecord {
        id: id.into(),
        session_id: sid.into(),
        agent_id: "codex".into(),
        tool_name: name.into(),
        summary: command.into(),
        command: if command.is_empty() {
            None
        } else {
            Some(command.into())
        },
        file_path: None,
        output_preview: None,
        status,
        started_at_ms: now(),
        finished_at_ms: if status == ToolStatus::Running {
            None
        } else {
            Some(now())
        },
    }
}
fn append_turn(
    id: &str,
    turn: &Value,
    messages: &mut Vec<ChatMessage>,
    tools: &mut Vec<ToolExecutionRecord>,
) {
    let stamp = turn["startedAt"].as_i64().unwrap_or(0).saturating_mul(1000);
    for (index, item) in turn["items"].as_array().into_iter().flatten().enumerate() {
        let item_id = item["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{id}:{}:{index}", text(turn, "id")));
        let (role, content) = match text(item, "type") {
            "userMessage" => (
                MessageRole::User,
                item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            "agentMessage" => (
                MessageRole::Assistant,
                item["text"]
                    .as_str()
                    .or_else(|| item["content"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
            ),
            "commandExecution" => {
                let status = match text(item, "status") {
                    "failed" => ToolStatus::Failed,
                    "declined" => ToolStatus::Denied,
                    "inProgress" => ToolStatus::Running,
                    _ => ToolStatus::Succeeded,
                };
                let mut rec = tool(
                    id,
                    &item_id,
                    "commandExecution",
                    text(item, "command"),
                    status,
                );
                rec.started_at_ms = stamp;
                rec.finished_at_ms = turn["completedAt"].as_i64().map(|t| t.saturating_mul(1000));
                rec.output_preview = item["aggregatedOutput"]
                    .as_str()
                    .map(|s| s.chars().take(600).collect());
                tools.push(rec);
                continue;
            }
            _ => continue,
        };
        if !content.trim().is_empty() {
            messages.push(ChatMessage {
                id: item_id,
                session_id: id.into(),
                agent_id: "codex".into(),
                role,
                content,
                reasoning: None,
                is_streaming: false,
                created_at_ms: stamp,
                updated_at_ms: stamp,
            });
        }
    }
}

#[async_trait]
impl AgentAdapter for CodexAdapter {
    fn summary(&self) -> AgentSummary {
        self.status.lock().expect("status lock").clone()
    }
    async fn list_sessions(&self) -> ApiResult<Vec<SessionSummary>> {
        let mut cursor: Option<String> = None;
        let mut sessions = Vec::new();
        loop {
            let result = self
                .client()?
                .request(
                    "thread/list",
                    json!({"limit":100,"cursor":cursor,"modelProviders":[]}),
                )
                .await?;
            sessions.extend(result["data"].as_array().into_iter().flatten().map(session));
            let next = result["nextCursor"].as_str().map(str::to_owned);
            if next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at_ms));
        let mut seen = std::collections::HashSet::new();
        sessions.retain(|s| !s.id.is_empty() && seen.insert(s.id.clone()));
        Ok(sessions)
    }
    async fn create_session(&self, p: CreateSessionRequest) -> ApiResult<SessionSummary> {
        let r = self
            .client()?
            .request(
                "thread/start",
                json!({"cwd":p.project_path,"approvalPolicy":"untrusted"}),
            )
            .await?;
        let mut s = session(&r["thread"]);
        if let Some(title) = p.title {
            s.title = title;
        }
        self.state.upsert_session(s.clone());
        Ok(s)
    }
    async fn send_message(&self, id: &str, content: &str) -> ApiResult<()> {
        let rpc = self.client()?;
        rpc.request("thread/resume", json!({"threadId":id})).await?;
        let r = rpc
            .request(
                "turn/start",
                json!({"threadId":id,"input":[{"type":"text","text":content,"text_elements":[]}]}),
            )
            .await?;
        if let Some(turn) = r["turn"]["id"].as_str() {
            self.turns
                .lock()
                .expect("turn lock")
                .insert(id.into(), turn.into());
        }
        self.state.message_delta(
            id,
            &uuid::Uuid::new_v4().to_string(),
            MessageRole::User,
            content,
            None,
            true,
        );
        Ok(())
    }
    async fn abort(&self, id: &str) -> ApiResult<()> {
        let turn = self
            .turns
            .lock()
            .expect("turn lock")
            .get(id)
            .cloned()
            .ok_or_else(|| {
                ApiError::new(ErrorCode::InvalidArgument, "session has no active turn")
            })?;
        self.client()?
            .request("turn/interrupt", json!({"threadId":id,"turnId":turn}))
            .await?;
        Ok(())
    }
    async fn resolve_approval(
        &self,
        a: &ApprovalRequestItem,
        p: &ResolveApprovalPayload,
    ) -> ApiResult<()> {
        let upstream = self
            .approvals
            .lock()
            .expect("approval lock")
            .get(&a.request_id)
            .cloned()
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::ApprovalNotFound,
                    "upstream approval no longer exists",
                )
            })?;
        let approve = p.decision == ApprovalDecision::Approve;
        let result = match upstream.method.as_str() {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                json!({"decision":if approve{"accept"}else{"decline"}})
            }
            "item/permissions/requestApproval" => {
                json!({"permissions":if approve{upstream.params["permissions"].clone()}else{json!({})},"scope":"turn"})
            }
            "item/tool/requestUserInput" => {
                let mut answers = serde_json::Map::new();
                for q in upstream.params["questions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    answers.insert(text(q,"id").into(),json!({"answers":if approve{p.selected_choice_id.iter().cloned().collect::<Vec<_>>()}else{vec![]}}));
                }
                json!({"answers":answers})
            }
            _ => {
                return Err(ApiError::new(
                    ErrorCode::CapabilityUnsupported,
                    "unsupported upstream approval method",
                ));
            }
        };
        self.client()?.respond(upstream.id, result).await?;
        self.approvals
            .lock()
            .expect("approval lock")
            .remove(&a.request_id);
        Ok(())
    }
    async fn load_session_history(&self, id: &str) -> ApiResult<()> {
        let rpc = self.client()?;
        let mut messages = Vec::new();
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            // The tablet has a 15 s read timeout. Fetch tool output only for
            // recent turns; older pages carry user questions and final replies.
            let recent = cursor.is_none();
            let mut params = json!({
                "threadId":id, "cursor":cursor, "sortDirection":"desc",
                "limit": if recent { 12 } else { 100 },
                "itemsView": if recent { "full" } else { "summary" },
            });
            let page = match rpc.request("thread/turns/list", params.clone()).await {
                Ok(page) => page,
                // A single turn can contain huge command output or inline images.
                // Ask for just the conversation on that page instead of losing it.
                Err(e) if recent && e.message == OVERSIZED => {
                    params["itemsView"] = json!("summary");
                    rpc.request("thread/turns/list", params).await?
                }
                Err(e) if recent && e.code == ErrorCode::CapabilityUnsupported => {
                    let legacy = rpc
                        .request("thread/read", json!({"threadId":id,"includeTurns":true}))
                        .await?;
                    let turns = legacy["thread"]["turns"]
                        .as_array()
                        .ok_or_else(|| unavailable("Codex 未返回有效的对话轮次"))?;
                    for turn in turns {
                        append_turn(id, turn, &mut messages, &mut tools);
                    }
                    break;
                }
                Err(e) => return Err(e),
            };
            let turns = page["data"]
                .as_array()
                .ok_or_else(|| unavailable("Codex 未返回有效的对话轮次"))?;
            // Reverse turns, not individual items, to keep prompts before replies.
            let mut older_messages = Vec::new();
            let mut older_tools = Vec::new();
            for turn in turns.iter().rev() {
                append_turn(id, turn, &mut older_messages, &mut older_tools);
            }
            older_messages.append(&mut messages);
            older_tools.append(&mut tools);
            messages = older_messages;
            tools = older_tools;
            let Some(next) = page["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            if !seen.insert(next.to_owned()) {
                return Err(unavailable("Codex 返回重复的历史分页游标"));
            }
            cursor = Some(next.to_owned());
        }
        self.state.merge_history(id, messages, tools)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires the Microsoft Store edition of Codex"]
    async fn installed_store_cli_responds() {
        let cli = store_codex().expect("registered Codex CLI");
        assert_eq!(locate_codex(), Some(cli));
        let adapter = CodexAdapter::connect(StateStore::new("host".into())).await;
        let status = adapter.summary();
        assert_eq!(
            status.connection_state,
            AgentConnectionState::Connected,
            "{:?}",
            status.last_error
        );
    }

    #[tokio::test]
    #[ignore = "requires local Codex conversations; prints only counts and timing"]
    async fn installed_codex_history() {
        let state = StateStore::new("host".into());
        let adapter = CodexAdapter::connect(state.clone()).await;
        let sessions = adapter.list_sessions().await.unwrap();
        let first = sessions.iter().min_by_key(|s| &s.id).unwrap();
        for session in [first, &sessions[0]] {
            state.upsert_session(session.clone());
            let start = std::time::Instant::now();
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                adapter.load_session_history(&session.id),
            )
            .await
            .expect("tablet read timeout")
            .unwrap();
            let detail = state.detail(&session.id).unwrap();
            let count = |role| {
                detail
                    .messages
                    .iter()
                    .filter(|m| m.role == role && !m.content.is_empty())
                    .count()
            };
            let users = count(MessageRole::User);
            let replies = count(MessageRole::Assistant);
            println!(
                "sessions={} users={users} replies={replies} tools={} elapsed={:?}",
                sessions.len(),
                detail.tools.len(),
                start.elapsed()
            );
            assert!(users > 0 && replies > 0);
        }
    }

    #[tokio::test]
    async fn injected_rpc_correlates_and_receives_requests() {
        let (client, server) = tokio::io::duplex(65536);
        let (cr, cw) = tokio::io::split(client);
        let (mut sr, mut sw) = tokio::io::split(server);
        let (rpc, mut events) = RpcClient::from_io(cr, cw);
        let task = tokio::spawn(async move {
            let mut line = String::new();
            BufReader::new(&mut sr).read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["method"], "initialize");
            sw.write_all(
                format!(
                    "{}\n{}\n",
                    json!({"id":v["id"],"result":{"ok":true}}),
                    json!({"id":99,"method":"item/commandExecution/requestApproval","params":{}})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });
        assert_eq!(
            rpc.request("initialize", json!({})).await.unwrap()["ok"],
            true
        );
        assert_eq!(events.recv().await.unwrap()["id"], 99);
        task.await.unwrap();
    }
    #[tokio::test]
    async fn history_oversized_page_recovers_without_replaying_live_events() {
        let (client, server) = tokio::io::duplex(65536);
        let (cr, cw) = tokio::io::split(client);
        let (sr, mut sw) = tokio::io::split(server);
        let peer = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                let p = &req["params"];
                let result = match text(&req, "method") {
                    "initialize" => json!({}),
                    "initialized" => continue,
                    "thread/turns/list" if p["cursor"] == "more" => {
                        assert_eq!(p["itemsView"], "summary");
                        json!({"data":[{"id":"a","startedAt":1,"items":[{
                            "id":"question","type":"userMessage","content":[{"text":"hello"}]
                        }]}]})
                    }
                    "thread/turns/list" if p["itemsView"] == "full" => {
                        json!({"data":[],"blob":"x".repeat(8*1024*1024+70000)})
                    }
                    "thread/turns/list" => {
                        assert_eq!(p["itemsView"], "summary");
                        assert_eq!(p["sortDirection"], "desc");
                        json!({"data":[{"id":"b", "startedAt":2, "items":[
                            {"id":"reply","type":"agentMessage","text":"answer"},
                            {"id":"tool","type":"commandExecution","command":"example"}]}],"nextCursor":"more"})
                    }
                    other => panic!("unexpected request {other}"),
                };
                let response = json!({"id":req["id"],"result":result});
                sw.write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let state = StateStore::new("host".into());
        let adapter = CodexAdapter::from_io(state.clone(), cr, cw).await.unwrap();
        state.upsert_session(session(&json!({"id":"a","updatedAt":1})));
        state.upsert_session(session(&json!({"id":"z","updatedAt":2})));
        let before = state.events.seq();
        for _ in 0..2 {
            adapter.load_session_history("a").await.unwrap();
            let detail = state.detail("a").unwrap();
            assert_eq!(detail.messages.len(), 2);
            assert_eq!(detail.messages[0].content, "hello");
            assert_eq!(detail.messages[1].content, "answer");
            assert_eq!(detail.tools.len(), 1);
            assert_eq!(state.events.seq(), before);
            assert_eq!(state.snapshot().sessions[0].id, "z");
        }
        peer.abort();
    }

    #[tokio::test]
    async fn eof_fails_pending() {
        let (a, b) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(a);
        let (rpc, _) = RpcClient::from_io(r, w);
        drop(b);
        assert!(rpc.request("thread/list", json!({})).await.is_err());
    }
}

#[cfg(test)]
mod adapter_tests {
    use super::*;
    #[tokio::test]
    async fn injected_adapter_exercises_rpc_stream_and_approval_response() {
        let (client, server) = tokio::io::duplex(262144);
        let (cr, cw) = tokio::io::split(client);
        let (sr, mut sw) = tokio::io::split(server);
        let (resolved_tx, resolved_rx) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut reader = BufReader::new(sr);
            let mut resolved_tx = Some(resolved_tx);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let v: Value = serde_json::from_str(&line).unwrap();
                let method = v["method"].as_str().unwrap_or_default();
                if method.is_empty() {
                    assert_eq!(v["id"], 99);
                    assert_eq!(v["result"]["decision"], "decline");
                    if let Some(tx) = resolved_tx.take() {
                        let _ = tx.send(());
                    }
                    continue;
                }
                if method == "initialized" {
                    continue;
                }
                let result = match method {
                    "initialize" => json!({"userAgent":"codex/test"}),
                    "thread/start" | "thread/resume" => {
                        json!({"thread":{"id":"thread","cwd":"D:/project","createdAt":1,"updatedAt":2}})
                    }
                    "thread/list" => {
                        json!({"data":[{"id":"thread","preview":"hello","createdAt":1,"updatedAt":2}],"nextCursor":null})
                    }
                    "turn/start" => json!({"turn":{"id":"turn"}}),
                    "turn/interrupt" => json!({}),
                    _ => panic!("unexpected method {method}"),
                };
                sw.write_all(format!("{}\n", json!({"id":v["id"],"result":result})).as_bytes())
                    .await
                    .unwrap();
                if method == "turn/start" {
                    for notification in [
                        json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","itemId":"message","delta":"hello"}}),
                        json!({"method":"item/reasoning/textDelta","params":{"threadId":"thread","itemId":"message","delta":"reason"}}),
                        json!({"method":"item/commandExecution/outputDelta","params":{"threadId":"thread","itemId":"tool","delta":"output"}}),
                        json!({"method":"turn/diff/updated","params":{"threadId":"thread","turnId":"turn","diff":"--- a/file\n+++ b/file\n-old\n+new"}}),
                        json!({"id":99,"method":"item/commandExecution/requestApproval","params":{"threadId":"thread","itemId":"tool","command":"echo test","reason":"test"}}),
                    ] {
                        sw.write_all(format!("{notification}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        });
        let state = StateStore::new("host".into());
        let adapter = CodexAdapter::from_io(state.clone(), cr, cw).await.unwrap();
        assert_eq!(
            adapter.summary().connection_state,
            AgentConnectionState::Connected
        );
        assert_eq!(adapter.list_sessions().await.unwrap()[0].id, "thread");
        let session = adapter
            .create_session(CreateSessionRequest {
                agent_id: "codex".into(),
                project_path: None,
                title: Some("title".into()),
            })
            .await
            .unwrap();
        assert_eq!(session.title, "title");
        adapter.send_message("thread", "user text").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.approvals().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let detail = state.detail("thread").unwrap();
        assert!(
            detail
                .messages
                .iter()
                .any(|m| m.content == "hello" && m.reasoning.as_deref() == Some("reason"))
        );
        assert!(
            detail
                .tools
                .iter()
                .any(|t| t.output_preview.as_deref() == Some("output"))
        );
        assert_eq!(detail.diffs[0].added_lines, 1);
        adapter.abort("thread").await.unwrap();
        let a = state.approvals()[0].clone();
        adapter
            .resolve_approval(
                &a,
                &ResolveApprovalPayload {
                    agent_id: "codex".into(),
                    session_id: "thread".into(),
                    request_id: a.request_id.clone(),
                    decision: ApprovalDecision::Deny,
                    selected_choice_id: None,
                    note: None,
                    idempotency_key: "key".into(),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), resolved_rx)
            .await
            .unwrap()
            .unwrap();
        peer.abort();
    }
}
