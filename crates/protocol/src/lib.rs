//! MeshAgent 唯一数据契约包（7 大核心接口边界之一）。
//!
//! 零内部依赖，所有 `Command`、`Reply`、`EventEnvelope` 与领域模型均以此处为唯一源，
//! 并通过 `ts-rs` 自动导出前端 TypeScript 类型定义到 `clients/ui/src/protocol/generated/`。

mod agent;
pub mod collab;
pub mod command;
pub mod error;
pub mod event;
pub mod model;
mod model_prefs;
pub mod pairing;
mod usage;
pub mod wire;
pub mod workspace;

pub use agent::{AgentProfile, NativeAgentProgress, NativeAgentStatus};
pub use collab::{CollabChild, CollabTurn, CollabTurnStatus};
pub use command::{Command, Reply, RpcResult};
pub use error::{ErrorCode, ErrorPayload};
pub use event::{Event, EventEnvelope, HubScope, TurnKind};
pub use model::{
    ApprovalDecision, ApprovalRequest, AutoCompactSpec, ContextResetKind, ContextSample,
    DEFAULT_SILENT_WAKE_MINUTES, DecisionActor, DirEntryInfo, ExternalMcpServer, HubSettings,
    ImageAttachment, LinkInfo, LinkLevel, MAX_TURN_INFERENCES, ModelInfo, ModelPref, ModelPrefs,
    PermissionMode, ProviderInfo, ProviderKind, ProviderQuota, QuestionItem, QuestionOption,
    QuestionRequest, QueuedMessage, QuotaBucket, QuotaSource, RosterRow, ServerInfo, Session,
    SessionProcessInfo, SessionRoster, SessionStats, SessionStatus, TurnInference, TurnUsage,
};
pub use pairing::{PAIRING_PREFIX, PairingError, PairingPayload};
pub use wire::{ClientFrame, PROTOCOL_VERSION, ServerFrame};
pub use workspace::{
    BgTaskInfo, BgTaskKind, BgTaskStatus, CdpTargetInfo, FileChunk, FileContent, FileEntry,
    FileSearchMatch, GitBranchInfo, GitCommitDetail, GitCommitInfo, GitFileChange, GitStatusFile,
    SessionProcessEntry, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction, WebDownloadInfo,
    WebDownloadStatus,
};

#[cfg(test)]
mod ts_export {
    use std::path::PathBuf;
    use ts_rs::TS;

    use crate::{
        ApprovalDecision, ApprovalRequest, AutoCompactSpec, BgTaskInfo, BgTaskKind, BgTaskStatus,
        CdpTargetInfo, ClientFrame, CollabChild, CollabTurn, CollabTurnStatus, Command,
        ContextResetKind, ContextSample, DecisionActor, DirEntryInfo, ErrorCode, ErrorPayload,
        Event, EventEnvelope, ExternalMcpServer, FileContent, FileEntry, FileSearchMatch,
        GitBranchInfo, GitCommitDetail, GitCommitInfo, GitFileChange, GitStatusFile, HubScope,
        HubSettings, ImageAttachment, LinkInfo, LinkLevel, ModelInfo, ModelPref, ModelPrefs,
        PairingPayload, PermissionMode, ProviderInfo, ProviderKind, ProviderQuota, QuestionItem,
        QuestionOption, QuestionRequest, QueuedMessage, QuotaBucket, QuotaSource, Reply, RosterRow,
        RpcResult, ServerFrame, ServerInfo, Session, SessionProcessEntry, SessionProcessInfo,
        SessionRoster, SessionStats, SessionStatus, TurnInference, TurnKind, TurnUsage,
        WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction,
    };

    #[test]
    fn export_typescript_bindings() {
        let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../clients/ui/src/protocol/generated");
        let _ = std::fs::create_dir_all(&out_dir);

        let results = [
            ProviderKind::export_all_to(&out_dir),
            PermissionMode::export_all_to(&out_dir),
            SessionStatus::export_all_to(&out_dir),
            ModelInfo::export_all_to(&out_dir),
            ModelPref::export_all_to(&out_dir),
            ModelPrefs::export_all_to(&out_dir),
            AutoCompactSpec::export_all_to(&out_dir),
            ProviderInfo::export_all_to(&out_dir),
            Session::export_all_to(&out_dir),
            RosterRow::export_all_to(&out_dir),
            SessionRoster::export_all_to(&out_dir),
            SessionProcessInfo::export_all_to(&out_dir),
            ContextResetKind::export_all_to(&out_dir),
            ContextSample::export_all_to(&out_dir),
            SessionStats::export_all_to(&out_dir),
            ImageAttachment::export_all_to(&out_dir),
            QueuedMessage::export_all_to(&out_dir),
            DecisionActor::export_all_to(&out_dir),
            ApprovalDecision::export_all_to(&out_dir),
            ApprovalRequest::export_all_to(&out_dir),
            QuestionOption::export_all_to(&out_dir),
            QuestionItem::export_all_to(&out_dir),
            QuestionRequest::export_all_to(&out_dir),
            TurnInference::export_all_to(&out_dir),
            TurnUsage::export_all_to(&out_dir),
            DirEntryInfo::export_all_to(&out_dir),
            LinkLevel::export_all_to(&out_dir),
            LinkInfo::export_all_to(&out_dir),
            ServerInfo::export_all_to(&out_dir),
            HubSettings::export_all_to(&out_dir),
            CollabTurnStatus::export_all_to(&out_dir),
            CollabTurn::export_all_to(&out_dir),
            CollabChild::export_all_to(&out_dir),
            QuotaSource::export_all_to(&out_dir),
            QuotaBucket::export_all_to(&out_dir),
            ProviderQuota::export_all_to(&out_dir),
            ExternalMcpServer::export_all_to(&out_dir),
            PairingPayload::export_all_to(&out_dir),
            ErrorCode::export_all_to(&out_dir),
            ErrorPayload::export_all_to(&out_dir),
            RpcResult::export_all_to(&out_dir),
            Command::export_all_to(&out_dir),
            Reply::export_all_to(&out_dir),
            BgTaskKind::export_all_to(&out_dir),
            BgTaskStatus::export_all_to(&out_dir),
            BgTaskInfo::export_all_to(&out_dir),
            EventEnvelope::export_all_to(&out_dir),
            HubScope::export_all_to(&out_dir),
            TurnKind::export_all_to(&out_dir),
            Event::export_all_to(&out_dir),
            ClientFrame::export_all_to(&out_dir),
            ServerFrame::export_all_to(&out_dir),
            FileEntry::export_all_to(&out_dir),
            FileContent::export_all_to(&out_dir),
            FileSearchMatch::export_all_to(&out_dir),
            GitBranchInfo::export_all_to(&out_dir),
            GitCommitInfo::export_all_to(&out_dir),
            GitFileChange::export_all_to(&out_dir),
            GitStatusFile::export_all_to(&out_dir),
            GitCommitDetail::export_all_to(&out_dir),
            SessionProcessEntry::export_all_to(&out_dir),
            WebBrowserInfo::export_all_to(&out_dir),
            CdpTargetInfo::export_all_to(&out_dir),
            WebCdpInputEvent::export_all_to(&out_dir),
            WebCdpNavAction::export_all_to(&out_dir),
        ];

        for result in results {
            assert!(result.is_ok(), "导出 TypeScript 类型失败: {result:?}");
        }
    }
}
