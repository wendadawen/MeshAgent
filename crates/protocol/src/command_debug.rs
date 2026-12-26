//! `Command` 手动脱敏 `fmt::Debug` 实现，避免一次性配对码随日志或错误上下文泄露。

use std::fmt;

use super::Command;
use crate::redact::redact_url_for_debug;

macro_rules! fmt_cmd_struct {
    ($f:expr, $name:literal $(, $field:ident)* $(,)?) => {{
        let mut s = $f.debug_struct($name);
        $(s.field(stringify!($field), $field);)*
        s.finish()
    }};
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StopHub => f.write_str("StopHub"),
            Self::GetHubSettings => f.write_str("GetHubSettings"),
            Self::UpdateHubSettings {
                name,
                idle_minutes,
                delegated_models,
                relay_url,
                auto_compact,
                browser_mcp_enabled,
                hidden_models,
                pinned_models,
            } => {
                let relay_url = relay_url.as_deref().map(redact_url_for_debug);
                let relay_url = &relay_url;
                fmt_cmd_struct!(
                    f,
                    "UpdateHubSettings",
                    name,
                    idle_minutes,
                    delegated_models,
                    relay_url,
                    auto_compact,
                    browser_mcp_enabled,
                    hidden_models,
                    pinned_models
                )
            }
            Self::CreatePairingCode => f.write_str("CreatePairingCode"),
            Self::RedeemPairingCode { code: _, link_name } => f
                .debug_struct("RedeemPairingCode")
                .field("code", &"[REDACTED]")
                .field("link_name", link_name)
                .finish(),
            Self::ListLinks => f.write_str("ListLinks"),
            Self::RenameCurrentLink { name } => fmt_cmd_struct!(f, "RenameCurrentLink", name),
            Self::RevokeLink { link_id } => fmt_cmd_struct!(f, "RevokeLink", link_id),
            Self::ListProviders { force_refresh } => {
                fmt_cmd_struct!(f, "ListProviders", force_refresh)
            }
            Self::ProbeProviderQuotas { provider } => {
                fmt_cmd_struct!(f, "ProbeProviderQuotas", provider)
            }
            Self::ListDirs { path } => fmt_cmd_struct!(f, "ListDirs", path),
            Self::ListSessions {
                include_archived,
                query,
            } => fmt_cmd_struct!(f, "ListSessions", include_archived, query),
            Self::SearchSessions {
                query,
                include_archived,
                limit,
            } => fmt_cmd_struct!(f, "SearchSessions", query, include_archived, limit),
            Self::SetFocus {
                session_id,
                active,
                desktop,
                stream,
            } => fmt_cmd_struct!(f, "SetFocus", session_id, active, desktop, stream),
            Self::CreateSession {
                provider,
                selection,
                cwd,
                title,
                permission,
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "CreateSession",
                provider,
                selection,
                cwd,
                title,
                permission,
                idempotency_key
            ),
            Self::SwitchSessionAgent {
                session_id,
                provider,
                selection,
            } => fmt_cmd_struct!(f, "SwitchSessionAgent", session_id, provider, selection),
            Self::ListPending => f.write_str("ListPending"),
            Self::GetCollabSnapshot { parent_id } => {
                fmt_cmd_struct!(f, "GetCollabSnapshot", parent_id)
            }
            Self::GetSession { session_id, limit } => {
                fmt_cmd_struct!(f, "GetSession", session_id, limit)
            }
            Self::GetSessionHistory {
                session_id,
                before_seq,
                limit,
            } => fmt_cmd_struct!(f, "GetSessionHistory", session_id, before_seq, limit),
            Self::SendMessage {
                session_id,
                text,
                images,
                steer,
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "SendMessage",
                session_id,
                text,
                images,
                steer,
                idempotency_key
            ),
            Self::PromoteQueuedMessage {
                session_id,
                queue_id,
            } => fmt_cmd_struct!(f, "PromoteQueuedMessage", session_id, queue_id),
            Self::CancelQueuedMessage {
                session_id,
                queue_id,
            } => fmt_cmd_struct!(f, "CancelQueuedMessage", session_id, queue_id),
            Self::UpdateQueuedMessage {
                session_id,
                queue_id,
                text,
            } => fmt_cmd_struct!(f, "UpdateQueuedMessage", session_id, queue_id, text),
            Self::ResumeQueue { session_id } => fmt_cmd_struct!(f, "ResumeQueue", session_id),
            Self::InterruptSession { session_id } => {
                fmt_cmd_struct!(f, "InterruptSession", session_id)
            }
            Self::InterruptSessionAll { session_id } => {
                fmt_cmd_struct!(f, "InterruptSessionAll", session_id)
            }
            Self::GetCollabTurnEvents {
                parent_id,
                child_id,
                turn_id,
                after_seq,
                limit,
            } => fmt_cmd_struct!(
                f,
                "GetCollabTurnEvents",
                parent_id,
                child_id,
                turn_id,
                after_seq,
                limit
            ),
            Self::RespondApproval {
                session_id,
                approval_id,
                decision,
                reason,
            } => fmt_cmd_struct!(
                f,
                "RespondApproval",
                session_id,
                approval_id,
                decision,
                reason
            ),
            Self::RespondQuestion {
                session_id,
                question_id,
                answer,
            } => fmt_cmd_struct!(f, "RespondQuestion", session_id, question_id, answer),
            Self::SetSessionModel {
                session_id,
                model,
                effort,
                fast,
                thinking,
                context_tier,
            } => fmt_cmd_struct!(
                f,
                "SetSessionModel",
                session_id,
                model,
                effort,
                fast,
                thinking,
                context_tier
            ),
            Self::SetSessionPermission {
                session_id,
                permission,
            } => fmt_cmd_struct!(f, "SetSessionPermission", session_id, permission),
            Self::ListExternalMcps => f.write_str("ListExternalMcps"),
            Self::SaveExternalMcp { server } => fmt_cmd_struct!(f, "SaveExternalMcp", server),
            Self::DeleteExternalMcp { name } => fmt_cmd_struct!(f, "DeleteExternalMcp", name),
            Self::RenameSession { session_id, title } => {
                fmt_cmd_struct!(f, "RenameSession", session_id, title)
            }
            Self::ArchiveSession {
                session_id,
                archived,
            } => fmt_cmd_struct!(f, "ArchiveSession", session_id, archived),
            Self::PinSession { session_id, pinned } => {
                fmt_cmd_struct!(f, "PinSession", session_id, pinned)
            }
            Self::ReorderPinnedSessions { session_ids } => {
                fmt_cmd_struct!(f, "ReorderPinnedSessions", session_ids)
            }
            Self::MarkSessionRead { session_id } => {
                fmt_cmd_struct!(f, "MarkSessionRead", session_id)
            }
            Self::CompactSession { session_id } => {
                fmt_cmd_struct!(f, "CompactSession", session_id)
            }
            Self::ListProcesses => f.write_str("ListProcesses"),
            Self::WakeSession { session_id } => fmt_cmd_struct!(f, "WakeSession", session_id),
            Self::SleepSession { session_id } => fmt_cmd_struct!(f, "SleepSession", session_id),
            Self::WorkspaceListFiles { session_id, path } => {
                fmt_cmd_struct!(f, "WorkspaceListFiles", session_id, path)
            }
            Self::WorkspaceReadFile { session_id, path } => {
                fmt_cmd_struct!(f, "WorkspaceReadFile", session_id, path)
            }
            Self::WorkspaceReadFileChunk {
                session_id,
                path,
                offset,
                revision,
            } => fmt_cmd_struct!(
                f,
                "WorkspaceReadFileChunk",
                session_id,
                path,
                offset,
                revision
            ),
            Self::WorkspaceSearchFiles { session_id, query } => {
                fmt_cmd_struct!(f, "WorkspaceSearchFiles", session_id, query)
            }
            Self::WorkspaceGitGraph {
                session_id,
                limit,
                branch,
                search,
            } => fmt_cmd_struct!(f, "WorkspaceGitGraph", session_id, limit, branch, search),
            Self::WorkspaceGitDiff {
                session_id,
                path,
                scope,
                path_in_repo,
                base_sha,
                head_sha,
            } => fmt_cmd_struct!(
                f,
                "WorkspaceGitDiff",
                session_id,
                path,
                scope,
                path_in_repo,
                base_sha,
                head_sha
            ),
            Self::WorkspaceGitCommit {
                session_id,
                sha,
                path,
            } => fmt_cmd_struct!(f, "WorkspaceGitCommit", session_id, sha, path),
            Self::SessionProcessTree { session_id } => {
                fmt_cmd_struct!(f, "SessionProcessTree", session_id)
            }
            Self::KillSessionProcess { session_id, pid } => {
                fmt_cmd_struct!(f, "KillSessionProcess", session_id, pid)
            }
            Self::BgTaskList { session_id } => fmt_cmd_struct!(f, "BgTaskList", session_id),
            Self::BgTaskLog {
                session_id,
                task_id,
            } => fmt_cmd_struct!(f, "BgTaskLog", session_id, task_id),
            Self::BgTaskStop {
                session_id,
                task_id,
            } => fmt_cmd_struct!(f, "BgTaskStop", session_id, task_id),
            Self::ReadServerLog { tail_lines } => fmt_cmd_struct!(f, "ReadServerLog", tail_lines),
            Self::WebBrowserStatus => f.write_str("WebBrowserStatus"),
            Self::WebBrowserClose { session_id } => {
                fmt_cmd_struct!(f, "WebBrowserClose", session_id)
            }
            Self::WebBrowserEnsure { session_id } => {
                fmt_cmd_struct!(f, "WebBrowserEnsure", session_id)
            }
            Self::WebCdpTargets { port, session_id } => {
                fmt_cmd_struct!(f, "WebCdpTargets", port, session_id)
            }
            Self::WebCdpNewTab {
                port,
                url,
                session_id,
            } => {
                let url = url.as_deref().map(redact_url_for_debug);
                let url = &url;
                fmt_cmd_struct!(f, "WebCdpNewTab", port, url, session_id)
            }
            Self::WebCdpCloseTab {
                port,
                target_id,
                session_id,
            } => fmt_cmd_struct!(f, "WebCdpCloseTab", port, target_id, session_id),
            Self::WebCdpAttach {
                session_id,
                tab_id,
                ws_url,
                max_width,
                max_height,
                device_scale_factor,
                mobile,
            } => {
                let ws_url = redact_url_for_debug(ws_url);
                let ws_url = &ws_url;
                fmt_cmd_struct!(
                    f,
                    "WebCdpAttach",
                    session_id,
                    tab_id,
                    ws_url,
                    max_width,
                    max_height,
                    device_scale_factor,
                    mobile
                )
            }
            Self::WebCdpResize {
                tab_id,
                width,
                height,
                device_scale_factor,
                mobile,
            } => fmt_cmd_struct!(
                f,
                "WebCdpResize",
                tab_id,
                width,
                height,
                device_scale_factor,
                mobile
            ),
            Self::WebCdpDetach { tab_id } => fmt_cmd_struct!(f, "WebCdpDetach", tab_id),
            Self::WebCdpInput { tab_id, input } => fmt_cmd_struct!(f, "WebCdpInput", tab_id, input),
            Self::WebCdpNavigate { tab_id, action } => {
                fmt_cmd_struct!(f, "WebCdpNavigate", tab_id, action)
            }
            Self::WebCdpExtractSelection { tab_id } => {
                fmt_cmd_struct!(f, "WebCdpExtractSelection", tab_id)
            }
            Self::WebCdpFrameAck { tab_id, frame_id } => {
                fmt_cmd_struct!(f, "WebCdpFrameAck", tab_id, frame_id)
            }
            Self::WebCdpHandleDialog {
                tab_id,
                accept,
                prompt_text,
            } => fmt_cmd_struct!(f, "WebCdpHandleDialog", tab_id, accept, prompt_text),
            Self::WebCdpSelectOption {
                tab_id,
                selector_id,
                indices,
            } => fmt_cmd_struct!(f, "WebCdpSelectOption", tab_id, selector_id, indices),
            Self::WebCdpSetFileInput {
                tab_id,
                session_id,
                backend_node_id,
                paths,
            } => fmt_cmd_struct!(
                f,
                "WebCdpSetFileInput",
                tab_id,
                session_id,
                backend_node_id,
                paths
            ),
        }
    }
}
