//! 统一会话引擎层：单会话、多轮排队插话、审批与提问、状态落盘与实时广播。

mod archive;
mod collab;
mod continuity;
mod engine;
mod handoff;
mod live;
mod manager;
mod orchestration;
mod processes;
mod prompt;
mod pump;
mod queue_state;
mod records;
mod resume;
mod telemetry;
mod turn;

#[cfg(test)]
mod fix2_tests;
#[cfg(test)]
mod flow_recovery_tests;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod rest_fixes_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
pub(crate) mod test_support;

pub use collab::{
    CollabTurnOutput, DELEGATED_MODELS_KEY, PendingCollabQuestion, PendingCollabTurn,
    QuestionDelivery, clean_delegated_models, clean_model_ids,
};
pub use engine::{ExtraMcpProvider, IdleExemptProvider, ToolAutoApproveChecker};
pub(crate) use manager::MAX_MESSAGE_IMAGES_BASE64_BYTES;
#[cfg(test)]
pub(crate) use manager::validate_message_images;
pub use manager::{DEFAULT_IDLE_MINUTES, SessionDetail, SessionManager, SwitchAgentParams};
pub use orchestration::CreateChildParams;
pub use prompt::{BROWSER_MCP_NAME, TEAM_MCP_NAME};
pub(crate) use queue_state::MAX_MESSAGE_TEXT_BYTES;
pub(crate) use records::is_unsafe_display_char;
pub use records::{
    CreateParams as CreateSessionParams, MAX_SESSION_TITLE_CHARS, normalize_model_options,
    reject_system_dir,
};

/// 会话层业务错误。
#[derive(Debug, thiserror::Error)]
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
    #[error("存储读写失败: {0}")]
    Storage(String),
    #[error("参数无效: {0}")]
    InvalidInput(String),
}
