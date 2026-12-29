//! 领域错误到协议错误码的唯一映射：Hub 只返回错误码与原始说明，界面文案由前端编写。

use mesh_protocol::{ErrorCode, ErrorPayload};

use crate::gateway::auth::AuthError;
use crate::gateway::settings::SettingsError;
use crate::sessions::SessionError;
use crate::storage::StoreError;
use crate::workspace::WorkspaceError;

impl From<SessionError> for ErrorPayload {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::NotFound(detail) => Self::new(ErrorCode::NotFound, detail),
            SessionError::Archived => ErrorCode::SessionArchived.into(),
            SessionError::Busy => ErrorCode::SessionBusy.into(),
            SessionError::Idle => ErrorCode::SessionIdle.into(),
            SessionError::PathNotFound(path) => Self::new(ErrorCode::PathNotFound, path),
            SessionError::Provider(detail) => Self::new(ErrorCode::ProviderUnavailable, detail),
            SessionError::Storage(detail) => {
                tracing::error!("会话存储操作失败: {detail}");
                ErrorCode::Storage.into()
            }
            SessionError::InvalidInput(detail) => Self::new(ErrorCode::InvalidInput, detail),
        }
    }
}

impl From<AuthError> for ErrorPayload {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::PairingInvalid => ErrorCode::PairingCodeInvalid.into(),
            AuthError::PairingExpired => ErrorCode::PairingCodeExpired.into(),
            AuthError::PairingLimit => ErrorCode::PairingCodeLimit.into(),
            AuthError::RateLimited => Self::new(ErrorCode::RateLimited, error.to_string()),
            AuthError::Invalid(detail) => Self::new(ErrorCode::InvalidInput, detail),
            AuthError::Unauthorized => ErrorCode::Unauthorized.into(),
            AuthError::SelfRevoke => Self::new(ErrorCode::Forbidden, error.to_string()),
            AuthError::Storage(detail) => {
                tracing::error!("鉴权存储操作失败: {detail}");
                ErrorCode::Storage.into()
            }
        }
    }
}

impl From<SettingsError> for ErrorPayload {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Invalid(detail) => Self::new(ErrorCode::InvalidInput, detail),
            SettingsError::Auth(error) => error.into(),
            SettingsError::Storage(error) => error.into(),
        }
    }
}

impl From<StoreError> for ErrorPayload {
    fn from(error: StoreError) -> Self {
        tracing::error!("存储操作失败: {error}");
        ErrorCode::Storage.into()
    }
}

impl From<WorkspaceError> for ErrorPayload {
    fn from(error: WorkspaceError) -> Self {
        match error {
            WorkspaceError::NotFound(path) => Self::new(ErrorCode::PathNotFound, path),
            WorkspaceError::TaskNotFound(detail) => Self::new(ErrorCode::NotFound, detail),
            WorkspaceError::FileAccessDenied(detail) => {
                Self::new(ErrorCode::FileAccessDenied, detail)
            }
            WorkspaceError::InvalidPath(detail) => Self::new(ErrorCode::InvalidInput, detail),
            WorkspaceError::Io(detail) => Self::new(ErrorCode::Workspace, detail),
            WorkspaceError::Git(detail) => Self::new(ErrorCode::Workspace, detail),
            WorkspaceError::BrowserConnection(detail) => {
                Self::new(ErrorCode::BrowserConnection, detail)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_errors_strip_raw_sqlx_details_and_align_codes() {
        let store_err = ErrorPayload::from(StoreError::Query(
            "UNIQUE constraint failed: sessions.id".into(),
        ));
        assert_eq!(store_err.code, ErrorCode::Storage);
        assert!(store_err.detail.is_empty());

        let auth_err = ErrorPayload::from(AuthError::Storage("sqlite busy: links".into()));
        assert_eq!(auth_err.code, ErrorCode::Storage);
        assert!(auth_err.detail.is_empty());

        let sess_err = ErrorPayload::from(SessionError::Storage("database is locked".into()));
        assert_eq!(sess_err.code, ErrorCode::Storage);
        assert!(sess_err.detail.is_empty());

        let self_revoke = ErrorPayload::from(AuthError::SelfRevoke);
        assert_eq!(self_revoke.code, ErrorCode::Forbidden);
        assert_eq!(self_revoke.detail, "不能撤销当前正在使用的 Link");

        let task_missing = ErrorPayload::from(WorkspaceError::TaskNotFound("bg-1".into()));
        assert_eq!(task_missing.code, ErrorCode::NotFound);
        assert_eq!(task_missing.detail, "bg-1");
    }
}
