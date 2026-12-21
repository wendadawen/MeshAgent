//! 仅由 `hub` 集成测试套件使用的重启、配对与事件断言辅助。

use std::path::Path;

use mesh_connector::{ConnectionState, HubEvent, HubPool};
use mesh_protocol::{
    Command, Event, EventEnvelope, LinkInfo, ModelSelection, ProviderKind, Reply, Session,
};
use mesh_server::start_server;
use tokio::sync::broadcast;
use tokio::time::{Duration, Instant};

use super::{Running, is_turn_finished, is_user, next_relevant, rpc, server_config, session_from};

impl Running {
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

    pub fn shutdown(&mut self) {
        self._server.shutdown();
    }

    pub async fn stop_requested(&self) {
        if let Some(handle) = &self._server.handle {
            handle.stop_requested().await;
        }
    }

    pub async fn pair_link(
        &self,
        issuer: &HubPool,
        issuer_hub: &str,
        peer_hub: &str,
        link_name: &str,
    ) -> Result<(LinkInfo, String, HubPool, broadcast::Receiver<HubEvent>), String> {
        super::pairing::pair_link(
            issuer,
            issuer_hub,
            &self.ws_url,
            &self.pub_key,
            peer_hub,
            link_name,
        )
        .await
    }
}

pub struct EventPage {
    pub events: Vec<EventEnvelope>,
    pub latest_seq: u64,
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

pub async fn create_session(pool: &HubPool, hub_id: &str, cwd: &Path) -> Result<String, String> {
    let reply = rpc(
        pool,
        hub_id,
        super::session_cmd(
            ProviderKind::Mock,
            Some(cwd),
            Some("e2e-seed"),
            ModelSelection::default(),
        ),
    )
    .await?;
    let session = session_from(reply)?;
    if session.id.is_empty() || session.provider != ProviderKind::Mock {
        return Err(format!("新建会话不正确: {session:?}"));
    }
    Ok(session.id)
}

fn is_turn_started(env: &EventEnvelope, session_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id) && matches!(env.event, Event::TurnStarted { .. })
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
        && matches!(&env.event, Event::QueueUpdated { queue, .. } if queue.iter().any(|item| item.id == queue_id))
}

pub fn queue_without(env: &EventEnvelope, session_id: &str, queue_id: &str) -> bool {
    env.session_id.as_deref() == Some(session_id)
        && matches!(&env.event, Event::QueueUpdated { queue, .. } if queue.iter().all(|item| item.id != queue_id))
}

/// 在隔离 Git 环境变量下执行 `git -C <dir> <args...>`，供 hub E2E 用例复用。
pub fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    let output = cmd
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|err| format!("执行 git {} 失败: {err}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {} 失败: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
