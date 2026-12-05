//! 单会话管理核心：仅依赖 `storage::Store` 与 `providers::ProviderRegistry` 抽象接口。

mod engine;
mod live;
pub mod manager;
mod pump;
mod records;
pub mod terminal_sync;
mod turn;

pub use manager::{SessionDetail, SessionError, SessionManager};
