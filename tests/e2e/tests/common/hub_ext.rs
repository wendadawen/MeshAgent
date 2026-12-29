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
    /// 同一数据目录紧接重启并沿用已配对的凭证（单次直启不重试，直接暴露停机后锁或句柄未释放的竞态）。
    pub async fn restart(data_dir: &Path, token: String) -> Result<Self, String> {
        let handle = start_server(server_config(data_dir))
            .await
            .map_err(|err| format!("重启服务失败: {err}"))?;
        Ok(Self::new(handle, token))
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

/// 定位或按当前测试 profile/target 一次性构建最新 `mesh-server` 可执行文件。
#[allow(dead_code)]
pub fn find_or_build_server_bin() -> Result<std::path::PathBuf, String> {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    if let Some(env_bin) = std::env::var_os("CARGO_BIN_EXE_mesh-server") {
        let candidate = PathBuf::from(env_bin);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let bin_name = format!("mesh-server{}", std::env::consts::EXE_SUFFIX);
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let workspace_root = manifest_dir
                .parent()
                .and_then(Path::parent)
                .ok_or("无法定位仓库根目录")?;
            let target_root = match std::env::var_os("CARGO_TARGET_DIR") {
                Some(dir) if !dir.is_empty() => {
                    let p = PathBuf::from(dir);
                    if p.is_absolute() {
                        p
                    } else {
                        workspace_root.join(p)
                    }
                }
                _ => workspace_root.join("target"),
            };

            let exe = std::env::current_exe().map_err(|e| format!("获取测试路径失败: {e}"))?;
            let exe_canon = std::fs::canonicalize(&exe).unwrap_or(exe);
            let target_canon =
                std::fs::canonicalize(&target_root).unwrap_or_else(|_| target_root.clone());
            let rel = exe_canon.strip_prefix(&target_canon).map_err(|_| {
                format!(
                    "测试产物不在 target 目录 {} 下: {}",
                    target_canon.display(),
                    exe_canon.display()
                )
            })?;
            let comps: Vec<&str> = rel
                .components()
                .map(|c| {
                    c.as_os_str()
                        .to_str()
                        .ok_or_else(|| format!("测试路径包含非 UTF-8 分量: {}", rel.display()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            // 兼容传统 `<profile>/deps/<test>` 与新版 `<profile>/build/<pkg>/<hash>/out/<test>` 两种布局。
            let (triple, profile_name) = match comps.as_slice() {
                [profile, "deps", _] | [profile, "build", ..] => (None, *profile),
                [triple, profile, "deps", _] | [triple, profile, "build", ..] => {
                    (Some(*triple), *profile)
                }
                _ => {
                    return Err(format!(
                        "无法从测试路径推导 profile/target: {}",
                        rel.display()
                    ));
                }
            };
            let profile_dir = match triple {
                Some(t) => target_root.join(t).join(profile_name),
                None => target_root.join(profile_name),
            };
            let cargo_profile = match profile_name {
                "debug" => "dev",
                other => other,
            };

            let mut cmd = std::process::Command::new("cargo");
            cmd.args([
                "build",
                "-p",
                "mesh-server",
                "--bin",
                "mesh-server",
                "--profile",
                cargo_profile,
            ])
            .current_dir(workspace_root);
            if let Some(target_triple) = triple {
                cmd.args(["--target", target_triple]);
            }
            let status = cmd
                .status()
                .map_err(|e| format!("构建 mesh-server 失败: {e}"))?;
            if !status.success() {
                return Err(format!("构建 mesh-server 退出码异常: {status}"));
            }
            let candidate = profile_dir.join(&bin_name);
            if candidate.is_file() {
                Ok(candidate)
            } else {
                Err(format!("未找到构建产物: {}", candidate.display()))
            }
        })
        .clone()
}
