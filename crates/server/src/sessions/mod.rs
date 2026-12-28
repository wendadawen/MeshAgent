//! 统一会话引擎层：单会话、多轮排队插话、审批与提问、状态落盘与实时广播。

mod archive;
mod collab;
mod continuity;
mod engine;
mod error;
mod handoff;
mod live;
mod manager;
mod orchestration;
mod processes;
mod prompt;
mod pump;
mod queue_state;
mod records;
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
pub(crate) mod test_support;

pub use collab::{
    CollabTurnOutput, DELEGATED_MODELS_KEY, PendingCollabQuestion, PendingCollabTurn,
    clean_delegated_models, clean_model_ids,
};
pub use engine::{ExtraMcpProvider, IdleExemptProvider, ToolAutoApproveChecker};
pub use error::SessionError;
pub use manager::{DEFAULT_IDLE_MINUTES, SessionDetail, SessionManager, SwitchAgentParams};
pub use orchestration::CreateChildParams;
pub use prompt::{BROWSER_MCP_NAME, TEAM_MCP_NAME};
pub use records::{
    CreateParams as CreateSessionParams, MAX_SESSION_TITLE_CHARS, normalize_model_options,
    reject_system_dir,
};
