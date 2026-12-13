//! 统一会话引擎层：单会话、多轮排队插话、审批与提问、状态落盘与实时广播。

mod archive;
mod collab;
mod engine;
mod error;
mod handoff;
mod handoff_render;
mod live;
pub mod manager;
mod orchestration;
mod processes;
mod prompt;
mod pump;
mod pump_decisions;
mod records;
mod telemetry;
mod turn;

pub use collab::{CollabTurnOutput, PendingCollabTurn};
pub use engine::{ExtraMcpProvider, ToolAutoApproveChecker};
pub use error::SessionError;
pub use handoff::SwitchAgentParams;
pub use manager::{DEFAULT_IDLE_MINUTES, SessionDetail, SessionManager};
pub use orchestration::CreateChildParams;
pub use records::CreateParams as CreateSessionParams;
