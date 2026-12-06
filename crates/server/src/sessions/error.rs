//! 会话层业务错误。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("会话不存在: {0}")]
    NotFound(String),
    #[error("会话已归档")]
    Archived,
    #[error("会话正忙")]
    Busy,
    #[error("当前没有正在执行的轮次")]
    Idle,
    #[error("目录不存在: {0}")]
    PathNotFound(String),
    #[error("厂商驱动不可用: {0}")]
    Provider(String),
    #[error("网络出口或代理防护拦截: {0}")]
    EgressBlocked(String),
    #[error("存储读写失败: {0}")]
    Storage(String),
    #[error("参数无效: {0}")]
    InvalidInput(String),
}
