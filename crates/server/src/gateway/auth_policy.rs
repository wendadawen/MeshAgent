//! 指令级权限矩阵与细粒度策略校验（独立于配对/限流实现，保证每个新 Command 编译期显式定级）。

use std::path::Path;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, LinkLevel, PermissionMode};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::workspace::external_files;

pub(super) fn authorize_write_project(state: &AppState, path: &Path) -> Result<(), ErrorPayload> {
    if external_files::is_sensitive_dir(path, Path::new(&state.meta.data_dir)) {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "读写权限 Link 禁止将工作目录绑定到受保护的敏感凭据目录",
        ));
    }
    Ok(())
}

/// 针对非管理员（Write）链接的运行期目标资源校验：
/// 1. 禁止新建会话绑定宿主机敏感凭据目录或 Hub 数据目录；
/// 2. 禁止操控/注入/归档既有 `Auto` 会话，防止借既有自动会话提权执行无审批命令。
pub(crate) async fn authorize_write_target(
    state: &AppState,
    command: &Command,
) -> Result<(), ErrorPayload> {
    match command {
        Command::CreateSession { cwd: Some(dir), .. } if !dir.trim().is_empty() => {
            let expanded = external_files::expand_tilde_path(dir)
                .unwrap_or_else(|_| std::path::PathBuf::from(dir.trim()));
            let canon = tokio::fs::canonicalize(&expanded).await.unwrap_or(expanded);
            authorize_write_project(state, &canon)?;
        }
        Command::ListDirs { path: Some(dir) } if !dir.trim().is_empty() => {
            let expanded = external_files::expand_tilde_path(dir)
                .unwrap_or_else(|_| std::path::PathBuf::from(dir.trim()));
            let canon = tokio::fs::canonicalize(&expanded).await.unwrap_or(expanded);
            if external_files::is_inside_sensitive_dir(&canon, Path::new(&state.meta.data_dir)) {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 禁止浏览受保护的敏感凭据目录",
                ));
            }
        }
        Command::SendMessage { session_id, .. }
        | Command::PromoteQueuedMessage { session_id, .. }
        | Command::CancelQueuedMessage { session_id, .. }
        | Command::RespondQuestion { session_id, .. }
        | Command::SetSessionPermission { session_id, .. }
        | Command::CompactSession { session_id }
        | Command::RenameSession { session_id, .. }
        | Command::ArchiveSession { session_id, .. }
        | Command::SwitchSessionAgent { session_id, .. }
        | Command::SetSessionModel { session_id, .. }
        | Command::SetSessionRoster { session_id, .. }
        | Command::WakeSession { session_id, .. }
        | Command::SleepSession { session_id, .. }
        | Command::InterruptSession { session_id, .. }
        | Command::InterruptSessionAll { session_id }
        | Command::DetachSession { session_id }
        | Command::WorkspaceGitCommit { session_id, .. } => {
            let blocked = session_family_has_auto(state, session_id).await;
            if blocked {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能操控自动放行（Auto）或其关联父子编组会话，请联系管理员处理",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// 检查目标会话及其整棵父子家族树是否包含任意 `Auto` 权限会话或 `Auto` 编组行，
/// 彻底封死低权限 `Write` Link 借 `Ask` 子会话唤醒 `Auto` 父会话或借 `Ask` 父会话驱使 `Auto` 子会话。
async fn session_family_has_auto(state: &AppState, session_id: &str) -> bool {
    let Ok(session) = state.sessions.get_session(session_id).await else {
        return false;
    };
    if session.permission == PermissionMode::Auto
        || session
            .roster
            .rows
            .iter()
            .any(|row| row.permission == Some(PermissionMode::Auto))
    {
        return true;
    }
    if let Some(ref pid) = session.parent_id {
        if let Ok(parent) = state.sessions.get_session(pid).await
            && (parent.permission == PermissionMode::Auto
                || parent
                    .roster
                    .rows
                    .iter()
                    .any(|row| row.permission == Some(PermissionMode::Auto)))
        {
            return true;
        }
    } else {
        match state.store.list_child_sessions(session_id, false).await {
            Ok(children) => {
                for child in children {
                    let live = state.sessions.get_session(&child.id).await.unwrap_or(child);
                    if live.parent_id.as_deref() == Some(session_id)
                        && !live.archived
                        && live.permission == PermissionMode::Auto
                    {
                        return true;
                    }
                }
            }
            Err(_) => return true,
        }
    }
    false
}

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
        | Command::KillSessionProcess { .. }
        | Command::BgTaskStop { .. }
        | Command::ReadServerLog { .. }
        | Command::RespondApproval { .. }
        | Command::GrantHistory { .. }
        | Command::WebBrowserEnsure { .. }
        | Command::WebCdpTargets { .. }
        | Command::WebCdpNewTab { .. }
        | Command::WebCdpCloseTab { .. }
        | Command::WebCdpAttach { .. }
        | Command::WebCdpResize { .. }
        | Command::WebCdpDetach { .. }
        | Command::WebCdpInput { .. }
        | Command::WebCdpNavigate { .. }
        | Command::WebCdpExtractText { .. }
        | Command::WebDownloadList { .. }
        | Command::WebDownloadRead { .. }
        | Command::WebDownloadRemove { .. }
        | Command::WorkspaceSetFileShared { .. } => LinkLevel::Admin,
        Command::CreateSession { .. }
        | Command::SwitchSessionAgent { .. }
        | Command::SendMessage { .. }
        | Command::PromoteQueuedMessage { .. }
        | Command::CancelQueuedMessage { .. }
        | Command::InterruptSession { .. }
        | Command::InterruptSessionAll { .. }
        | Command::DetachSession { .. }
        | Command::GetCollabTurnEvents { .. }
        | Command::RespondQuestion { .. }
        | Command::SetSessionModel { .. }
        | Command::SetSessionPermission { .. }
        | Command::SetSessionRoster { .. }
        | Command::RenameSession { .. }
        | Command::ArchiveSession { .. }
        | Command::PinSession { .. }
        | Command::MarkSessionRead { .. }
        | Command::CompactSession { .. }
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
        | Command::WorkspaceReadFileChunk { .. }
        | Command::WorkspaceSearchFiles { .. }
        | Command::WorkspaceGitGraph { .. }
        | Command::WorkspaceGitDiff { .. }
        | Command::WorkspaceGitCommit { .. }
        | Command::SessionProcessTree { .. }
        | Command::BgTaskList { .. }
        | Command::BgTaskLog { .. } => LinkLevel::Write,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use mesh_protocol::ProviderKind;

    use super::*;

    #[test]
    fn write_link_cannot_update_delegated_models_but_can_read_settings() {
        let write = Principal {
            link_id: "link-write".into(),
            level: LinkLevel::Write,
        };
        let admin = Principal {
            link_id: "link-admin".into(),
            level: LinkLevel::Admin,
        };
        let update = Command::UpdateHubSettings {
            name: None,
            idle_minutes: None,
            enabled_models: None,
            delegated_models: Some(BTreeMap::from([(
                ProviderKind::Claude,
                vec!["sonnet".into()],
            )])),
            relay_url: None,
            auto_compact: None,
        };

        let err = authorize(&write, &update).expect_err("读写 Link 不得修改全局派工授权");
        assert_eq!(err.code, ErrorCode::Forbidden);
        assert!(authorize(&write, &Command::GetHubSettings).is_ok());
        assert!(authorize(&admin, &update).is_ok());
    }
}
