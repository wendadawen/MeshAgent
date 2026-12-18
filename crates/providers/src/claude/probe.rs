//! Claude Code 轻量零发帖探针：单次启动同时走 `initialize` 与可选 `get_usage(skipBehaviors=true)`。
//! 绝不向 Anthropic 发 LLM 请求，绝不触碰系统钥匙串，失败时平滑降级到静态模型列表与既有被动额度缓存。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mesh_protocol::{ModelInfo, QuotaBucket};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::claude::control::build_control_request;
use crate::claude::dynamic::{
    InitAccount, extract_init_account, extract_init_version, has_managed_mcp_config,
    parse_initialize_models, should_use_strict_mcp_config,
};
use crate::claude::usage::parse_get_usage_response;
use crate::json_util::str_field;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::ProviderError;

const CACHE_TTL: Duration = Duration::from_secs(300);
const USAGE_TIMEOUT: Duration = Duration::from_secs(4);

/// 单次轻量探测的结果快照。
#[derive(Debug, Clone)]
pub(super) struct ProbeSnapshot {
    pub bin: PathBuf,
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub account: Option<InitAccount>,
    pub usage_buckets: Vec<QuotaBucket>,
    pub overage_name: Option<String>,
    pub usage_ok: bool,
    pub checked_at: Instant,
}

/// 归属于 `ClaudeDriver` 实例的 `initialize` 能力与额度探测缓存。
#[derive(Default)]
pub(super) struct ClaudeInitCache {
    cached: Mutex<Option<ProbeSnapshot>>,
    last_account_key: Mutex<Option<String>>,
}

impl ClaudeInitCache {
    /// 读取仍在有效期内的缓存（`require_usage` 为 true 时仅当上次 `get_usage` 成功才命中）。
    pub(super) fn get(&self, bin: &Path, require_usage: bool) -> Option<ProbeSnapshot> {
        let guard = self.cached.lock().ok()?;
        let snap = guard.as_ref()?;
        if snap.bin != bin || snap.checked_at.elapsed() >= CACHE_TTL {
            return None;
        }
        if require_usage && !snap.usage_ok {
            return None;
        }
        Some(snap.clone())
    }

    /// 写入新探测快照；若检测到账号切换返回 `true`（调用方据此清理旧额度缓存）。
    pub(super) fn store(&self, snap: ProbeSnapshot) -> bool {
        let switched = self.update_account(snap.account.as_ref());
        if let Ok(mut guard) = self.cached.lock() {
            *guard = Some(snap);
        }
        switched
    }

    /// 在真实会话 `spawn_and_init` 成功握手后增量更新模型与账号缓存，无需额外再起探针进程。
    pub(super) fn record_session_init(&self, bin: &Path, init: &Value) -> bool {
        let models = parse_initialize_models(init);
        let account = extract_init_account(init);
        let version = extract_init_version(init);
        let switched = self.update_account(account.as_ref());
        if models.is_empty() && version.is_none() {
            return switched;
        }
        if let Ok(mut guard) = self.cached.lock() {
            let preserve_usage = !switched
                && guard
                    .as_ref()
                    .is_some_and(|prev| prev.bin == bin && prev.usage_ok);
            let (usage_buckets, overage_name, usage_ok) = if preserve_usage {
                guard
                    .as_ref()
                    .map(|p| (p.usage_buckets.clone(), p.overage_name.clone(), true))
                    .unwrap_or_default()
            } else {
                (Vec::new(), None, false)
            };
            *guard = Some(ProbeSnapshot {
                bin: bin.to_path_buf(),
                version: version.or_else(|| guard.as_ref().and_then(|p| p.version.clone())),
                models: if models.is_empty() {
                    guard.as_ref().map(|p| p.models.clone()).unwrap_or_default()
                } else {
                    models
                },
                account: account.or_else(|| guard.as_ref().and_then(|p| p.account.clone())),
                usage_buckets,
                overage_name,
                usage_ok,
                checked_at: Instant::now(),
            });
        }
        switched
    }

    /// 明确登出时清空缓存。
    pub(super) fn clear(&self) {
        if let Ok(mut guard) = self.cached.lock() {
            *guard = None;
        }
        if let Ok(mut key) = self.last_account_key.lock() {
            *key = None;
        }
    }

    fn update_account(&self, account: Option<&InitAccount>) -> bool {
        let Some(next_key) = account.and_then(InitAccount::identity_key) else {
            return false;
        };
        let Ok(mut guard) = self.last_account_key.lock() else {
            return false;
        };
        let switched = guard.as_deref().is_some_and(|prev| prev != next_key);
        *guard = Some(next_key);
        switched
    }
}

/// 构造轻量探针 CLI 参数：禁用持久化、hook 与本地 MCP，并尊重企业 `managed-mcp.json`。
pub(super) fn build_probe_args(managed_mcp_exists: bool) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format=stream-json".to_string(),
        "--output-format=stream-json".to_string(),
        "--verbose".to_string(),
        "--no-session-persistence".to_string(),
        "--settings".to_string(),
        r#"{"disableAllHooks":true}"#.to_string(),
        "--mcp-config".to_string(),
        "{}".to_string(),
    ];
    if should_use_strict_mcp_config(managed_mcp_exists) {
        args.push("--strict-mcp-config".to_string());
    }
    args
}

/// 构造轻量探针隔离环境变量：关闭 claude.ai MCP 与 IDE 自动连接。
pub(super) fn build_probe_env() -> Vec<(String, String)> {
    vec![
        ("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into()),
        ("CLAUDE_CODE_AUTO_CONNECT_IDE".into(), "0".into()),
        ("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".into(), "1".into()),
    ]
}

async fn send_probe_request(
    channel: &NdjsonChannel,
    rx: &mut mpsc::Receiver<Value>,
    request: Value,
    timeout: Duration,
) -> Result<Value, ProviderError> {
    let req_id = Uuid::new_v4().to_string();
    let frame = build_control_request(&req_id, request);
    channel.send(&frame).await?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let msg = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .map_err(|_| ProviderError::Process("Claude 探针控制回包超时".into()))?
            .ok_or_else(|| ProviderError::Process("Claude 探针通道提前关闭".into()))?;
        if str_field(&msg, "type") != Some("control_response") {
            continue;
        }
        let Some(resp) = msg.get("response") else {
            continue;
        };
        let msg_id = resp
            .get("request_id")
            .or_else(|| msg.get("request_id"))
            .and_then(Value::as_str);
        if msg_id != Some(req_id.as_str()) {
            continue;
        }
        if str_field(resp, "subtype") == Some("error") {
            let detail = str_field(resp, "error").unwrap_or("Claude 探针控制请求被拒绝");
            return Err(ProviderError::Process(detail.to_owned()));
        }
        return Ok(resp.clone());
    }
}

/// 启动一次性轻量 `stream-json` 子进程执行 `initialize` 与可选 `get_usage(skipBehaviors=true)`。
pub(super) async fn run_lightweight_probe(
    bin: &Path,
    timeout: Duration,
) -> Result<ProbeSnapshot, ProviderError> {
    let args = build_probe_args(has_managed_mcp_config());
    let env = build_probe_env();
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    let (channel, mut rx) = NdjsonChannel::spawn(bin, &args, &cwd, &env)?;

    let init_res = send_probe_request(
        &channel,
        &mut rx,
        json!({ "subtype": "initialize" }),
        timeout,
    )
    .await;
    let init = match init_res {
        Ok(resp) => resp,
        Err(err) => {
            channel.shutdown().await;
            return Err(err);
        }
    };

    let version = extract_init_version(&init);
    let models = parse_initialize_models(&init);
    let account = extract_init_account(&init);

    // 单独短超时拉取官方限额，`skipBehaviors: true` 防止扫描数 GB 本地记录卡死；旧版 CLI 失败时静默降级。
    let usage_res = send_probe_request(
        &channel,
        &mut rx,
        json!({ "subtype": "get_usage", "skipBehaviors": true }),
        USAGE_TIMEOUT.min(timeout),
    )
    .await;
    channel.shutdown().await;

    let (usage_buckets, overage_name, usage_ok) = match usage_res {
        Ok(resp) => {
            let (buckets, overage) = parse_get_usage_response(&resp);
            let ok = !buckets.is_empty();
            (buckets, overage, ok)
        }
        Err(_) => (Vec::new(), None, false),
    };

    Ok(ProbeSnapshot {
        bin: bin.to_path_buf(),
        version,
        models,
        account,
        usage_buckets,
        overage_name,
        usage_ok,
        checked_at: Instant::now(),
    })
}
