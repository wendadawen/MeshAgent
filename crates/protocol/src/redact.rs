//! 协议层含密模型与中继地址的零依赖 `fmt::Debug` 脱敏实现。

use std::fmt;

use crate::model::{ExternalMcpServer, HubSettings};

/// 零外部依赖脱敏 URL 供 `Debug` 输出：
/// - 遮蔽 authority 中 `@` 前的 userinfo 为 `[REDACTED]@`；
/// - 将 `?` 后的查询串与 `#` 后的片段分别替换为 `?[REDACTED]` / `#[REDACTED]`。
pub(crate) fn redact_url_for_debug(raw: &str) -> String {
    let (before_hash, has_hash) = match raw.split_once('#') {
        Some((head, _)) => (head, true),
        None => (raw, false),
    };
    let (base, has_query) = match before_hash.split_once('?') {
        Some((head, _)) => (head, true),
        None => (before_hash, false),
    };
    let (prefix, rest) = match base.find("://") {
        Some(idx) => (&base[..idx + 3], &base[idx + 3..]),
        None => ("", base),
    };
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(auth_end);

    let mut out = String::with_capacity(raw.len() + 24);
    out.push_str(prefix);
    if let Some((_, host_port)) = authority.rsplit_once('@') {
        out.push_str("[REDACTED]@");
        out.push_str(host_port);
    } else {
        out.push_str(authority);
    }
    out.push_str(path);
    if has_query {
        out.push_str("?[REDACTED]");
    }
    if has_hash {
        out.push_str("#[REDACTED]");
    }
    out
}

impl fmt::Debug for HubSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let relay_url = self.relay_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("HubSettings")
            .field("name", &self.name)
            .field("idle_minutes", &self.idle_minutes)
            .field("delegated_models", &self.delegated_models)
            .field("relay_url", &relay_url)
            .field("auto_compact", &self.auto_compact)
            .field("browser_mcp_enabled", &self.browser_mcp_enabled)
            .field("model_prefs", &self.model_prefs)
            .finish()
    }
}

struct RedactedEnv<'a>(&'a [(String, String)]);

impl fmt::Debug for RedactedEnv<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(k, _)| (k.as_str(), "[REDACTED]")))
            .finish()
    }
}

impl fmt::Debug for ExternalMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalMcpServer")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &RedactedEnv(&self.env))
            .finish()
    }
}
