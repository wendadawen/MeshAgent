//! 第 1 阶段精简真实链路：真实后台、真实 SQLite、确定性 mock 驱动。
//!
//! 等待全部走事件通道与 `tokio::time::timeout`，不使用固定延时。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_connector::{ConnectionState, ConnectorError, HubConfig, HubConnector, HubEvent, HubPool};
use mesh_protocol::{
    ApprovalDecision, Command, ErrorCode, Event, EventEnvelope, LinkLevel, PAIRING_PREFIX,
    PermissionMode, ProviderKind, Reply, Session,
};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::{ServerConfig, ServerHandle, start_server};
use mesh_transport::{LanTransport, Transport};
use tokio::sync::broadcast;
use tokio::time::{Duration, Instant, timeout};

const EVENT_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("meshagent-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).map_err(|err| format!("创建临时目录失败: {err}"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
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

struct Running {
    ws_url: String,
    token: String,
    server: ServerGuard,
}

impl Running {
    /// 全新数据目录启动，并像普通 Link 一样用首次配对码换取管理员凭证。
    async fn boot(data_dir: &Path) -> Result<Self, String> {
        let handle = start_server(server_config(data_dir))
            .await
            .map_err(|err| format!("启动服务失败: {err}"))?;
        let code = std::fs::read_to_string(data_dir.join(FIRST_PAIRING_FILE))
            .map_err(|err| format!("读取首次配对码失败: {err}"))?;
        let hub = HubPool::new(Arc::new(LanTransport::new()))
            .pair(&code, "e2e-mac")
            .await
            .map_err(|err| format!("首次配对失败: {err}"))?;
        let token = hub.token.ok_or("首次配对未返回凭证")?;
        Ok(Self::new(handle, token))
    }

    /// 同一数据目录重启并沿用已配对的凭证。若数据库句柄尚未释放，让出调度后重试，直到超时。
    async fn restart(data_dir: &Path, token: String) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match start_server(server_config(data_dir)).await {
                Ok(handle) => return Ok(Self::new(handle, token)),
                Err(err) if Instant::now() >= deadline => {
                    return Err(format!("重启服务失败: {err}"));
                }
                Err(_) => tokio::task::yield_now().await,
            }
        }
    }

    fn new(handle: ServerHandle, token: String) -> Self {
        Self {
            ws_url: handle.ws_url.clone(),
            token,
            server: ServerGuard::new(handle),
        }
    }

    fn shutdown(&mut self) {
        self.server.shutdown();
    }

    async fn stop_requested(&self) {
        if let Some(handle) = &self.server.handle {
            handle.stop_requested().await;
        }
    }

    fn ws_url(&self) -> &str {
        &self.ws_url
    }

    fn token(&self) -> &str {
        &self.token
    }
}

struct EventPage {
    events: Vec<EventEnvelope>,
    latest_seq: u64,
}

fn server_config(data_dir: &Path) -> ServerConfig {
    ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        data_dir: data_dir.to_path_buf(),
        node_name: "e2e-mac".into(),
        enable_mock_provider: true,
    }
}

/// 在超时内读取下一条满足谓词的事件信封。
async fn wait_for_event<F>(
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

async fn connect(
    ws_url: &str,
    token: Option<&str>,
    hub_id: &str,
) -> Result<(HubPool, broadcast::Receiver<HubEvent>), String> {
    let transport: Arc<dyn Transport> = Arc::new(LanTransport::new());
    let pool = HubPool::new(transport);
    let mut events = pool.subscribe();
    pool.connect(HubConfig {
        hub_id: hub_id.to_owned(),
        name: hub_id.to_owned(),
        lan_urls: vec![ws_url.to_owned()],
        relay_url: None,
        token: token.map(ToOwned::to_owned),
    })
    .await
    .map_err(|err| format!("连接 {hub_id} 失败: {err}"))?;
    wait_connected(&pool, hub_id, &mut events).await?;
    Ok((pool, events))
}

async fn wait_connected(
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

async fn rpc(pool: &HubPool, hub_id: &str, command: Command) -> Result<Reply, String> {
    pool.send_command(hub_id, command)
        .await
        .map_err(|err| format!("指令失败: {err}"))
}

fn session_from(reply: Reply) -> Result<Session, String> {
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

fn expect_sessions(reply: Reply) -> Result<Vec<Session>, String> {
    match reply {
        Reply::Sessions { sessions } => Ok(sessions),
        other => Err(format!("期望会话列表，实际 {other:?}")),
    }
}

fn expect_events(reply: Reply) -> Result<EventPage, String> {
    match reply {
        Reply::Events { events, latest_seq } => Ok(EventPage { events, latest_seq }),
        other => Err(format!("期望事件页，实际 {other:?}")),
    }
}

async fn send_text(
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
        },
    )
    .await?;
    message_accepted(reply)
}

async fn create_session(pool: &HubPool, hub_id: &str, cwd: &Path) -> Result<String, String> {
    let reply = rpc(
        pool,
        hub_id,
        Command::CreateSession {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            cwd: Some(cwd.display().to_string()),
            title: Some("e2e-seed".into()),
            permission: None,
        },
    )
    .await?;
    let session = session_from(reply)?;
    if session.id.is_empty() || session.provider != ProviderKind::Mock {
        return Err(format!("新建会话不正确: {session:?}"));
    }
    Ok(session.id)
}

fn is_user(env: &EventEnvelope, session_id: &str, text: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::UserMessage { text: body, .. } if body == text)
}

fn is_turn_started(env: &EventEnvelope, session_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id) && matches!(env.event, Event::TurnStarted { .. })
}

fn is_turn_finished(env: &EventEnvelope, session_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id) && matches!(env.event, Event::TurnFinished { .. })
}

async fn next_relevant(
    rx: &mut broadcast::Receiver<HubEvent>,
    deadline: Instant,
    session_id: &str,
) -> Result<EventEnvelope, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("等待会话 {session_id} 的事件超时"));
    }
    wait_for_event(rx, remaining, |env| {
        env.session_id.as_deref() == Some(session_id) || matches!(env.event, Event::Notice { .. })
    })
    .await
}

async fn collect_own_turn(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    text: &str,
    timeout_after: Duration,
    require_notice: bool,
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
        let noticed = window
            .iter()
            .any(|item| matches!(item.event, Event::Notice { .. }));
        if finished && (!require_notice || noticed) {
            return Ok(window);
        }
    }
}

async fn wait_turn_started(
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

fn joined_text(events: &[EventEnvelope]) -> String {
    let mut text = String::new();
    for env in events {
        if let Event::TextDelta { text: delta } = &env.event {
            text.push_str(delta);
        }
    }
    text
}

fn ensure_happy_turn(window: &[EventEnvelope]) -> Result<(), String> {
    let mut text = String::new();
    let mut started = None;
    let mut finished = None;
    let mut tool_started = false;
    let mut tool_finished = false;
    let mut context = false;
    let mut notice = false;
    let mut ok = false;
    for (index, env) in window.iter().enumerate() {
        match &env.event {
            Event::TurnStarted { .. } if started.is_none() => started = Some(index),
            Event::TextDelta { text: delta } => text.push_str(delta),
            Event::ToolStarted { .. } => tool_started = true,
            Event::ToolFinished { .. } => tool_finished = true,
            Event::ContextUpdated { .. } => context = true,
            Event::Notice { .. } => notice = true,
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
    if !notice {
        missing.push("Notice");
    }
    if !ok {
        missing.push("TurnFinished(ok)");
    }
    if !missing.is_empty() {
        return Err(format!("首轮缺少事件: {}", missing.join(", ")));
    }
    Ok(())
}

fn ensure_finished_ok(window: &[EventEnvelope], session_id: &str) -> Result<(), String> {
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

fn ensure_strict_seq(events: &[EventEnvelope], start_exclusive: u64) -> Result<(), String> {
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

fn ensure_live_covered(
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

fn queue_contains(env: &EventEnvelope, session_id: &str, queue_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::QueueUpdated { queue } if queue.iter().any(|item| item.id == queue_id))
}

fn queue_without(env: &EventEnvelope, session_id: &str, queue_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::QueueUpdated { queue } if queue.iter().all(|item| item.id != queue_id))
}

async fn verify_baseline(pool: &HubPool, hub_id: &str) -> Result<(), String> {
    match rpc(pool, hub_id, Command::Ping).await? {
        Reply::Pong { .. } => {}
        other => return Err(format!("Ping 失败: {other:?}")),
    }
    match rpc(pool, hub_id, Command::ServerInfo).await? {
        Reply::ServerInfo(info) if info.name == "e2e-mac" && !info.node_id.is_empty() => {}
        Reply::ServerInfo(info) => return Err(format!("节点信息不正确: {info:?}")),
        other => return Err(format!("ServerInfo 失败: {other:?}")),
    }
    match rpc(pool, hub_id, Command::ListProviders).await? {
        Reply::Providers { providers } => {
            let Some(mock) = providers
                .iter()
                .find(|item| item.kind == ProviderKind::Mock)
            else {
                return Err("厂商列表缺少 Mock".into());
            };
            let has_fast = mock.models.iter().any(|model| model.id == "mock-fast");
            let has_pro = mock.models.iter().any(|model| model.id == "mock-pro");
            if !mock.available || !has_fast || !has_pro {
                return Err(format!("Mock 厂商状态不正确: {mock:?}"));
            }
        }
        other => return Err(format!("ListProviders 失败: {other:?}")),
    }
    match rpc(pool, hub_id, Command::ListDirs { path: None }).await? {
        Reply::Dirs { current, .. } if !current.is_empty() => Ok(()),
        Reply::Dirs { .. } => Err("目录列表缺少当前路径".into()),
        other => Err(format!("ListDirs 失败: {other:?}")),
    }
}

async fn verify_queue_interrupt(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    hub_id: &str,
    session_id: &str,
) -> Result<(), String> {
    let (queued, _) = send_text(pool, hub_id, session_id, "[slow]", false).await?;
    if queued {
        return Err("空闲时 [slow] 不应排队".into());
    }
    wait_turn_started(events, session_id, "[slow]", EVENT_TIMEOUT).await?;
    let (queued, queue_id) = send_text(pool, hub_id, session_id, "请排队", false).await?;
    if !queued {
        return Err("执行中的普通消息应返回 queued=true".into());
    }
    let Some(queue_id) = queue_id else {
        return Err("排队结果缺少 queue_id".into());
    };
    wait_for_event(events, EVENT_TIMEOUT, |env| {
        queue_contains(env, session_id, &queue_id)
    })
    .await?;
    rpc(
        pool,
        hub_id,
        Command::CancelQueuedMessage {
            session_id: session_id.to_owned(),
            queue_id: queue_id.clone(),
        },
    )
    .await?;
    wait_for_event(events, EVENT_TIMEOUT, |env| {
        queue_without(env, session_id, &queue_id)
    })
    .await?;
    rpc(
        pool,
        hub_id,
        Command::InterruptSession {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    wait_for_event(events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session_id)
            && matches!(env.event, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    Ok(())
}

async fn verify_approval(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    hub_id: &str,
    session_id: &str,
) -> Result<(), String> {
    rpc(
        pool,
        hub_id,
        Command::SetSessionPermission {
            session_id: session_id.to_owned(),
            permission: PermissionMode::Ask,
        },
    )
    .await?;
    let (queued, _) = send_text(pool, hub_id, session_id, "[need_approval]", false).await?;
    if queued {
        return Err("空闲会话的审批消息不应排队".into());
    }
    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut approval_id = None;
    let mut text = String::new();
    let mut resolved = false;
    let mut finished_ok = false;
    while approval_id.is_none() || !resolved || !text.contains("已允许") || !finished_ok {
        let env = next_relevant(events, deadline, session_id).await?;
        if approval_id.is_none() {
            if let Event::ApprovalRequested { request } = &env.event
                && request.session_id == session_id
            {
                let id = request.id.clone();
                rpc(
                    pool,
                    hub_id,
                    Command::RespondApproval {
                        session_id: session_id.to_owned(),
                        approval_id: id.clone(),
                        decision: ApprovalDecision::Allow,
                    },
                )
                .await?;
                approval_id = Some(id);
            }
            continue;
        }
        match &env.event {
            Event::ApprovalResolved {
                approval_id: id,
                decision,
                ..
            } if approval_id.as_ref() == Some(id) && *decision == ApprovalDecision::Allow => {
                resolved = true;
            }
            Event::TextDelta { text: delta } if env.session_id.as_deref() == Some(session_id) => {
                text.push_str(delta);
            }
            Event::TurnFinished { ok: true, .. }
                if env.session_id.as_deref() == Some(session_id) =>
            {
                finished_ok = true;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn verify_daily(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    hub_id: &str,
    session_id: &str,
) -> Result<(), String> {
    rpc(
        pool,
        hub_id,
        Command::SetSessionModel {
            session_id: session_id.to_owned(),
            model: "mock-pro".into(),
            effort: Some("high".into()),
            fast: Some(false),
        },
    )
    .await?;
    let (queued, _) = send_text(pool, hub_id, session_id, "探测模型", false).await?;
    if queued {
        return Err("切换模型后的消息不应排队".into());
    }
    let window = collect_own_turn(events, session_id, "探测模型", EVENT_TIMEOUT, false).await?;
    let text = joined_text(&window);
    if !text.contains("[model=mock-pro]") {
        return Err(format!("缺少模型回显: {text}"));
    }
    ensure_finished_ok(&window, session_id)?;

    rpc(
        pool,
        hub_id,
        Command::RenameSession {
            session_id: session_id.to_owned(),
            title: "e2e-renamed-marker".into(),
        },
    )
    .await?;
    let found = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: false,
                query: Some("e2e-renamed-marker".into()),
            },
        )
        .await?,
    )?;
    match found.iter().find(|session| session.id == session_id) {
        Some(session) if session.title == "e2e-renamed-marker" => {}
        Some(session) => return Err(format!("标题未更新: {}", session.title)),
        None => return Err("按标题搜索未找到会话".into()),
    }

    rpc(
        pool,
        hub_id,
        Command::CompactSession {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    match rpc(
        pool,
        hub_id,
        Command::ListSlashCommands {
            session_id: session_id.to_owned(),
        },
    )
    .await?
    {
        Reply::SlashCommands { commands }
            if commands.iter().any(|cmd| cmd.name.contains("compact")) => {}
        Reply::SlashCommands { .. } => return Err("斜杠命令缺少 compact".into()),
        other => return Err(format!("ListSlashCommands 失败: {other:?}")),
    }

    rpc(
        pool,
        hub_id,
        Command::ArchiveSession {
            session_id: session_id.to_owned(),
            archived: true,
        },
    )
    .await?;
    let active = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: false,
                query: Some("e2e-renamed-marker".into()),
            },
        )
        .await?,
    )?;
    if active.iter().any(|session| session.id == session_id) {
        return Err("归档后仍出现在未归档列表".into());
    }
    let archived = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: true,
                query: Some("e2e-renamed-marker".into()),
            },
        )
        .await?,
    )?;
    match archived.iter().find(|session| session.id == session_id) {
        Some(session) if session.archived => Ok(()),
        Some(_) => Err("归档标记未生效".into()),
        None => Err("归档列表未找到会话".into()),
    }
}

async fn verify_pairing(admin: &HubPool, hub_id: &str, ws_url: &str) -> Result<(), String> {
    let (code, _) = match rpc(
        admin,
        hub_id,
        Command::CreatePairingCode {
            level: LinkLevel::Write,
        },
    )
    .await?
    {
        Reply::PairingCode { code, expires_at } => (code, expires_at),
        other => return Err(format!("期望配对码，实际 {other:?}")),
    };
    if !code.starts_with(PAIRING_PREFIX) {
        return Err(format!("配对码前缀不正确: {code}"));
    }

    let (pair_pool, _events) = connect(ws_url, None, "e2e-pair").await?;
    let reply = rpc(
        &pair_pool,
        "e2e-pair",
        Command::RedeemPairingCode {
            code,
            link_name: "e2e-phone".into(),
        },
    )
    .await?;
    let (link, token) = match reply {
        Reply::Paired { link, token } => (link, token),
        other => return Err(format!("兑换配对码失败: {other:?}")),
    };
    if link.level != LinkLevel::Write || link.name != "e2e-phone" || token.trim().is_empty() {
        return Err(format!("配对结果不正确: {link:?}"));
    }
    pair_pool
        .disconnect("e2e-pair")
        .await
        .map_err(|err| format!("断开配对连接失败: {err}"))?;

    let (writer, _events) = connect(ws_url, Some(&token), "e2e-writer").await?;
    match rpc(
        &writer,
        "e2e-writer",
        Command::ListSessions {
            include_archived: true,
            query: None,
        },
    )
    .await?
    {
        Reply::Sessions { .. } => {}
        other => return Err(format!("读写 Link 无法列出会话: {other:?}")),
    }
    match writer
        .send_command(
            "e2e-writer",
            Command::CreatePairingCode {
                level: LinkLevel::Write,
            },
        )
        .await
    {
        Err(ConnectorError::Remote(ref e)) if e.code == ErrorCode::Forbidden => {}
        Ok(reply) => return Err(format!("读写 Link 不应创建配对码: {reply:?}")),
        Err(err) => return Err(format!("读写 Link 被拒绝的方式不正确: {err}")),
    }
    writer
        .disconnect("e2e-writer")
        .await
        .map_err(|err| format!("断开读写连接失败: {err}"))?;

    let links = match rpc(admin, hub_id, Command::ListLinks).await? {
        Reply::Links { links } => links,
        other => return Err(format!("ListLinks 失败: {other:?}")),
    };
    if !links.iter().any(|item| item.id == link.id) {
        return Err("Link 列表缺少刚配对的 Link".into());
    }
    rpc(
        admin,
        hub_id,
        Command::RevokeLink {
            link_id: link.id.clone(),
        },
    )
    .await?;
    let links = match rpc(admin, hub_id, Command::ListLinks).await? {
        Reply::Links { links } => links,
        other => return Err(format!("撤销后 ListLinks 失败: {other:?}")),
    };
    if links.iter().any(|item| item.id == link.id) {
        return Err("撤销后 Link 仍在列表中".into());
    }
    Ok(())
}

async fn verify_lifecycle(running: &Running, cwd: &Path) -> Result<(), String> {
    let (pool, mut events) = connect(running.ws_url(), Some(running.token()), "e2e-admin").await?;
    verify_baseline(&pool, "e2e-admin").await?;
    let session_id = create_session(&pool, "e2e-admin", cwd).await?;
    let (queued, _) = send_text(&pool, "e2e-admin", &session_id, "你好 MeshAgent", false).await?;
    if queued {
        return Err("空闲会话首条消息不应排队".into());
    }
    let window = collect_own_turn(
        &mut events,
        &session_id,
        "你好 MeshAgent",
        EVENT_TIMEOUT,
        true,
    )
    .await?;
    ensure_happy_turn(&window)?;
    verify_queue_interrupt(&pool, &mut events, "e2e-admin", &session_id).await?;
    verify_approval(&pool, &mut events, "e2e-admin", &session_id).await?;
    verify_daily(&pool, &mut events, "e2e-admin", &session_id).await?;
    verify_pairing(&pool, "e2e-admin", running.ws_url()).await?;
    pool.disconnect("e2e-admin")
        .await
        .map_err(|err| format!("断开管理连接失败: {err}"))?;
    Ok(())
}

async fn finish_turn1(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    cwd: &Path,
) -> Result<(String, String, u64), String> {
    let session_id = create_session(pool, "e2e-admin", cwd).await?;
    let (queued, _) = send_text(pool, "e2e-admin", &session_id, "你好 MeshAgent", false).await?;
    if queued {
        return Err("第 1 轮不应排队".into());
    }
    collect_own_turn(events, &session_id, "你好 MeshAgent", EVENT_TIMEOUT, false).await?;
    let session = session_from(
        rpc(
            pool,
            "e2e-admin",
            Command::GetSession {
                session_id: session_id.clone(),
            },
        )
        .await?,
    )?;
    let external_id = match session.external_id {
        Some(id) if !id.is_empty() => id,
        _ => return Err("第 1 轮后缺少 external_id".into()),
    };
    let history = expect_events(
        rpc(
            pool,
            "e2e-admin",
            Command::EventsSince {
                since_seq: 0,
                limit: None,
            },
        )
        .await?,
    )?;
    ensure_strict_seq(&history.events, 0)?;
    if history.events.last().map(|env| env.seq) != Some(history.latest_seq) {
        return Err("第 1 轮事件页未覆盖最新序号".into());
    }
    if !joined_text(&history.events).contains("[model=mock-fast]") {
        return Err("持久化历史缺少首轮模型标记".into());
    }
    Ok((session_id, external_id, history.latest_seq))
}

async fn verify_turn2(
    running: &Running,
    session_id: &str,
    external_id: &str,
    seq_after_turn1: u64,
) -> Result<(), String> {
    let (pool, mut events) = connect(running.ws_url(), Some(running.token()), "e2e-resume").await?;
    let session = session_from(
        rpc(
            &pool,
            "e2e-resume",
            Command::GetSession {
                session_id: session_id.to_owned(),
            },
        )
        .await?,
    )?;
    if session.id != session_id || session.external_id.as_deref() != Some(external_id) {
        return Err(format!("重启后会话未保留: {session:?}"));
    }
    let restored = expect_events(
        rpc(
            &pool,
            "e2e-resume",
            Command::EventsSince {
                since_seq: 0,
                limit: None,
            },
        )
        .await?,
    )?;
    if restored.latest_seq != seq_after_turn1
        || !joined_text(&restored.events).contains("[model=mock-fast]")
    {
        return Err(format!("重启后历史丢失，latest={}", restored.latest_seq));
    }
    ensure_strict_seq(&restored.events, 0)?;

    let (queued, _) = send_text(&pool, "e2e-resume", session_id, "第二轮", false).await?;
    if queued {
        return Err("第 2 轮不应排队".into());
    }
    let live = collect_own_turn(&mut events, session_id, "第二轮", EVENT_TIMEOUT, false).await?;
    let marker = format!("[ext={external_id}]");
    if !joined_text(&live).contains(&marker) {
        return Err(format!("第 2 轮输出缺少 {marker}: {}", joined_text(&live)));
    }
    ensure_finished_ok(&live, session_id)?;
    let session = session_from(
        rpc(
            &pool,
            "e2e-resume",
            Command::GetSession {
                session_id: session_id.to_owned(),
            },
        )
        .await?,
    )?;
    if session.external_id.as_deref() != Some(external_id) {
        return Err("第 2 轮后 external_id 发生变化".into());
    }
    pool.disconnect("e2e-resume")
        .await
        .map_err(|err| format!("断开续聊连接失败: {err}"))?;

    let (catchup, _events) =
        connect(running.ws_url(), Some(running.token()), "e2e-catchup").await?;
    let incremental = expect_events(
        rpc(
            &catchup,
            "e2e-catchup",
            Command::EventsSince {
                since_seq: seq_after_turn1,
                limit: None,
            },
        )
        .await?,
    )?;
    ensure_strict_seq(&incremental.events, seq_after_turn1)?;
    if incremental.events.last().map(|env| env.seq) != Some(incremental.latest_seq) {
        return Err("增量事件页未覆盖最新序号".into());
    }
    if !joined_text(&incremental.events).contains(&marker) {
        return Err(format!("补齐事件缺少 {marker}"));
    }
    ensure_live_covered(&live, &incremental.events, seq_after_turn1)?;
    catchup
        .disconnect("e2e-catchup")
        .await
        .map_err(|err| format!("断开补齐连接失败: {err}"))?;
    Ok(())
}

#[tokio::test]
async fn full_phase1_session_lifecycle() -> Result<(), String> {
    let temp = TempDir::create()?;
    let mut running = Running::boot(temp.path()).await?;
    let result = verify_lifecycle(&running, temp.path()).await;
    running.shutdown();
    result
}

#[tokio::test]
async fn admin_link_can_stop_hub() -> Result<(), String> {
    let temp = TempDir::create()?;
    let mut running = Running::boot(temp.path()).await?;
    let (pool, _events) = connect(running.ws_url(), Some(running.token()), "e2e-stop").await?;
    let reply = rpc(&pool, "e2e-stop", Command::StopHub).await?;
    let stopped = timeout(EVENT_TIMEOUT, running.stop_requested()).await;
    running.shutdown();
    match (reply, stopped) {
        (Reply::Ok, Ok(())) => Ok(()),
        (Reply::Ok, Err(_)) => Err("Hub 未收到停止请求".into()),
        (other, _) => Err(format!("停止 Hub 返回了意外结果: {other:?}")),
    }
}

#[tokio::test]
async fn restart_resume_and_reconnect_catchup() -> Result<(), String> {
    let temp = TempDir::create()?;
    let mut running = Running::boot(temp.path()).await?;
    let turn1 = {
        let (pool, mut events) =
            connect(running.ws_url(), Some(running.token()), "e2e-admin").await?;
        let result = finish_turn1(&pool, &mut events, temp.path()).await;
        let disconnected = pool
            .disconnect("e2e-admin")
            .await
            .map_err(|err| format!("断开第 1 轮连接失败: {err}"));
        match (result, disconnected) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err),
        }
    }?;
    let (session_id, external_id, seq_after_turn1) = turn1;
    running.shutdown();
    tokio::task::yield_now().await;
    let token = running.token().to_owned();
    running = Running::restart(temp.path(), token).await?;
    let result = verify_turn2(&running, &session_id, &external_id, seq_after_turn1).await;
    running.shutdown();
    result
}
