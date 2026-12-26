//! Claude Code 轻量零发帖探针：单次启动共享总 deadline 执行 `initialize` 与可选 `get_usage(skipBehaviors=true)`。
//! 绝不向 Anthropic 发 LLM 请求，绝不触碰系统钥匙串，不维持跨探测的私有 TTL 模型/额度缓存（统一收口至 `ProviderRegistry`）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use mesh_protocol::{ModelInfo, QuotaBucket};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::claude::control::build_control_request;
use crate::claude::dynamic::{
    InitAccount, extract_init_account, extract_init_version, has_managed_mcp_config,
    is_official_claude_1m_family, parse_initialize_models_with_1m_map,
};
use crate::claude::usage::parse_get_usage_response;
use crate::json_util::str_field;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::ProviderError;

const INIT_STEP_CAP: Duration = Duration::from_secs(8);
const USAGE_STEP_CAP: Duration = Duration::from_secs(3);

/// 单次轻量探测的即时结果快照（仅交由当次调用方消费，不缓存陈旧 `usage_buckets` 回灌实时流）。
#[derive(Debug, Clone)]
pub(super) struct ProbeSnapshot {
    pub version: Option<String>,
    pub models: Vec<ModelInfo>,
    pub suffix_1m_map: HashMap<String, bool>,
    pub account: Option<InitAccount>,
    pub usage_buckets: Vec<QuotaBucket>,
    pub overage_name: Option<String>,
    pub usage_ok: bool,
    /// `get_usage` 明确返回 `rate_limits_available: false`（如纯 API Key 账号），不视为瞬态失败。
    pub usage_confirmed_unavailable: bool,
}

/// 归属于 `ClaudeDriver` 实例的账号切换与 `[1m]` 变体能力跟踪器。
#[derive(Default)]
pub(super) struct ClaudeInitCache {
    last_account_key: Mutex<Option<String>>,
    suffix_1m_support: Mutex<HashMap<String, bool>>,
}

impl ClaudeInitCache {
    /// 记录最新探测或会话握手返回的账号标识；检测到账号切换或退出为 `None` 时返回 `true`。
    pub(super) fn record_account(&self, account: Option<&InitAccount>) -> bool {
        let next_key = account.and_then(InitAccount::identity_key);
        let Ok(mut guard) = self.last_account_key.lock() else {
            return false;
        };
        let switched = match (&*guard, &next_key) {
            (Some(prev), Some(next)) => prev != next,
            (Some(_), None) => true,
            (None, _) => false,
        };
        *guard = next_key;
        if switched && let Ok(mut map) = self.suffix_1m_support.lock() {
            // 账号切换时清空旧账号的 `[1m]` 映射，避免污染新账号（V50-988）。
            map.clear();
        }
        switched
    }

    /// 记录 `initialize` 探测到的各模型 `[1m]` 线协议后缀支持表（空结果也覆盖旧缓存，V50-988）。
    pub(super) fn record_model_1m_map(&self, map: HashMap<String, bool>) {
        if let Ok(mut guard) = self.suffix_1m_support.lock() {
            *guard = map;
        }
    }

    /// 判断 `base_id` 是否允许改写 `[1m]` 线协议后缀（以 `initialize` 实探为准，未探测时仅放行官方 Sonnet/Opus 族）。
    pub(super) fn supports_1m_suffix(&self, base_id: &str) -> bool {
        let lower = base_id.trim().to_ascii_lowercase();
        if let Ok(guard) = self.suffix_1m_support.lock()
            && let Some(&allowed) = guard.get(&lower)
        {
            return allowed;
        }
        is_official_claude_1m_family(&lower)
    }

    /// 在真实会话 `spawn_and_init` 成功握手后更新账号与模型 `[1m]` 能力。
    pub(super) fn record_session_init(&self, init: &Value) -> bool {
        let account = extract_init_account(init);
        let switched = self.record_account(account.as_ref());
        let (_, map) = parse_initialize_models_with_1m_map(init);
        self.record_model_1m_map(map);
        switched
    }

    /// 明确登出时清空账号与模型能力记录。
    pub(super) fn clear(&self) {
        if let Ok(mut key) = self.last_account_key.lock() {
            *key = None;
        }
        if let Ok(mut map) = self.suffix_1m_support.lock() {
            map.clear();
        }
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
        r#"{"mcpServers":{}}"#.to_string(),
    ];
    // 存在企业受管 `managed-mcp.json` 时，Claude Code 会拒绝 `--strict-mcp-config` 并在 init 前退出。
    if !managed_mcp_exists {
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
    deadline: tokio::time::Instant,
) -> Result<Value, ProviderError> {
    let req_id = Uuid::new_v4().to_string();
    let frame = build_control_request(&req_id, request);
    channel.send(&frame).await?;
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

/// 探针子进程取消护栏：外层取消丢弃 Future 时仍触发后台回收，不泄漏临时 CLI 进程。
struct ProbeGuard(Option<NdjsonChannel>);

impl ProbeGuard {
    async fn shutdown(mut self) {
        if let Some(ch) = self.0.take() {
            ch.shutdown().await;
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if let Some(ch) = self.0.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { ch.shutdown().await });
            } else {
                ch.abort_sync();
            }
        }
    }
}

/// 启动一次性轻量 `stream-json` 子进程，在单一总 `timeout` 内执行 `initialize` 与可选 `get_usage(skipBehaviors=true)`。
pub(super) async fn run_lightweight_probe(
    bin: &Path,
    timeout: Duration,
) -> Result<ProbeSnapshot, ProviderError> {
    let args = build_probe_args(has_managed_mcp_config());
    let env = build_probe_env();
    // 统一在系统临时目录启动探针，避免误加载宿主当前目录的 `.claude/` 项目配置。
    let cwd = std::env::temp_dir();
    let total_deadline = tokio::time::Instant::now() + timeout;
    let (channel, mut rx) = NdjsonChannel::spawn(bin, &args, &cwd, &env)?;
    let guard = ProbeGuard(Some(channel));
    let Some(ch) = guard.0.as_ref() else {
        return Err(ProviderError::Process("Claude 探针通道初始化失败".into()));
    };

    let init_deadline = total_deadline.min(tokio::time::Instant::now() + INIT_STEP_CAP);
    let init = match send_probe_request(
        ch,
        &mut rx,
        json!({ "subtype": "initialize" }),
        init_deadline,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            guard.shutdown().await;
            return Err(err);
        }
    };

    let version = extract_init_version(&init);
    let (models, suffix_1m_map) = parse_initialize_models_with_1m_map(&init);
    let account = extract_init_account(&init);

    // 共享同一总 deadline，单独短超时拉取官方限额；`skipBehaviors: true` 防止扫描数 GB 本地记录卡死。
    let remaining = total_deadline.saturating_duration_since(tokio::time::Instant::now());
    let usage_res = if !remaining.is_zero() {
        let usage_deadline = tokio::time::Instant::now() + remaining.min(USAGE_STEP_CAP);
        send_probe_request(
            ch,
            &mut rx,
            json!({ "subtype": "get_usage", "skipBehaviors": true }),
            usage_deadline,
        )
        .await
    } else {
        Err(ProviderError::Process("Claude 探针剩余时间不足".into()))
    };
    guard.shutdown().await;

    let (usage_buckets, overage_name, usage_ok, usage_confirmed_unavailable) = match usage_res {
        Ok(resp) => {
            if crate::claude::usage::is_rate_limits_unavailable(&resp) {
                (Vec::new(), None, false, true)
            } else {
                let (buckets, overage) = parse_get_usage_response(&resp);
                let now_ms = crate::quota::now_epoch_ms();
                let active: Vec<QuotaBucket> = buckets
                    .into_iter()
                    .filter(|b| b.resets_at.is_none_or(|ts| ts > now_ms))
                    .collect();
                let ok = !active.is_empty();
                (active, overage, ok, false)
            }
        }
        Err(_) => (Vec::new(), None, false, false),
    };

    Ok(ProbeSnapshot {
        version,
        models,
        suffix_1m_map,
        account,
        usage_buckets,
        overage_name,
        usage_ok,
        usage_confirmed_unavailable,
    })
}
