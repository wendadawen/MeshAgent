//! OpenAI Codex CLI 驱动适配：基于常驻 `codex app-server --stdio` 双向 JSON-RPC。

mod conn;
mod elicitation;
mod error_map;
mod inbound;
mod launch;
mod map;
mod quota;
mod routing;
mod session;
mod stream;
mod tools;
mod turn;
mod usage;

#[cfg(test)]
#[path = "fix2_tests.rs"]
mod fix2_tests;
#[cfg(test)]
#[path = "protocol_extra_tests.rs"]
mod protocol_extra_tests;
#[cfg(test)]
#[path = "protocol_tests.rs"]
mod protocol_tests;
#[cfg(test)]
#[path = "regression_tests.rs"]
mod regression_tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use serde_json::json;
use tokio::sync::mpsc;

use crate::codex::quota::CodexQuotaCache;
use crate::process::{find_binary, probe_cli_version};
use crate::session_kit::{available_provider_info, unavailable_provider_info};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_MODEL_LIST_PAGES: usize = 10;
const CANDIDATES: &[&str] = &["codex"];

/// Codex 厂商驱动。
#[derive(Default)]
pub struct CodexDriver {
    quota_cache: Arc<CodexQuotaCache>,
}

impl CodexDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

const CODEX_LABEL: &str = "Codex CLI";
const CODEX_PROTOCOL: &str = "JSON-RPC";

#[async_trait]
impl SessionDriver for CodexDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        (CODEX_LABEL, CODEX_PROTOCOL)
    }

    async fn probe(&self) -> ProviderInfo {
        probe_codex_cli().await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_codex_quota(&self.quota_cache).await
    }

    async fn invalidate_probe_caches(&self) {
        self.quota_cache.invalidate_ttl();
    }

    async fn invalidate_quota_caches(&self) {
        self.quota_cache.invalidate_ttl();
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let bin = find_codex_bin()?;
        let (handle, rx) = session::CodexSession::open(bin, spec, Arc::clone(&self.quota_cache))?;
        Ok((Box::new(handle), rx))
    }
}

fn find_codex_bin() -> Result<PathBuf, ProviderError> {
    find_binary(Some("MESHAGENT_CODEX_BIN"), CANDIDATES)
        .ok_or_else(|| ProviderError::Unavailable("未找到 Codex CLI (`codex`)".into()))
}

/// 统一构造 Codex `initialize` 握手参数，版本来自根 `Cargo.toml` 单一真源。
pub(super) fn codex_init_params() -> serde_json::Value {
    json!({
        "clientInfo": { "name": "meshagent", "version": env!("MESHAGENT_BUILD_VERSION") },
        "capabilities": {}
    })
}

/// 统一执行一次短命 `codex app-server --stdio` 握手与查询（供模型探测与官方额度探测共用）。
pub(super) async fn with_probe_rpc<T>(
    bin: &Path,
    timeout: Duration,
    f: impl AsyncFnOnce(&JsonRpcClient) -> T,
) -> Option<T> {
    let cwd = std::env::temp_dir();
    let args = ["app-server".to_string(), "--stdio".to_string()];
    JsonRpcClient::probe(bin, &args, &cwd, timeout, async |rpc| {
        rpc.call("initialize", codex_init_params(), Some(timeout))
            .await
            .ok()?;
        let _ = rpc.notify("initialized", json!({})).await;
        Some(f(rpc).await)
    })
    .await
}

async fn probe_codex_cli() -> ProviderInfo {
    let Ok(bin) = find_codex_bin() else {
        return unavailable_provider_info(ProviderKind::Codex, CODEX_LABEL, CODEX_PROTOCOL);
    };
    let (version, models) = tokio::join!(
        probe_cli_version(&bin, PROBE_TIMEOUT),
        probe_codex_models(&bin),
    );
    let default_model = models.first().map(|m| m.id.clone());
    available_provider_info(
        ProviderKind::Codex,
        (CODEX_LABEL, CODEX_PROTOCOL),
        version,
        default_model,
        models,
        true,
        true,
    )
}

async fn probe_codex_models(bin: &Path) -> Vec<ModelInfo> {
    with_probe_rpc(bin, PROBE_TIMEOUT, async |rpc| {
        fetch_all_codex_models(rpc, PROBE_TIMEOUT).await
    })
    .await
    .unwrap_or_default()
}

/// 按 `nextCursor` 循环翻页拉齐 Codex 模型目录（上限 10 页，遇重复游标即中止防死循环）。
pub(super) async fn fetch_all_codex_models(
    rpc: &JsonRpcClient,
    timeout: Duration,
) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut visited_cursors: HashSet<String> = HashSet::new();
    let mut cursor: Option<String> = None;

    for _ in 0..MAX_MODEL_LIST_PAGES {
        let params = match cursor.as_deref() {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let Ok(res) = rpc.call("model/list", params, Some(timeout)).await else {
            // 翻页中途失败须放弃残缺结果，交由上层注册表保旧标 stale 而不覆盖健康全量缓存。
            return Vec::new();
        };
        for model in map::parse_model_list(&res) {
            if seen_ids.insert(model.id.clone()) {
                models.push(model);
            }
        }
        let next = res
            .get("nextCursor")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        match next {
            Some(c) if visited_cursors.insert(c.clone()) => cursor = Some(c),
            _ => break,
        }
    }
    models
}

/// 单条命令累计输出上限（UTF-8 字节）。
pub(crate) const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
/// 同时跟踪的未完成命令条目上限，对齐 Claude `MAX_PENDING_EDITS` 防并发工具过早丢输出（V50-991）。
const MAX_TRACKED_ITEMS: usize = 512;

/// 维护单轮内各命令的增量输出缓冲，随完成/重置及时释放。
#[derive(Default)]
pub(crate) struct CommandOutputBuffer {
    entries: HashMap<String, String>,
}

impl CommandOutputBuffer {
    /// 追加一条命令增量；超出字节上限时按 UTF-8 字符边界安全截断并停止继续扩容。
    pub(crate) fn append(&mut self, item_id: &str, delta: &str) {
        if item_id.is_empty() || delta.is_empty() {
            return;
        }
        if !self.entries.contains_key(item_id) && self.entries.len() >= MAX_TRACKED_ITEMS {
            return;
        }
        let buf = self.entries.entry(item_id.to_owned()).or_default();
        if buf.len() >= MAX_COMMAND_OUTPUT_BYTES {
            return;
        }
        let remain = MAX_COMMAND_OUTPUT_BYTES - buf.len();
        if delta.len() <= remain {
            buf.push_str(delta);
        } else {
            let cut = floor_char_boundary(delta, remain);
            if cut > 0 {
                buf.push_str(&delta[..cut]);
            }
        }
    }

    /// 取出并移除指定命令的累计输出。
    pub(crate) fn take(&mut self, item_id: &str) -> Option<String> {
        let output = self.entries.remove(item_id)?;
        (!output.trim().is_empty()).then_some(output)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 向下对齐至合法 UTF-8 字符边界，避免多字节字符切片 panic。
fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod version_tests {
    use super::{CommandOutputBuffer, codex_init_params};
    use std::path::Path;

    #[test]
    fn v50_991_tracks_more_than_64_concurrent_items() {
        let mut buf = CommandOutputBuffer::default();
        for i in 0..80 {
            buf.append(&format!("cmd-{i}"), &format!("out-{i}"));
        }
        assert_eq!(buf.take("cmd-79").as_deref(), Some("out-79"));
        assert_eq!(buf.take("cmd-0").as_deref(), Some("out-0"));
    }

    #[test]
    fn codex_client_info_uses_workspace_release_version() {
        let built = env!("MESHAGENT_BUILD_VERSION");
        assert_ne!(built, "0.1.0", "Codex 握手版本不得回退为内部占位 0.1.0");
        assert_eq!(
            codex_init_params()["clientInfo"]["version"].as_str(),
            Some(built)
        );
        let root_cargo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let manifest = std::fs::read_to_string(&root_cargo).expect("read root Cargo.toml");
        let mut in_meta = false;
        let expected = manifest.lines().find_map(|raw| {
            let line = raw.trim();
            if line.starts_with('[') {
                in_meta = line.split('#').next().unwrap_or(line).trim()
                    == "[workspace.metadata.meshagent]";
                return None;
            }
            if !in_meta {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            (k.trim() == "version").then(|| {
                v.split('#')
                    .next()
                    .unwrap_or(v)
                    .trim()
                    .trim_matches(['"', '\''])
                    .to_owned()
            })
        });
        assert_eq!(expected.as_deref(), Some(built));
    }
}
