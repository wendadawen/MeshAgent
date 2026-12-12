//! 零推理 Cursor 真机验收：合并原单测探测预热与原生会话目录校验，统一复用 `smoke_home` 隔离。

use std::fs;
use std::path::Path;
use std::time::Duration;

use mesh_connector::{HubConnector, HubPool};
use mesh_protocol::{Command, Event, PermissionMode, ProviderKind, Reply};
use serde_json::{Value, json};
use tokio::process::Command as ProcessCommand;
use tokio::time::timeout;
use uuid::Uuid;

use crate::common::{EVENT_TIMEOUT, Running, TempDir, connect, rpc, session_from, wait_for_event};
use crate::{Chat, MODEL, Result, smoke_home};

pub(crate) const CASE: &str = "profile::native_cursor_profile";

// libtest 的 --exact 写错名称也会以 0 退出，必须核对确有 1 条用例通过。
async fn run_ignored_case(case: &str, limit: Duration, cmd: &mut ProcessCommand) -> Result {
    let out = timeout(
        limit,
        cmd.args([
            "--exact",
            case,
            "--ignored",
            "--nocapture",
            "--format=pretty",
        ])
        .kill_on_drop(true)
        .output(),
    )
    .await??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !stdout.contains("test result: ok. 1 passed;") {
        return Err(format!(
            "隔离进程未成功执行 {case}：{}\n{stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

/// 零推理探测与预热：校验旧 `claude-*` 过滤、`grok-4.7 low / fast=false` 预热、主动停止、双会话独立原生 ID 与 `meta.json`。
#[tokio::test]
#[ignore = "需 MESH_CURSOR_SMOKE_HOME=<专用目录> 或 MESH_CURSOR_LIVE=1；仅探测与预热，不发模型请求"]
async fn native_cursor_profile() -> Result {
    if std::env::var_os("MESH_LIVE_WORKER").is_none() {
        let smoke = smoke_home::resolve(
            std::env::var_os("MESH_CURSOR_SMOKE_HOME").as_deref(),
            std::env::var_os("MESH_CURSOR_LIVE").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        let search = mesh_execution::agent_search_path().or_else(|| std::env::var_os("PATH"));
        let real_bin = smoke_home::resolve_cursor_bin(
            std::env::var_os("MESH_REAL_CURSOR_BIN").as_deref(),
            search.as_deref(),
        )?;
        let mut cmd = ProcessCommand::new(std::env::current_exe()?);
        smoke_home::configure_worker(&mut cmd, smoke)?;
        cmd.env("MESH_REAL_CURSOR_BIN", &real_bin)
            .env("MESHAGENT_CURSOR_BIN", &real_bin)
            .env("MESHAGENT_CLAUDE_BIN", "/usr/bin/false")
            .env("MESHAGENT_CODEX_BIN", "/usr/bin/false")
            .env("MESHAGENT_AGY_BIN", "/usr/bin/false")
            .env("MESH_LIVE_WORKER", CASE);
        return run_ignored_case(CASE, Duration::from_secs(90), &mut cmd).await;
    }
    let real_bin = std::env::var_os("MESH_REAL_CURSOR_BIN").ok_or("缺少真实 CLI 路径")?;
    if std::env::var_os("MESHAGENT_HOME").is_some()
        || std::env::var("MESH_LIVE_WORKER").as_deref() != Ok(CASE)
        || std::env::var_os("MESHAGENT_CURSOR_BIN").as_deref() != Some(real_bin.as_os_str())
    {
        return Err("零推理探测子进程环境不匹配".into());
    }
    smoke_home::verify_worker()?;

    let data = TempDir::create()?;
    let mut hub = Running::boot(data.path()).await?;
    let (pool, _) = connect(hub.ws_url(), hub.pub_key(), Some(hub.token()), "hub").await?;
    let outcome = verify_profile(&pool, data.path()).await;
    pool.disconnect("hub").await?;
    hub.shutdown();
    outcome
}

async fn verify_profile(pool: &HubPool, root: &Path) -> Result {
    let providers = match rpc(
        pool,
        "hub",
        Command::ListProviders {
            force_refresh: true,
        },
    )
    .await?
    {
        Reply::Providers { providers } => providers,
        other => return Err(format!("期望厂商列表，实际 {other:?}").into()),
    };
    let cursor = providers
        .into_iter()
        .find(|p| p.kind == ProviderKind::Cursor)
        .ok_or("缺少 Cursor 厂商信息")?;
    if !cursor.available
        || cursor.models.iter().any(|m| m.id.starts_with("claude-"))
        || !cursor.models.iter().any(|m| m.id == MODEL)
    {
        return Err(format!(
            "Cursor 探测异常：available={}，models={}",
            cursor.available,
            cursor.models.len()
        )
        .into());
    }

    let a = Chat::new(pool, root, PermissionMode::Auto).await?;
    let b = Chat::new(pool, root, PermissionMode::Auto).await?;
    if warm_and_stop(pool, &a).await? == warm_and_stop(pool, &b).await? {
        return Err("两个独立会话复用了同一个原生 ID".into());
    }
    Ok(())
}

async fn warm_and_stop(pool: &HubPool, chat: &Chat) -> Result<String> {
    let mut rx = pool.subscribe();
    let woken = session_from(
        rpc(
            pool,
            "hub",
            Command::WakeSession {
                session_id: chat.id.clone(),
            },
        )
        .await?,
    )?;
    let id: Result<String> = async {
        if !woken.process_alive {
            return Err("WakeSession 后进程未处于活跃状态".into());
        }
        if let Some(id) = woken.external_id {
            return Ok(id);
        }
        let env = wait_for_event(&mut rx, EVENT_TIMEOUT, |e| {
            matches!(
                &e.event,
                Event::SessionUpdated { session }
                    if session.id == chat.id && session.external_id.is_some()
            )
        })
        .await?;
        let Event::SessionUpdated { session } = env.event else {
            return Err("等待原生 ID 收到意外事件".into());
        };
        session
            .external_id
            .ok_or_else(|| "唤醒后缺少原生 ID".into())
    }
    .await;
    let slept = rpc(
        pool,
        "hub",
        Command::SleepSession {
            session_id: chat.id.clone(),
        },
    )
    .await
    .and_then(session_from);
    let id = id?;
    let slept = slept?;
    if slept.process_alive || slept.external_id.as_deref() != Some(id.as_str()) {
        return Err("SleepSession 未主动停止进程或丢失原生 ID".into());
    }
    Uuid::parse_str(&id)?;
    // 空线程没有对话，不会触发 SQLite 写入；此处校验独立落盘目录与工作目录元数据。
    let dir = chat.dir.join("cursor/acp-sessions").join(&id);
    let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json"))?)?;
    if !dir.is_dir() || meta["cwd"] != json!(chat.dir.join("workspace")) {
        return Err("原生会话目录或 meta.json 的 cwd 不匹配".into());
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// 无账号合成验证：专用目录优先于 `MESH_CURSOR_LIVE=1`，过滤旧模型并以低档完成零推理预热与停机。
    #[tokio::test]
    async fn synthetic_smoke_home_priority_and_zero_prompt_profile() -> Result {
        let real = TempDir::create()?;
        let smoke = TempDir::create()?;
        let bin_dir = TempDir::create()?;
        let expected_smoke = smoke.path().canonicalize()?;
        let fake = bin_dir.path().join("agent");
        let script = format!(
            r#"#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const rl = require('node:readline');
if (fs.realpathSync(process.env.HOME || '') !== {expected_smoke:?}) process.exit(21);
if (process.env.AGENT_CLI_CREDENTIAL_STORE !== 'file') process.exit(22);
if (process.env.MESHAGENT_HOME || process.env.MESH_CURSOR_LIVE || process.env.CURSOR_API_KEY) process.exit(23);
const arg = process.argv[2];
if (arg === '--version') {{ console.log('agent 0.0.0-synthetic'); process.exit(0); }}
if (arg === 'models') {{
  console.log('claude-opus-5-5-high - Claude Opus 5.5 High\ngrok-4.7-low - Grok 4.7 Low\ngrok-4.7-high - Grok 4.7 High');
  process.exit(0);
}}
if (arg !== 'acp') process.exit(24);
let parameterized = false;
const cur = {{ model: 'auto', context: '256k', reasoning_effort: 'high', fast: 'true' }};
const wanted = {{ model: 'grok-4.7', context: '256k', reasoning_effort: 'low', fast: 'false' }};
const opts = () => [
  {{ id: 'model', category: 'model', currentValue: cur.model, options: [{{ value: 'auto' }}, {{ value: 'grok-4.7' }}] }},
  {{ id: 'context', currentValue: cur.context, options: [{{ value: '256k' }}] }},
  {{ id: 'reasoning_effort', currentValue: cur.reasoning_effort, options: [{{ value: 'low' }}, {{ value: 'high' }}] }},
  {{ id: 'fast', currentValue: cur.fast, options: [{{ value: 'true' }}, {{ value: 'false' }}] }},
];
const send = (id, result) => process.stdout.write(JSON.stringify({{ jsonrpc: '2.0', id, result }}) + '\n');
rl.createInterface({{ input: process.stdin }}).on('line', (line) => {{
  const req = JSON.parse(line);
  if (req.method === 'initialize') {{
    parameterized = Boolean(req.params?.clientCapabilities?._meta?.parameterizedModelPicker);
    send(req.id, {{ protocolVersion: 1 }});
  }} else if (req.method === 'session/new') {{
    const sid = crypto.randomUUID();
    if (process.env.CURSOR_CONFIG_DIR) {{
      const dir = path.join(process.env.CURSOR_CONFIG_DIR, 'acp-sessions', sid);
      fs.mkdirSync(dir, {{ recursive: true }});
      fs.writeFileSync(path.join(dir, 'meta.json'), JSON.stringify({{ cwd: req.params.cwd }}));
    }}
    const result = parameterized
      ? {{ sessionId: sid, configOptions: opts() }}
      : {{ sessionId: sid, models: {{ availableModels: [{{ modelId: 'grok-4.7[context=256k,reasoning_effort=high,fast=true]', name: 'Grok 4.7' }}] }} }};
    send(req.id, result);
  }} else if (req.method === 'session/set_config_option') {{
    const {{ configId, value }} = req.params;
    if (wanted[configId] !== value) process.exit(25);
    cur[configId] = value;
    send(req.id, {{ configOptions: opts() }});
  }} else if (req.method === 'session/prompt') {{
    process.exit(99);
  }}
}});
"#
        );
        fs::write(&fake, script)?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;

        let path_env = mesh_execution::tool_search_path()
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_else(|| "/usr/bin:/bin".into());
        let mut cmd = ProcessCommand::new(std::env::current_exe()?);
        cmd.env_clear()
            .env("PATH", &path_env)
            .env("HOME", real.path())
            .env("MESH_CURSOR_SMOKE_HOME", smoke.path())
            .env("MESH_CURSOR_LIVE", "1")
            .env("MESH_REAL_CURSOR_BIN", &fake)
            .env("MESHAGENT_HOME", real.path().join("active-hub"))
            .env("CURSOR_API_KEY", "should-be-cleared");
        run_ignored_case(CASE, Duration::from_secs(45), &mut cmd).await?;

        let mut bogus = ProcessCommand::new(std::env::current_exe()?);
        assert!(
            run_ignored_case(
                "profile::missing_case_name",
                Duration::from_secs(10),
                &mut bogus
            )
            .await
            .is_err()
        );
        Ok(())
    }
}
