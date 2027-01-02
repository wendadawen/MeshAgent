//! Agent 厂商驱动与标准会话执行层。
//!
//! 内部四层清晰分离（单向无环）：
//! - `process` / `quota` / `question` / `session_kit`：OS 子进程探测、环境整理与公共会话原语；
//! - `stdio`：双向 NDJSON 与 JSON-RPC 2.0 通道；
//! - `acp`：标准 ACP 常驻会话引擎（Antigravity 等标准 ACP CLI 共用）；
//! - `agy` / `codex` / `claude` / `mock`：各厂商薄适配实现。
//!
//! 上层仅依赖根部重导出接口与 `auto_compact`。

pub(crate) mod acp;
mod agy;
pub mod auto_compact;
mod claude;
mod codex;
pub(crate) mod conn_slot;
pub(crate) mod diff_util;
mod json_util;
pub(crate) mod line_diff;
mod line_diff_myers;
mod mock;
pub(crate) mod process;
pub(crate) mod question;
pub(crate) mod quota;
#[cfg(test)]
mod real_smoke;
pub(crate) mod redact;
mod registry;
mod registry_cache;
mod registry_probe;
pub(crate) mod session_kit;
pub(crate) mod stdio;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) mod traits;
mod transient;

pub use agy::AgyDriver;
pub use auto_compact::{
    auto_compact_spec, auto_compact_threshold, normalize_auto_compact, resolve_launch_auto_compact,
};
pub use claude::ClaudeDriver;
pub use codex::CodexDriver;
pub use mock::MockDriver;
pub use question::question_summary;
pub use registry::ProviderRegistry;
pub use traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, ProviderQuotaSnapshot,
    SessionDriver, SessionLaunchSpec, TurnInput,
};
pub use transient::{Transient, transient_failure};
