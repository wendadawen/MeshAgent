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
    QueuedMessage, QuotaBucket, ServerInfo, Session, SessionProcessInfo, SessionSearchHit,
    SessionStats, SessionStatus, TurnInference, TurnUsage,
};
pub use wire::{ClientFrame, PROTOCOL_VERSION, ServerFrame};
pub use workspace::{
    BgTaskInfo, BgTaskKind, BgTaskStatus, CdpTargetInfo, FileChunk, FileContent, FileEntry,
    FileSearchMatch, GitBranchDiff, GitBranchInfo, GitCommitDetail, GitCommitInfo,
    GitDiffCommitRef, GitDiffScope, GitDiffSource, GitFileChange, GitStatusFile,
    SessionProcessEntry, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction, WebControlHolder,
    WebControlState, WebDialogKind, WebFileChooserMode, WebPointerAction, WebSelectOption,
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
        GitBranchInfo, GitCommitDetail, GitCommitInfo, GitDiffCommitRef, GitDiffScope,
        GitDiffSource, GitFileChange, GitStatusFile, HubScope, HubSettings, ImageAttachment,
        LinkInfo, ModelInfo, ModelPref, ModelPrefs, ModelSelection, PermissionMode, ProviderInfo,
        ProviderKind, ProviderQuota, QuestionItem, QuestionOption, QuestionRequest, QueuedMessage,
        QuotaBucket, Reply, ServerInfo, Session, SessionProcessEntry, SessionProcessInfo,
        SessionSearchHit, SessionStats, SessionStatus, StreamChannel, TurnInference, TurnKind,
        TurnUsage, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction, WebControlHolder,
        WebControlState, WebDialogKind, WebFileChooserMode, WebPointerAction, WebSelectOption,
    };

    #[test]
    fn export_typescript_bindings() {
        let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../clients/ui/src/protocol/generated");
        let _ = std::fs::create_dir_all(&out_dir);

        let mut expected = std::collections::BTreeSet::from(["errorMessages.ts".to_owned()]);
        macro_rules! export_types {
            ($($ty:ty),+ $(,)?) => {
                $(
                    let result = <$ty as TS>::export_all_to(&out_dir);
                    assert!(
                        result.is_ok(),
                        "导出 TypeScript 类型 {} 失败: {result:?}",
                        stringify!($ty)
                    );
                    let file_name = <$ty as TS>::output_path()
                        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| format!("{}.ts", stringify!($ty)));
                    expected.insert(file_name);
                )+
            };
        }

        export_types!(
            ProviderKind,
            PermissionMode,
            SessionStatus,
            ModelInfo,
            ModelSelection,
            ModelPref,
            ModelPrefs,
            AutoCompactSpec,
            ProviderInfo,
            Session,
            SessionProcessInfo,
            SessionSearchHit,
            ContextResetKind,
            ContextSample,
            SessionStats,
            ImageAttachment,
            QueuedMessage,
            DecisionActor,
            ApprovalDecision,
            ApprovalRequest,
            QuestionOption,
            QuestionItem,
            QuestionRequest,
            TurnInference,
            TurnUsage,
            DirEntryInfo,
            LinkInfo,
            ServerInfo,
            HubSettings,
            CollabTurnStatus,
            CollabTurn,
            CollabChild,
            QuotaBucket,
            ProviderQuota,
            ExternalMcpServer,
            ErrorCode,
            ErrorPayload,
            Command,
            Reply,
            BgTaskKind,
            BgTaskStatus,
            BgTaskInfo,
            EventEnvelope,
            HubScope,
            TurnKind,
            StreamChannel,
            Event,
            FileEntry,
            FileChunk,
            FileContent,
            FileSearchMatch,
            GitBranchInfo,
            GitBranchDiff,
            GitCommitInfo,
            GitDiffScope,
            GitDiffSource,
            GitDiffCommitRef,
            GitFileChange,
            GitStatusFile,
            GitCommitDetail,
            SessionProcessEntry,
            WebBrowserInfo,
            CdpTargetInfo,
            WebCdpInputEvent,
            WebCdpNavAction,
            WebControlHolder,
            WebControlState,
            WebPointerAction,
            WebDialogKind,
            WebSelectOption,
            WebFileChooserMode,
        );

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

        // 断言 generated 目录无本次清单外的残留幽灵文件。
        let mut extras = Vec::new();
        for entry in std::fs::read_dir(&out_dir).expect("读取生成目录失败") {
            let entry = entry.expect("读取目录项失败");
            if entry.path().extension().and_then(|e| e.to_str()) == Some("ts") {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !expected.contains(&name) {
                    extras.push(name);
                }
            }
        }
        extras.sort();
        assert!(
            extras.is_empty(),
            "generated 目录存在未声明的幽灵 TypeScript 文件: {extras:?}"
        );
    }
}
