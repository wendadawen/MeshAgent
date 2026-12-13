//! 指令级权限矩阵与细粒度策略校验（独立于配对/限流实现，保证每个新 Command 编译期显式定级）。

use std::path::Path;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, LinkLevel, PermissionMode};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::sessions::SessionError;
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
        Command::ArchiveSession {
            session_id,
            archived,
        } => {
            // 取消归档会级联恢复全部已归档直属子会话，必须将已归档子会话纳入 Auto 家族校验。
            let blocked = session_family_has_auto(state, session_id, !archived).await;
            if blocked {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能操控自动放行（Auto）或其关联父子编组会话，请联系管理员处理",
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
        | Command::SwitchSessionAgent { session_id, .. }
        | Command::SetSessionModel { session_id, .. }
        | Command::WakeSession { session_id, .. }
        | Command::SleepSession { session_id, .. }
        | Command::InterruptSession { session_id, .. }
        | Command::InterruptSessionAll { session_id }
        | Command::DetachSession { session_id }
        | Command::WorkspaceGitCommit { session_id, .. } => {
            let blocked = session_family_has_auto(state, session_id, false).await;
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

/// 目标操作涉及的父子会话中，是否存在自动执行的会话。
async fn session_family_has_auto(
    state: &AppState,
    session_id: &str,
    include_archived: bool,
) -> bool {
    let session = match state.sessions.get_session(session_id).await {
        Ok(session) => session,
        Err(SessionError::NotFound(_)) => return false,
        Err(_) => return true,
    };
    if session.permission == PermissionMode::Auto {
        return true;
    }
    if let Some(ref pid) = session.parent_id {
        match state.sessions.get_session(pid).await {
            Ok(parent) if parent.permission == PermissionMode::Auto => return true,
            Ok(_) | Err(SessionError::NotFound(_)) => {}
            Err(_) => return true,
        }
    } else {
        match state
            .store
            .list_child_sessions(session_id, include_archived)
            .await
        {
            Ok(children) => {
                for child in children {
                    let live = state.sessions.get_session(&child.id).await.unwrap_or(child);
                    if live.parent_id.as_deref() == Some(session_id)
                        && (include_archived || !live.archived)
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
        | Command::WebDownloadRemove { .. } => LinkLevel::Admin,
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

    fn seed_session(
        id: &str,
        parent_id: Option<&str>,
        permission: PermissionMode,
        archived: bool,
    ) -> mesh_protocol::Session {
        mesh_protocol::Session {
            id: id.to_owned(),
            title: format!("会话-{id}"),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            agent_profiles: None,
            handoff_after_seq: None,
            cwd: None,
            permission,
            status: mesh_protocol::SessionStatus::Idle,
            external_id: None,
            parent_id: parent_id.map(str::to_owned),
            archived,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            process_alive: false,
            created_at: 10,
            updated_at: 20,
        }
    }

    #[tokio::test]
    async fn write_link_cannot_restore_archived_auto_child_via_ask_parent() -> Result<(), String> {
        use crate::gateway::router;
        use crate::storage::StoredLink;
        use mesh_protocol::{LinkInfo, RpcResult};

        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let writer = Principal {
            link_id: "legacy-writer".into(),
            level: LinkLevel::Write,
        };
        state
            .store
            .save_link(&StoredLink {
                info: LinkInfo {
                    id: writer.link_id.clone(),
                    name: "旧读写端".into(),
                    level: LinkLevel::Write,
                    paired_at: 1,
                    last_seen_at: 1,
                },
                token_hash: "0".repeat(64),
            })
            .await
            .map_err(|e| e.to_string())?;

        // 场景 A：已归档 Ask 父会话下挂已归档 Auto 子会话；
        // 场景 B：未归档 Ask 父会话下挂旧版已归档 Auto 子会话；
        // 场景 C：已归档纯 Ask 父子家族（正例对照，必须仍可恢复）。
        for s in [
            seed_session("p-arch", None, PermissionMode::Ask, true),
            seed_session("c-arch-auto", Some("p-arch"), PermissionMode::Auto, true),
            seed_session("p-live", None, PermissionMode::Ask, false),
            seed_session("c-legacy-auto", Some("p-live"), PermissionMode::Auto, true),
            seed_session("p-ask-only", None, PermissionMode::Ask, true),
            seed_session("c-ask-only", Some("p-ask-only"), PermissionMode::Ask, true),
        ] {
            state
                .store
                .save_session(&s)
                .await
                .map_err(|e| e.to_string())?;
        }

        // 场景 A：读写 Link 取消归档 p-arch 必须被 Forbidden 拒绝，不得级联恢复 c-arch-auto。
        let res_a = router::dispatch(
            &state,
            Some(&writer),
            "127.0.0.1:10001",
            Command::ArchiveSession {
                session_id: "p-arch".into(),
                archived: false,
            },
        )
        .await;
        assert!(
            matches!(res_a, RpcResult::Err(ref err) if err.code == ErrorCode::Forbidden),
            "读写 Link 恢复含已归档 Auto 子会话的父会话应被拒绝，实际: {res_a:?}"
        );
        assert!(
            state
                .sessions
                .get_session("c-arch-auto")
                .await
                .map_err(|e| e.to_string())?
                .archived
        );

        // 场景 B：即使父会话 p-live 未归档，调用 archived=false 也会级联恢复 c-legacy-auto，必须拒绝。
        let res_b = router::dispatch(
            &state,
            Some(&writer),
            "127.0.0.1:10001",
            Command::ArchiveSession {
                session_id: "p-live".into(),
                archived: false,
            },
        )
        .await;
        assert!(
            matches!(res_b, RpcResult::Err(ref err) if err.code == ErrorCode::Forbidden),
            "读写 Link 不得借未归档父会话取消归档复活旧版 Auto 子会话，实际: {res_b:?}"
        );
        assert!(
            state
                .sessions
                .get_session("c-legacy-auto")
                .await
                .map_err(|e| e.to_string())?
                .archived
        );

        // 正例 1：p-live 本身是未归档 Ask 且仅挂已归档旧子，改名仍应放行。
        let rename_ok = router::dispatch(
            &state,
            Some(&writer),
            "127.0.0.1:10001",
            Command::RenameSession {
                session_id: "p-live".into(),
                title: "重命名后".into(),
            },
        )
        .await;
        assert!(matches!(rename_ok, RpcResult::Ok(_)));

        // 正例 2：纯 Ask 已归档家族仍允许读写 Link 正常恢复。
        let restore_ask = router::dispatch(
            &state,
            Some(&writer),
            "127.0.0.1:10001",
            Command::ArchiveSession {
                session_id: "p-ask-only".into(),
                archived: false,
            },
        )
        .await;
        assert!(matches!(restore_ask, RpcResult::Ok(_)));
        assert!(
            !state
                .sessions
                .get_session("c-ask-only")
                .await
                .map_err(|e| e.to_string())?
                .archived
        );
        Ok(())
    }
}
