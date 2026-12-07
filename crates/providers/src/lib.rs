//! Agent 厂商驱动与运行环境隔离层。
//!
//! 内部四层清晰分离（单向无环）：
//! - `process`：OS 子进程探测、敏感环境清理与回收；
//! - `stdio`：双向 NDJSON 与 JSON-RPC 2.0 通道；
//! - `acp`：标准 ACP 常驻会话引擎（Cursor / Antigravity 共用）；
//! - `cursor` / `agy` / `codex` / `claude` / `mock`：各厂商薄适配实现。
//!
//! 上层仅依赖 `traits.rs` 中的冻结抽象接口。

pub mod accounts;
pub(crate) mod acp;
pub mod agy;
pub mod auto_compact;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod egress;
pub mod mock;
pub(crate) mod process;
pub mod registry;
pub(crate) mod stdio;
pub mod traits;

pub use accounts::{
    DefaultAccountProvider, build_account_env, check_account_logged_in, default_account_id,
    is_default_account_id, proxy_env_vars,
};
pub use agy::AgyDriver;
pub use auto_compact::normalize_auto_compact;
pub use claude::ClaudeDriver;
pub use codex::CodexDriver;
pub use cursor::CursorDriver;
pub use egress::{LocalEgressResolver, ProbeTarget};
pub use mock::MockDriver;
pub use registry::ProviderRegistry;
pub use traits::{
    AccountProvider, CliInstaller, CliProbe, DriverEvent, DriverProcessStatus, DriverSession,
    EgressPolicy, EgressResolver, ProviderError, QuotaSnapshot, ResolvedProxy, SessionDriver,
    SessionLaunchSpec, TurnInput,
};
