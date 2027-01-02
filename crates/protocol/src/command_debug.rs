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
                max_running_children,
                relay_url,
                auto_compact,
                claude_cache_ttl,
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
                    max_running_children,
                    relay_url,
                    auto_compact,
                    claude_cache_ttl,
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
            Self::PairLocalHost {
                secret: _,
                link_name,
            } => f
                .debug_struct("PairLocalHost")
                .field("secret", &"[REDACTED]")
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
            Self::ListDirs { path, .. } => fmt_cmd_struct!(f, "ListDirs", path),
            Self::ListSessions { include_archived } => {
                fmt_cmd_struct!(f, "ListSessions", include_archived)
            }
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
                turn_id,
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "SendMessage",
                session_id,
                text,
                images,
                steer,
                turn_id,
                idempotency_key
            ),
            Self::PromoteQueuedMessage {
                session_id,
                queue_id,
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "PromoteQueuedMessage",
                session_id,
                queue_id,
                idempotency_key
            ),
            Self::CancelQueuedMessage {
                session_id,
                queue_id,
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "CancelQueuedMessage",
                session_id,
                queue_id,
                idempotency_key
            ),
            Self::UpdateQueuedMessage {
                session_id,
                queue_id,
                text,
            } => fmt_cmd_struct!(f, "UpdateQueuedMessage", session_id, queue_id, text),
            Self::ResumeQueue { session_id } => fmt_cmd_struct!(f, "ResumeQueue", session_id),
            Self::InterruptSession {
                session_id,
                turn_id,
            } => {
                fmt_cmd_struct!(f, "InterruptSession", session_id, turn_id)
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
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "RespondApproval",
                session_id,
                approval_id,
                decision,
                reason,
                idempotency_key
            ),
            Self::RespondQuestion {
                session_id,
                question_id,
                answer,
                idempotency_key,
            } => fmt_cmd_struct!(
                f,
                "RespondQuestion",
                session_id,
                question_id,
                answer,
                idempotency_key
            ),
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
            Self::SaveExternalMcp {
                server,
                previous_name,
            } => fmt_cmd_struct!(f, "SaveExternalMcp", server, previous_name),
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
            Self::MarkSessionRead {
                session_id,
                updated_at,
            } => {
                fmt_cmd_struct!(f, "MarkSessionRead", session_id, updated_at)
            }
            Self::CompactSession { session_id } => {
                fmt_cmd_struct!(f, "CompactSession", session_id)
            }
            Self::ListProcesses => f.write_str("ListProcesses"),
            Self::WakeSession { session_id } => fmt_cmd_struct!(f, "WakeSession", session_id),
            Self::SleepSession { session_id } => fmt_cmd_struct!(f, "SleepSession", session_id),
            Self::WorkspaceListFiles {
                session_id, path, ..
            } => {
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
            Self::WorkspaceReadLines {
                session_id,
                path,
                path_in_repo,
                rev,
                start,
            } => fmt_cmd_struct!(
                f,
                "WorkspaceReadLines",
                session_id,
                path,
                path_in_repo,
                rev,
                start
            ),
            Self::WorkspaceSearchFiles { session_id, query } => {
                fmt_cmd_struct!(f, "WorkspaceSearchFiles", session_id, query)
            }
            Self::WorkspaceGitGraph {
                session_id,
                limit,
                branch,
                search,
                base_ref,
            } => fmt_cmd_struct!(
                f,
                "WorkspaceGitGraph",
                session_id,
                limit,
                branch,
                search,
                base_ref
            ),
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
            Self::WorkspaceGitCompare {
                session_id,
                base_ref,
                path,
                include_diff,
            } => fmt_cmd_struct!(
                f,
                "WorkspaceGitCompare",
                session_id,
                base_ref,
                path,
                include_diff
            ),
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
            Self::GetHubStorage => f.write_str("GetHubStorage"),
            Self::CleanupHubStorage => f.write_str("CleanupHubStorage"),
            Self::RegisterDesktopBrowser { port, token } => {
                let token = token.as_ref().map(|_| "[REDACTED]");
                let token = &token;
                fmt_cmd_struct!(f, "RegisterDesktopBrowser", port, token)
            }
            Self::WebRemoteSnapshot {
                session_id,
                tab_id,
                max_width,
                quality,
            } => fmt_cmd_struct!(
                f,
                "WebRemoteSnapshot",
                session_id,
                tab_id,
                max_width,
                quality
            ),
        }
    }
}
