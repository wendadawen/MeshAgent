//! MeshAgent 唯一纯数据契约包。
//!
//! 职责：
//! - 定义前后端与服务端/客户端共用的领域模型、RPC 指令、带序号事件流、帧格式与配对码；
//! - 作为零内部依赖的单一真相源，自动导出 TypeScript 类型到 `clients/ui/src/protocol/generated/`。

pub mod command;
pub mod event;
pub mod model;
pub mod pairing;
pub mod wire;

pub use command::{Command, ErrorPayload, Reply, RpcResult};
pub use event::{Event, EventEnvelope, NoticeLevel};
pub use model::{
    AccountProfile, ApprovalDecision, ApprovalRequest, DeviceInfo, DeviceLevel, DirEntryInfo,
    ExternalMcpServer, ModelInfo, PermissionMode, ProviderInfo, ProviderKind, QueuedMessage,
    ServerInfo, Session, SessionStatus, SlashCommand, TerminalSessionCandidate,
};
pub use pairing::{PAIRING_PREFIX, PairingError, PairingPayload};
pub use wire::{ClientFrame, PROTOCOL_VERSION, ServerFrame};

#[cfg(test)]
mod ts_export {
    use super::*;
    use ts_rs::TS;

    /// 导出全部协议类型到前端目录（由 `TS_RS_EXPORT_DIR` 指定输出路径）。
    #[test]
    fn export_typescript_bindings() {
        let _ = (
            ProviderKind::export_all(),
            PermissionMode::export_all(),
            SessionStatus::export_all(),
            ModelInfo::export_all(),
            ProviderInfo::export_all(),
            Session::export_all(),
            QueuedMessage::export_all(),
            ApprovalDecision::export_all(),
            ApprovalRequest::export_all(),
            SlashCommand::export_all(),
            DirEntryInfo::export_all(),
            TerminalSessionCandidate::export_all(),
            DeviceLevel::export_all(),
            DeviceInfo::export_all(),
            ServerInfo::export_all(),
            AccountProfile::export_all(),
            ExternalMcpServer::export_all(),
            NoticeLevel::export_all(),
            Event::export_all(),
            EventEnvelope::export_all(),
            ErrorPayload::export_all(),
            Command::export_all(),
            Reply::export_all(),
            RpcResult::export_all(),
            PairingPayload::export_all(),
            ClientFrame::export_all(),
            ServerFrame::export_all(),
        );
    }
}
