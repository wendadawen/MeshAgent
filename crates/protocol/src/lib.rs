//! MeshAgent 唯一数据契约包（7 大核心接口边界之一）。
//!
//! 零内部依赖，所有 `Command`、`Reply`、`EventEnvelope` 与领域模型均以此处为唯一源，
//! 并通过 `ts-rs` 自动导出前端 TypeScript 类型定义到 `clients/ui/src/protocol/generated/`。

/// Hub 与本机启动器共用的默认相对目录。显式指定的数据目录不拼接此路径。
pub const DEFAULT_HUB_SUBDIR: &str = ".meshagent/v4";

mod collab;
mod command;
mod error;
mod event;
mod model;
mod model_prefs;
mod reply;
mod usage;
mod wire;
mod workspace;

pub use collab::{CollabChild, CollabTurn, CollabTurnStatus};
pub use command::{Command, Reply, RpcResult};
pub use error::{ErrorCode, ErrorPayload};
pub use event::{Event, EventEnvelope, HubScope, StreamChannel, TurnKind};
pub use model::{
    ApprovalDecision, ApprovalRequest, AutoCompactSpec, ContextResetKind, ContextSample,
    DecisionActor, DirEntryInfo, ExternalMcpServer, HubSettings, ImageAttachment, LinkInfo,
    MAX_TURN_INFERENCES, ModelInfo, ModelPref, ModelPrefs, ModelSelection, PermissionMode,
    ProviderInfo, ProviderKind, ProviderQuota, QuestionItem, QuestionOption, QuestionRequest,
    QueuedMessage, QuotaBucket, ServerInfo, Session, SessionProcessInfo, SessionStats,
    SessionStatus, TurnInference, TurnUsage,
};
pub use wire::{ClientFrame, PROTOCOL_VERSION, ServerFrame};
pub use workspace::{
    BgTaskInfo, BgTaskKind, BgTaskStatus, CdpTargetInfo, FileChunk, FileContent, FileEntry,
    FileSearchMatch, GitBranchDiff, GitBranchInfo, GitCommitDetail, GitCommitInfo, GitFileChange,
    GitStatusFile, SessionProcessEntry, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction,
    WebControlHolder, WebControlState, WebDialogKind, WebFileChooserMode, WebPointerAction,
    WebSelectOption, WorktreeInfo,
};

#[cfg(test)]
mod ts_export {
    use std::path::PathBuf;
    use ts_rs::TS;

    use crate::{
        ApprovalDecision, ApprovalRequest, AutoCompactSpec, BgTaskInfo, BgTaskKind, BgTaskStatus,
        CdpTargetInfo, CollabChild, CollabTurn, CollabTurnStatus, Command, ContextResetKind,
        ContextSample, DecisionActor, DirEntryInfo, ErrorCode, ErrorPayload, Event, EventEnvelope,
        ExternalMcpServer, FileChunk, FileContent, FileEntry, FileSearchMatch, GitBranchDiff,
        GitBranchInfo, GitCommitDetail, GitCommitInfo, GitFileChange, GitStatusFile, HubScope,
        HubSettings, ImageAttachment, LinkInfo, ModelInfo, ModelPref, ModelPrefs, ModelSelection,
        PermissionMode, ProviderInfo, ProviderKind, ProviderQuota, QuestionItem, QuestionOption,
        QuestionRequest, QueuedMessage, QuotaBucket, Reply, ServerInfo, Session,
        SessionProcessEntry, SessionProcessInfo, SessionStats, SessionStatus, StreamChannel,
        TurnInference, TurnKind, TurnUsage, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction,
        WebControlHolder, WebControlState, WebDialogKind, WebFileChooserMode, WebPointerAction,
        WebSelectOption, WorktreeInfo,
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
            ModelSelection::export_all_to(&out_dir),
            ModelPref::export_all_to(&out_dir),
            ModelPrefs::export_all_to(&out_dir),
            AutoCompactSpec::export_all_to(&out_dir),
            ProviderInfo::export_all_to(&out_dir),
            Session::export_all_to(&out_dir),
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
            LinkInfo::export_all_to(&out_dir),
            ServerInfo::export_all_to(&out_dir),
            HubSettings::export_all_to(&out_dir),
            CollabTurnStatus::export_all_to(&out_dir),
            CollabTurn::export_all_to(&out_dir),
            CollabChild::export_all_to(&out_dir),
            QuotaBucket::export_all_to(&out_dir),
            ProviderQuota::export_all_to(&out_dir),
            ExternalMcpServer::export_all_to(&out_dir),
            ErrorCode::export_all_to(&out_dir),
            ErrorPayload::export_all_to(&out_dir),
            Command::export_all_to(&out_dir),
            Reply::export_all_to(&out_dir),
            BgTaskKind::export_all_to(&out_dir),
            BgTaskStatus::export_all_to(&out_dir),
            BgTaskInfo::export_all_to(&out_dir),
            EventEnvelope::export_all_to(&out_dir),
            HubScope::export_all_to(&out_dir),
            TurnKind::export_all_to(&out_dir),
            StreamChannel::export_all_to(&out_dir),
            Event::export_all_to(&out_dir),
            FileEntry::export_all_to(&out_dir),
            FileChunk::export_all_to(&out_dir),
            FileContent::export_all_to(&out_dir),
            FileSearchMatch::export_all_to(&out_dir),
            GitBranchInfo::export_all_to(&out_dir),
            GitBranchDiff::export_all_to(&out_dir),
            GitCommitInfo::export_all_to(&out_dir),
            GitFileChange::export_all_to(&out_dir),
            GitStatusFile::export_all_to(&out_dir),
            GitCommitDetail::export_all_to(&out_dir),
            WorktreeInfo::export_all_to(&out_dir),
            SessionProcessEntry::export_all_to(&out_dir),
            WebBrowserInfo::export_all_to(&out_dir),
            CdpTargetInfo::export_all_to(&out_dir),
            WebCdpInputEvent::export_all_to(&out_dir),
            WebCdpNavAction::export_all_to(&out_dir),
            WebControlHolder::export_all_to(&out_dir),
            WebControlState::export_all_to(&out_dir),
            WebPointerAction::export_all_to(&out_dir),
            WebDialogKind::export_all_to(&out_dir),
            WebSelectOption::export_all_to(&out_dir),
            WebFileChooserMode::export_all_to(&out_dir),
        ];

        for result in results {
            assert!(result.is_ok(), "导出 TypeScript 类型失败: {result:?}");
        }

        // 同步导出 ErrorCode 用户文案表，消除前后端双写。
        let mut messages = String::from(
            "// This file was generated by crates/protocol. Do not edit this file manually.\n\
             import type { ErrorCode } from \"./ErrorCode\";\n\n\
             export const ERROR_MESSAGES: Record<ErrorCode, string> = {\n",
        );
        for &code in ErrorCode::ALL {
            let wire = serde_json::to_string(&code).expect("序列化错误码");
            let key = wire.trim_matches('"');
            let msg = serde_json::to_string(code.user_message()).expect("序列化错误文案");
            messages.push_str(&format!("  {key}: {msg},\n"));
        }
        messages.push_str("};\n");
        let target = out_dir.join("errorMessages.ts");
        if std::fs::read_to_string(&target).ok().as_deref() != Some(messages.as_str()) {
            let tmp = out_dir.join(format!(".errorMessages.ts.{}.tmp", std::process::id()));
            std::fs::write(&tmp, &messages).expect("写出 errorMessages.ts 临时文件失败");
            std::fs::rename(&tmp, &target).expect("原子替换 errorMessages.ts 失败");
        }
    }
}
