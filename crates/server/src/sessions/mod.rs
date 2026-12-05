//! 统一会话引擎层：单会话、多轮排队插话、审批与提问、状态落盘与实时广播。

mod engine;
mod live;
pub mod manager;
mod pump;
mod records;
mod turn;

pub use manager::{DEFAULT_IDLE_MINUTES, SessionDetail, SessionError, SessionManager};
