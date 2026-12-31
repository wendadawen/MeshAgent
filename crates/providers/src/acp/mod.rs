//! 标准 ACP（Agent Client Protocol）常驻会话引擎。
//!
//! Antigravity (`agy acp`) 等标准 ACP CLI 只需实现极薄的
//! `AcpAdapter` 即可复用非泛型常驻热进程、流式推流、图片输入、交互审批、打断与断线自愈。

pub(crate) mod conn;
pub(crate) mod elicitation;
mod elicitation_match;
mod inbound;
pub(crate) mod map;
mod model_sync;
pub(crate) mod models;
mod open_session;
mod parameters;
mod permission;
mod prompt;
mod question_flow;
pub(crate) mod session;
mod turn_drain;
mod turn_runner;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, ProviderInfo, ProviderKind};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

#[cfg(test)]
mod elicitation_tests;
#[cfg(test)]
mod fix2_tests;
#[cfg(test)]
mod inbound_tests;
#[cfg(test)]
mod regression_tests;
#[cfg(test)]
mod steer_race_tests;
#[cfg(test)]
mod upgrade_tests;

pub(crate) use models::AcpModel;

/// 各 ACP 厂商只需实现的极薄差异适配接口。
#[async_trait]
pub(crate) trait AcpAdapter: Send + Sync + 'static {
    /// 厂商标识。
    fn kind(&self) -> ProviderKind;
    /// 展示标签与协议名称（单一真源）。
    fn display_meta(&self) -> (&'static str, &'static str) {
        (self.kind().as_str(), "ACP")
    }
    /// 强制刷新前清空驱动私有冷却/节流缓存。
    async fn invalidate_probe_caches(&self) {}
    /// 仅清空额度探测缓存而不作废模型探测缓存或失败冷却。
    async fn invalidate_quota_caches(&self) {}
    /// 探测本机 CLI 可用状态、版本号与可选模型族列表，同时返回原始 ACP 模型清单供冷恢复回退缓存。
    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>);
    /// 探测本机官方额度快照（默认空快照，各 ACP 厂商按需覆盖）。
    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot::default()
    }
    /// 返回常驻 ACP 启动命令（可执行文件路径与参数）。
    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError>;
    /// 生成附加到 `session/new` / `session/load` / `session/resume` 的厂商扩展 `_meta`。
    fn session_meta(
        &self,
        _init_result: &Value,
        _mcp_servers: &[ExternalMcpServer],
    ) -> Option<Value> {
        None
    }
    /// 判断本次握手连接是否支持运行中直接追加 `session/prompt` 原生插话。
    fn supports_native_steer(&self, _init_result: &Value) -> bool {
        false
    }
}

/// 非泛型通用 ACP `SessionDriver`，统一托管原始模型缓存。
pub struct AcpDriver {
    adapter: Arc<dyn AcpAdapter>,
    raw_models: Arc<Mutex<Vec<AcpModel>>>,
    /// 单调递增探测代号：`invalidate_probe_caches` 与新 `probe` 均递增，防止旧探测覆盖新缓存。
    probe_epoch: Mutex<u64>,
}

impl AcpDriver {
    pub(crate) fn from_adapter(adapter: impl AcpAdapter) -> Self {
        Self {
            adapter: Arc::new(adapter),
            raw_models: Arc::new(Mutex::new(Vec::new())),
            probe_epoch: Mutex::new(0),
        }
    }
}

#[async_trait]
impl SessionDriver for AcpDriver {
    fn kind(&self) -> ProviderKind {
        self.adapter.kind()
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        self.adapter.display_meta()
    }

    async fn invalidate_probe_caches(&self) {
        {
            let mut epoch = self.probe_epoch.lock().await;
            *epoch = epoch.wrapping_add(1);
        }
        self.adapter.invalidate_probe_caches().await;
    }

    async fn invalidate_quota_caches(&self) {
        self.adapter.invalidate_quota_caches().await;
    }

    async fn probe(&self) -> ProviderInfo {
        let epoch = {
            let mut guard = self.probe_epoch.lock().await;
            *guard = guard.wrapping_add(1);
            *guard
        };
        let (info, raw) = self.adapter.probe().await;
        if !raw.is_empty() {
            let cur = self.probe_epoch.lock().await;
            if *cur == epoch {
                *self.raw_models.lock().await = raw;
            }
        }
        info
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.adapter.probe_quota().await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let _ = self.adapter.launch_command()?;
        let (handle, rx) = session::AcpSession::open(
            Arc::clone(&self.adapter),
            Arc::clone(&self.raw_models),
            spec,
        )?;
        Ok((Box::new(handle), rx))
    }
}

/// 带预发布标记的语义版本号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Semver {
    major: u32,
    minor: u32,
    patch: u32,
    prerelease: bool,
}

impl Semver {
    fn at_least(self, min: (u32, u32, u32)) -> bool {
        (self.major, self.minor, self.patch, !self.prerelease) >= (min.0, min.1, min.2, true)
    }
}

/// 解析 `X.Y.Z` 语义版本号（跳过名称内无关数字如 `antigravity2 1.4.0`、`(v2) 1.5.30`、
/// 忽略 2 段报错数字如 `Error 4.04`，并兼容连字符前缀 `agy-1.5.30`）。
pub(crate) fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let v = parse_semver_internal(raw)?;
    Some((v.major, v.minor, v.patch))
}

/// 判断版本字符串是否达到指定最低稳定版本（预发布版严格小于同号正式版，如 `1.5.0-alpha.1 < 1.5.0`）。
pub(crate) fn version_at_least(raw: Option<&str>, min: (u32, u32, u32)) -> bool {
    raw.and_then(parse_semver_internal)
        .is_some_and(|v| v.at_least(min))
}

fn parse_semver_internal(raw: &str) -> Option<Semver> {
    let mut prev_is_error_cue = false;
    for token in raw.trim().split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '/')
    }) {
        if token.is_empty() {
            continue;
        }
        let low = token.to_ascii_lowercase();
        if let Some(parsed) = parse_version_token(token)
            && !prev_is_error_cue
        {
            return Some(parsed);
        }
        prev_is_error_cue = matches!(
            low.as_str(),
            "error" | "err" | "code" | "status" | "http" | "tls" | "port" | "pid" | "exit"
        );
    }
    None
}

fn parse_version_token(token: &str) -> Option<Semver> {
    let stripped = token
        .strip_prefix("agy_acp_server_")
        .or_else(|| token.strip_prefix('v'))
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token);
    if let Some(v) = parse_core_semver(stripped) {
        return Some(v);
    }
    // 兼容 `agy-1.5.30`、`foo-bar-v1.5.30` 等连字符前缀，同时绝不把 `1.5.0-alpha.1` 的预发布后缀误拆为新版本。
    let mut rest = token;
    while let Some((_, tail)) = rest.split_once('-') {
        let cand = tail
            .strip_prefix('v')
            .or_else(|| tail.strip_prefix('V'))
            .unwrap_or(tail);
        if let Some(v) = parse_core_semver(cand) {
            return Some(v);
        }
        rest = tail;
    }
    None
}

fn parse_core_semver(candidate: &str) -> Option<Semver> {
    if !candidate.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    let (core, has_prerelease) = split_build_and_prerelease(candidate);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    // 严格要求完整 X.Y.Z 三段数字，防止 `Error 4.04` / `HTTP/1.1` / `TLS 1.3` 等两段数字误判。
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Semver {
        major,
        minor,
        patch,
        prerelease: has_prerelease,
    })
}

fn split_build_and_prerelease(candidate: &str) -> (&str, bool) {
    let no_build = candidate
        .split_once('+')
        .map_or(candidate, |(head, _)| head);
    match no_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, true),
        Some((core, _)) => (core, false),
        None => (no_build, false),
    }
}
