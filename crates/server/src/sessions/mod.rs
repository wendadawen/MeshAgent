//! 单会话管理核心：仅依赖 `storage::Store` 与 `providers::ProviderRegistry` 抽象接口。

pub mod manager;
pub mod terminal_sync;

pub use manager::{SessionError, SessionManager};
