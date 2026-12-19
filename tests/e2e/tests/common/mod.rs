#![allow(dead_code)]

//! 第 1 阶段精简真实链路：真实后台、真实 SQLite、确定性 mock 驱动。
//!
//! 等待全部走事件通道与 `tokio::time::timeout`，不使用固定延时。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_connector::{ConnectionState, HubConfig, HubEvent, HubPool};
use mesh_protocol::{
    Command, Event, EventEnvelope, LinkInfo, ModelSelection, ProviderKind, Reply, Session,
};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::{ServerConfig, ServerHandle, start_server};
use mesh_transport::{Dialer, MeshDialer};
use tokio::sync::broadcast;
use tokio::time::{Duration, Instant, timeout};

pub mod pairing;

pub const EVENT_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn create() -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("meshagent-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).map_err(|err| format!("创建临时目录失败: {err}"))?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ServerGuard {
    handle: Option<ServerHandle>,
}

impl ServerGuard {
    fn new(handle: ServerHandle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    fn shutdown(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct Running {
    ws_url: String,
    pub_key: String,
    token: String,
    server: ServerGuard,
}

impl Running {
    /// 全新数据目录启动，并像普通 Link 一样用首次配对码换取平等 Link 凭证。
    pub async fn boot(data_dir: &Path) -> Result<Self, String> {
        let handle = start_server(server_config(data_dir))
            .await
            .map_err(|err| format!("启动服务失败: {err}"))?;
        let code = std::fs::read_to_string(data_dir.join(FIRST_PAIRING_FILE))
            .map_err(|err| format!("读取首次配对码失败: {err}"))?;
        let hub = HubPool::new(Arc::new(MeshDialer))
            .pair(&code, "e2e-mac")
            .await
            .map_err(|err| format!("首次配对失败: {err}"))?;
        let token = hub.token.ok_or("首次配对未返回凭证")?;
        Ok(Self::new(handle, token))
    }

    /// 同一数据目录重启并沿用已配对的凭证。若数据库句柄尚未释放，按短节拍退让重试直到超时。
    pub async fn restart(data_dir: &Path, token: String) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match start_server(server_config(data_dir)).await {
                Ok(handle) => return Ok(Self::new(handle, token)),
                Err(err) if Instant::now() >= deadline => {
                    return Err(format!("重启服务失败: {err}"));
                }
                Err(_) => {}
            }
        }
    }

    pub fn new(handle: ServerHandle, token: String) -> Self {
        Self {
            ws_url: handle.ws_url.clone(),
            pub_key: handle.pub_key.clone(),
            token,
            server: ServerGuard::new(handle),
        }
    }

    pub fn shutdown(&mut self) {
        self.server.shutdown();
    }

    pub async fn stop_requested(&self) {
        if let Some(handle) = &self.server.handle {
            handle.stop_requested().await;
        }
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn pub_key(&self) -> &str {
        &self.pub_key
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

pub struct EventPage {
    pub events: Vec<EventEnvelope>,
    pub latest_seq: u64,
}

pub fn server_config(data_dir: &Path) -> ServerConfig {
    ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        data_dir: data_dir.to_path_buf(),
        node_name: "e2e-mac".into(),
        drivers: crate::DRIVERS,
    }
}

/// 在超时内读取下一条满足谓词的事件信封。
pub async fn wait_for_event<F>(
    rx: &mut broadcast::Receiver<HubEvent>,
    timeout_after: Duration,
    mut predicate: F,
) -> Result<EventEnvelope, String>
where
    F: FnMut(&EventEnvelope) -> bool,
{
    let deadline = Instant::now() + timeout_after;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("等待事件超时".into());
        }
        match timeout(remaining, rx.recv()).await {
            Ok(Ok(HubEvent::Envelope { envelope, .. })) if predicate(&envelope) => {
                return Ok(envelope);
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => return Err("事件通道已关闭".into()),
            Err(_) => return Err("等待事件超时".into()),
        }
    }
}

pub async fn connect(
    ws_url: &str,
    pub_key: &str,
    token: Option<&str>,
    hub_id: &str,
) -> Result<(HubPool, broadcast::Receiver<HubEvent>), String> {
    let dialer: Arc<dyn Dialer> = Arc::new(MeshDialer);
    let pool = HubPool::new(dialer);
    let mut events = pool.subscribe();
    pool.connect(HubConfig {
        hub_id: hub_id.to_owned(),
        name: hub_id.to_owned(),
        lan_urls: vec![ws_url.to_owned()],
        relay_url: None,
        hub_pub_key: Some(pub_key.to_owned()),
        token: token.map(ToOwned::to_owned),
        network_mode: Default::default(),
    })
    .await
    .map_err(|err| format!("连接 {hub_id} 失败: {err}"))?;
    wait_connected(&pool, hub_id, &mut events).await?;
    Ok((pool, events))
}

pub async fn wait_connected(
    pool: &HubPool,
    hub_id: &str,
    events: &mut broadcast::Receiver<HubEvent>,
) -> Result<(), String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        if matches!(
            pool.state(hub_id).await,
            Some(ConnectionState::Connected { .. })
        ) {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("连接 {hub_id} 超时"));
        }
        match timeout(remaining, events.recv()).await {
            Ok(Ok(HubEvent::StateChanged { hub_id: id, state })) if id == hub_id => match state {
                ConnectionState::Connected { .. } => return Ok(()),
                ConnectionState::Disconnected { .. } => {
                    return Err(format!("连接 {hub_id} 已断开"));
                }
                ConnectionState::Connecting | ConnectionState::Reconnecting { .. } => {}
            },
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => return Err("连接事件通道已关闭".into()),
            Err(_) => return Err(format!("连接 {hub_id} 超时")),
        }
    }
}

pub async fn rpc(pool: &HubPool, hub_id: &str, command: Command) -> Result<Reply, String> {
    let tag = format!("{command:?}");
    let label = tag.split([' ', '{', '(']).next().unwrap_or("Command");
    pool.send_command(hub_id, command)
        .await
        .map_err(|err| format!("指令 {label} 失败: {err}"))
}

pub fn session_from(reply: Reply) -> Result<Session, String> {
    match reply {
        Reply::Session(session) => Ok(*session),
        Reply::SessionDetail { session, .. } => Ok(*session),
        other => Err(format!("期望会话响应，实际 {other:?}")),
    }
}

fn message_accepted(reply: Reply) -> Result<(bool, Option<String>), String> {
    match reply {
        Reply::MessageAccepted { queued, queue_id } => Ok((queued, queue_id)),
        other => Err(format!("期望消息受理，实际 {other:?}")),
    }
}

pub async fn current_link(pool: &HubPool, hub_id: &str) -> Result<LinkInfo, String> {
    match pool.state(hub_id).await {
        Some(ConnectionState::Connected {
            link: Some(info), ..
        }) => Ok(info),
        other => Err(format!("期望已连接且包含 Welcome.link，实际 {other:?}")),
    }
}

pub fn expect_sessions(reply: Reply) -> Result<Vec<Session>, String> {
    match reply {
        Reply::Sessions { sessions } => Ok(sessions),
        other => Err(format!("期望会话列表，实际 {other:?}")),
    }
}

pub async fn session_events(
    pool: &HubPool,
    hub_id: &str,
    session_id: &str,
) -> Result<(Session, Vec<EventEnvelope>), String> {
    match rpc(
        pool,
        hub_id,
        Command::GetSession {
            session_id: session_id.to_owned(),
            before_seq: None,
            limit: Some(500),
        },
    )
    .await?
    {
        Reply::SessionDetail {
            session, events, ..
        } => Ok((*session, events)),
        other => Err(format!("期望会话详情，实际 {other:?}")),
    }
}

pub async fn send_text(
    pool: &HubPool,
    hub_id: &str,
    session_id: &str,
    text: &str,
    steer: bool,
) -> Result<(bool, Option<String>), String> {
    let reply = rpc(
        pool,
        hub_id,
        Command::SendMessage {
            session_id: session_id.to_owned(),
            text: text.to_owned(),
            images: Vec::new(),
            steer,
            idempotency_key: None,
        },
    )
    .await?;
    message_accepted(reply)
}

pub async fn create_session(pool: &HubPool, hub_id: &str, cwd: &Path) -> Result<String, String> {
    let reply = rpc(
        pool,
        hub_id,
        Command::CreateSession {
            provider: ProviderKind::Mock,
            selection: ModelSelection::default(),
            cwd: Some(cwd.display().to_string()),
            title: Some("e2e-seed".into()),
            permission: None,
            idempotency_key: None,
        },
    )
    .await?;
    let session = session_from(reply)?;
    if session.id.is_empty() || session.provider != ProviderKind::Mock {
        return Err(format!("新建会话不正确: {session:?}"));
    }
    Ok(session.id)
}

pub fn is_user(env: &EventEnvelope, session_id: &str, text: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::UserMessage { text: body, .. } if body == text)
}

fn is_turn_started(env: &EventEnvelope, session_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id) && matches!(env.event, Event::TurnStarted { .. })
}

pub fn is_turn_finished(env: &EventEnvelope, session_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id) && matches!(env.event, Event::TurnFinished { .. })
}

pub async fn next_relevant(
    rx: &mut broadcast::Receiver<HubEvent>,
    deadline: Instant,
    session_id: &str,
) -> Result<EventEnvelope, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("等待会话 {session_id} 的事件超时"));
    }
    wait_for_event(rx, remaining, |env| {
        env.session_id.as_deref() == Some(session_id)
    })
    .await
}

pub async fn collect_own_turn(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    text: &str,
    timeout_after: Duration,
) -> Result<Vec<EventEnvelope>, String> {
    let deadline = Instant::now() + timeout_after;
    let mut window = Vec::new();
    loop {
        let env = next_relevant(rx, deadline, session_id).await?;
        let armed = window.iter().any(|item| is_user(item, session_id, text));
        if !armed && is_turn_finished(&env, session_id) {
            window.clear();
            continue;
        }
        window.push(env);
        let Some(user_at) = window
            .iter()
            .position(|item| is_user(item, session_id, text))
        else {
            continue;
        };
        let finished = window
            .iter()
            .skip(user_at)
            .any(|item| is_turn_finished(item, session_id));
        if finished {
            return Ok(window);
        }
    }
}

pub async fn wait_turn_started(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    text: &str,
    timeout_after: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout_after;
    let mut pending_start = false;
    let mut saw_user = false;
    loop {
        let env = next_relevant(rx, deadline, session_id).await?;
        if !saw_user && is_turn_finished(&env, session_id) {
            pending_start = false;
            continue;
        }
        if is_turn_started(&env, session_id) {
            if saw_user {
                return Ok(());
            }
            pending_start = true;
            continue;
        }
        if is_user(&env, session_id, text) && pending_start {
            return Ok(());
        }
        if is_user(&env, session_id, text) {
            saw_user = true;
        }
    }
}

pub fn joined_text(events: &[EventEnvelope]) -> String {
    let mut text = String::new();
    for env in events {
        match &env.event {
            Event::TextDelta { text: delta } => text.push_str(delta),
            Event::StreamRollback {
                channel: mesh_protocol::StreamChannel::Text,
                chars,
            } => {
                let count = usize::try_from(*chars).unwrap_or(usize::MAX);
                let mut cut = text.len();
                for (idx, _) in text.char_indices().rev().take(count) {
                    cut = idx;
                }
                text.truncate(cut);
            }
            _ => {}
        }
    }
    text
}

pub fn ensure_happy_turn(window: &[EventEnvelope]) -> Result<(), String> {
    let mut text = String::new();
    let mut started = None;
    let mut finished = None;
    let mut tool_started = false;
    let mut tool_finished = false;
    let mut context = false;
    let mut ok = false;
    for (index, env) in window.iter().enumerate() {
        match &env.event {
            Event::TurnStarted { .. } if started.is_none() => started = Some(index),
            Event::TextDelta { text: delta } => text.push_str(delta),
            Event::ToolStarted { .. } => tool_started = true,
            Event::ToolFinished { .. } => tool_finished = true,
            Event::ContextUpdated { .. } => context = true,
            Event::TurnFinished { ok: turn_ok, .. } => {
                finished = Some(index);
                ok = *turn_ok;
            }
            _ => {}
        }
    }
    match (started, finished) {
        (Some(start), Some(end)) if start < end => {}
        _ => return Err("首轮起止顺序不正确".into()),
    }
    if !text.contains("[model=mock-fast]") {
        return Err(format!("正文缺少 [model=mock-fast]: {text}"));
    }
    let mut missing = Vec::new();
    if !tool_started {
        missing.push("ToolStarted");
    }
    if !tool_finished {
        missing.push("ToolFinished");
    }
    if !context {
        missing.push("ContextUpdated");
    }
    if !ok {
        missing.push("TurnFinished(ok)");
    }
    if !missing.is_empty() {
        return Err(format!("首轮缺少事件: {}", missing.join(", ")));
    }
    Ok(())
}

pub fn ensure_finished_ok(window: &[EventEnvelope], session_id: &str) -> Result<(), String> {
    let mut saw = false;
    for env in window {
        if let Event::TurnFinished { ok, .. } = &env.event
            && env.session_id.as_deref() == Some(session_id)
        {
            if !ok {
                return Err("轮次未成功结束".into());
            }
            saw = true;
        }
    }
    if saw {
        Ok(())
    } else {
        Err("未收到成功的 TurnFinished".into())
    }
}

pub fn ensure_strict_seq(events: &[EventEnvelope], start_exclusive: u64) -> Result<(), String> {
    if events.is_empty() {
        return Err("事件列表为空".into());
    }
    for (offset, env) in events.iter().enumerate() {
        let expect = start_exclusive + 1 + offset as u64;
        if env.seq != expect {
            return Err(format!("序号不连续，期望 {expect}，实际 {}", env.seq));
        }
    }
    Ok(())
}

pub fn ensure_live_covered(
    live: &[EventEnvelope],
    since: &[EventEnvelope],
    after: u64,
) -> Result<(), String> {
    for env in live {
        if env.seq <= after {
            continue;
        }
        if !since.iter().any(|item| item.seq == env.seq) {
            return Err(format!("断线补齐遗漏 seq={}", env.seq));
        }
    }
    Ok(())
}

pub fn queue_contains(env: &EventEnvelope, session_id: &str, queue_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::QueueUpdated { queue } if queue.iter().any(|item| item.id == queue_id))
}

pub fn queue_without(env: &EventEnvelope, session_id: &str, queue_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::QueueUpdated { queue } if queue.iter().all(|item| item.id != queue_id))
}
