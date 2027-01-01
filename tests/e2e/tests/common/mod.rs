// `hub` 与 `sessions` 集成测试套件共用的精简真实链路辅助。
// 等待全部走事件通道与 `tokio::time::timeout`，不使用固定延时。

use std::path::Path;
use std::sync::Arc;

use mesh_connector::{ConnectionState, HubConfig, HubEvent, HubPool};
use mesh_protocol::{
    Command, Event, EventEnvelope, HubScope, ModelSelection, ProviderKind, Reply, Session,
};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::{ServerConfig, ServerHandle, start_server};
use mesh_transport::{Dialer, MeshDialer};
use tokio::sync::broadcast;
use tokio::time::{Duration, Instant, timeout};

#[allow(dead_code)]
mod hub_ext;
#[allow(dead_code)]
pub mod pairing;
#[allow(dead_code)]
pub mod ws_probe;

#[allow(unused_imports)]
pub use hub_ext::*;

pub const EVENT_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 创建自动清理的隔离临时目录（基于 `tempfile::TempDir`）。
pub fn temp_dir() -> Result<tempfile::TempDir, String> {
    tempfile::Builder::new()
        .prefix("meshagent-e2e-")
        .tempdir()
        .map_err(|err| format!("创建临时目录失败: {err}"))
}

pub(crate) struct ServerGuard {
    pub(crate) handle: Option<ServerHandle>,
}

impl ServerGuard {
    fn new(handle: ServerHandle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
    }

    pub(crate) async fn shutdown_async(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown_async().await;
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 离开作用域时自动中止托管的后台任务，避免测试提前 `?` 失败导致任务与监听端口泄漏。
#[allow(dead_code)]
pub struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

#[allow(dead_code)]
impl AbortOnDrop {
    pub fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(vec![handle])
    }

    pub fn empty() -> Self {
        Self(Vec::new())
    }

    pub fn push(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.0.retain(|h| !h.is_finished());
        self.0.push(handle);
    }

    pub fn abort_all(&mut self) {
        for handle in self.0.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.abort_all();
    }
}

pub struct Running {
    ws_url: String,
    pub_key: String,
    token: String,
    pub(crate) _server: ServerGuard,
}

impl Running {
    /// 全新数据目录启动，并像普通 Link 一样用首次配对码换取平等 Link 凭证。
    pub async fn boot(data_dir: &Path) -> Result<Self, String> {
        let handle = start_server(server_config(data_dir))
            .await
            .map_err(|err| format!("启动服务失败: {err}"))?;
        let ws_url = handle.ws_url.clone();
        let pub_key = handle.pub_key.clone();
        let server = ServerGuard::new(handle);
        let code = std::fs::read_to_string(data_dir.join(FIRST_PAIRING_FILE))
            .map_err(|err| format!("读取首次配对码失败: {err}"))?;
        let hub = HubPool::new(Arc::new(MeshDialer))
            .pair(&code, "e2e-mac")
            .await
            .map_err(|err| format!("首次配对失败: {err}"))?;
        let token = hub.token.ok_or("首次配对未返回凭证")?;
        Ok(Self {
            ws_url,
            pub_key,
            token,
            _server: server,
        })
    }

    pub fn new(handle: ServerHandle, token: String) -> Self {
        Self {
            ws_url: handle.ws_url.clone(),
            pub_key: handle.pub_key.clone(),
            token,
            _server: ServerGuard::new(handle),
        }
    }

    #[allow(dead_code)]
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    #[allow(dead_code)]
    pub fn pub_key(&self) -> &str {
        &self.pub_key
    }

    #[allow(dead_code)]
    pub fn token(&self) -> &str {
        &self.token
    }

    pub async fn connect(
        &self,
        hub_id: &str,
    ) -> Result<(HubPool, broadcast::Receiver<HubEvent>), String> {
        connect(&self.ws_url, &self.pub_key, Some(&self.token), hub_id).await
    }

    /// 异步等待 Hub 优雅停机、搜索收尾与数据目录独占锁释放完成。
    pub async fn shutdown_async(&mut self) {
        self._server.shutdown_async().await;
    }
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

#[allow(unused_macros)]
macro_rules! rpc_expect {
    ($pool:expr, $hub:expr, $cmd:expr, $pat:pat => $out:expr) => {{
        let reply = $crate::common::rpc($pool, $hub, $cmd).await?;
        match reply {
            $pat => $out,
            other => return Err(format!("期望 {}，实际 {other:?}", stringify!($pat)).into()),
        }
    }};
}
#[allow(unused_imports)]
pub(crate) use rpc_expect;

pub fn session_cmd(
    provider: ProviderKind,
    cwd: Option<&Path>,
    title: Option<&str>,
    selection: ModelSelection,
) -> Command {
    Command::CreateSession {
        provider,
        selection,
        cwd: cwd.map(|p| p.display().to_string()),
        title: title.map(ToOwned::to_owned),
        permission: None,
        idempotency_key: None,
    }
}

#[allow(dead_code)]
pub async fn wait_turn_finished(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    timeout_after: Duration,
) -> Result<(bool, bool), String> {
    let env = wait_for_event(rx, timeout_after, |e| is_turn_finished(e, session_id)).await?;
    match env.event {
        Event::TurnFinished {
            ok, interrupted, ..
        } => Ok((ok, interrupted)),
        other => Err(format!("期望 TurnFinished，实际 {other:?}")),
    }
}

#[allow(dead_code)]
pub async fn wait_turn_ok(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    timeout_after: Duration,
) -> Result<(), String> {
    let (ok, interrupted) = wait_turn_finished(rx, session_id, timeout_after).await?;
    if ok && !interrupted {
        Ok(())
    } else {
        Err(format!(
            "期望轮次成功结束，实际 ok={ok} interrupted={interrupted}"
        ))
    }
}

#[allow(dead_code)]
pub async fn wait_invalidated(
    rx: &mut broadcast::Receiver<HubEvent>,
    scope: HubScope,
    timeout_after: Duration,
) -> Result<(), String> {
    wait_for_event(
        rx,
        timeout_after,
        |e| matches!(e.event, Event::HubInvalidated { scope: s } if s == scope),
    )
    .await
    .map(|_| ())
}

#[allow(dead_code)]
pub async fn wait_process_exited(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    timeout_after: Duration,
) -> Result<(), String> {
    wait_for_event(rx, timeout_after, |e| {
        e.session_id.as_deref() == Some(session_id)
            && matches!(&e.event, Event::SessionUpdated { session } if !session.process_alive)
    })
    .await
    .map(|_| ())
}

pub async fn wait_text_delta(
    rx: &mut broadcast::Receiver<HubEvent>,
    session_id: &str,
    needle: &str,
    timeout_after: Duration,
) -> Result<String, String> {
    let env = wait_for_event(rx, timeout_after, |e| {
        e.session_id.as_deref() == Some(session_id)
            && matches!(&e.event, Event::TextDelta { text } if text.contains(needle))
    })
    .await?;
    match env.event {
        Event::TextDelta { text } => Ok(text),
        other => Err(format!("期望 TextDelta，实际 {other:?}")),
    }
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

pub async fn observed_turn(pool: &HubPool, hub: &str, sid: &str) -> Result<Option<String>, String> {
    let Reply::SessionDetail { events, .. } = rpc(
        pool,
        hub,
        Command::GetSession {
            session_id: sid.to_owned(),
            limit: None,
        },
    )
    .await?
    else {
        return Err("缺少会话详情".into());
    };
    Ok(events.into_iter().rev().find_map(|env| match env.event {
        Event::TurnStarted { turn_id, .. } => Some(turn_id),
        _ => None,
    }))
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
            turn_id: if steer {
                observed_turn(pool, hub_id, session_id).await?
            } else {
                None
            },
            idempotency_key: None,
        },
    )
    .await?;
    message_accepted(reply)
}

pub fn is_user(env: &EventEnvelope, session_id: &str, text: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::UserMessage { text: body, .. } if body == text)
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
