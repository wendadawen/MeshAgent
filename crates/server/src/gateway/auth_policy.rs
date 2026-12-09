//! 指令级权限矩阵与细粒度策略校验（独立于配对/限流实现，保证每个新 Command 编译期显式定级）。

use mesh_protocol::{Command, ErrorCode, ErrorPayload, LinkLevel, PermissionMode};

use crate::gateway::auth::Principal;

/// 按 Link 权限级别与细粒度策略校验指令。未持有凭证的连接不走这里。
pub fn authorize(principal: &Principal, command: &Command) -> Result<(), ErrorPayload> {
    if principal.level < min_level(command) {
        return Err(ErrorCode::Forbidden.into());
    }
    if principal.level < LinkLevel::Admin {
        match command {
            Command::CreateSession {
                permission: Some(PermissionMode::Auto),
                ..
            } => {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能创建自动放行（Auto）会话，请使用需审批（Ask）模式",
                ));
            }
            Command::CreateSession {
                roster: Some(roster),
                ..
            } if roster
                .rows
                .iter()
                .any(|row| row.permission == Some(PermissionMode::Auto)) =>
            {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能在子会话编组中配置自动放行（Auto）模式",
                ));
            }
            Command::SetSessionRoster { roster, .. }
                if roster
                    .rows
                    .iter()
                    .any(|row| row.permission == Some(PermissionMode::Auto)) =>
            {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能在子会话编组中配置自动放行（Auto）模式",
                ));
            }
            Command::SetSessionPermission {
                permission: PermissionMode::Auto,
                ..
            } => {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能将会话切换为自动放行（Auto）模式",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn min_level(command: &Command) -> LinkLevel {
    match command {
        Command::CreatePairingCode { .. }
        | Command::ListLinks
        | Command::RevokeLink { .. }
        | Command::UpdateLinkLevel { .. }
        | Command::StopHub
        | Command::UpdateHubSettings { .. }
        | Command::ListExternalMcps
        | Command::SaveExternalMcp { .. }
        | Command::DeleteExternalMcp { .. }
        | Command::SleepIdleSessions
        | Command::TerminalCreate { .. }
        | Command::TerminalWrite { .. }
        | Command::TerminalResize { .. }
        | Command::TerminalClose { .. }
        | Command::KillSessionProcess { .. }
        | Command::BgTaskStop { .. }
        | Command::ReadServerLog { .. }
        | Command::WebBrowserEnsure { .. }
        | Command::WebCdpTargets { .. }
        | Command::WebCdpNewTab { .. }
        | Command::WebCdpCloseTab { .. }
        | Command::WebCdpAttach { .. }
        | Command::WebCdpResize { .. }
        | Command::WebCdpDetach { .. }
        | Command::WebCdpInput { .. }
        | Command::WebCdpNavigate { .. }
        | Command::WebCdpExtractText { .. } => LinkLevel::Admin,
        Command::CreateSession { .. }
        | Command::SwitchSessionAgent { .. }
        | Command::SendMessage { .. }
        | Command::PromoteQueuedMessage { .. }
        | Command::CancelQueuedMessage { .. }
        | Command::InterruptSession { .. }
        | Command::RespondApproval { .. }
        | Command::RespondQuestion { .. }
        | Command::SetSessionModel { .. }
        | Command::SetSessionPermission { .. }
        | Command::SetSessionRoster { .. }
        | Command::RenameSession { .. }
        | Command::ArchiveSession { .. }
        | Command::PinSession { .. }
        | Command::MarkSessionRead { .. }
        | Command::CompactSession { .. }
        | Command::ClearSession { .. }
        | Command::ListProcesses
        | Command::WakeSession { .. }
        | Command::SleepSession { .. }
        | Command::Ping
        | Command::ServerInfo
        | Command::GetHubSettings
        | Command::RedeemPairingCode { .. }
        | Command::CurrentLink
        | Command::RenameCurrentLink { .. }
        | Command::ListProviders { .. }
        | Command::ProbeProviderQuotas { .. }
        | Command::ListDirs { .. }
        | Command::ListSessions { .. }
        | Command::GetSession { .. }
        | Command::EventsSince { .. }
        | Command::WorkspaceListFiles { .. }
        | Command::WorkspaceReadFile { .. }
        | Command::WorkspaceSearchFiles { .. }
        | Command::WorkspaceGitGraph { .. }
        | Command::WorkspaceGitDiff { .. }
        | Command::WorkspaceGitCommit { .. }
        | Command::TerminalList { .. }
        | Command::TerminalSnapshot { .. }
        | Command::SessionProcessTree { .. }
        | Command::BgTaskList { .. }
        | Command::BgTaskLog { .. }
        | Command::SessionUsageRanking { .. } => LinkLevel::Write,
    }
}
