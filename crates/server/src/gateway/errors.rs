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
            SessionError::Workspace(detail) => Self::new(ErrorCode::Workspace, detail),
            SessionError::Storage(detail) => Self::new(ErrorCode::Storage, detail),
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
            AuthError::RateLimited => Self::new(ErrorCode::Transport, error.to_string()),
            AuthError::Invalid(detail) => Self::new(ErrorCode::InvalidInput, detail),
            AuthError::NotFound(detail) => Self::new(ErrorCode::NotFound, detail),
            AuthError::Unauthorized => ErrorCode::Unauthorized.into(),
            AuthError::SelfRevoke => Self::new(ErrorCode::InvalidInput, error.to_string()),
            AuthError::LastAdmin => ErrorCode::LastAdmin.into(),
            AuthError::Storage(detail) => Self::new(ErrorCode::Storage, detail),
        }
    }
}

impl From<SettingsError> for ErrorPayload {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Invalid(detail) => Self::new(ErrorCode::InvalidInput, detail),
            SettingsError::Storage(error) => error.into(),
        }
    }
}

impl From<StoreError> for ErrorPayload {
    fn from(error: StoreError) -> Self {
        Self::new(ErrorCode::Storage, error.to_string())
    }
}

impl From<WorkspaceError> for ErrorPayload {
    fn from(error: WorkspaceError) -> Self {
        match error {
            WorkspaceError::NotFound(path) => Self::new(ErrorCode::PathNotFound, path),
            WorkspaceError::InvalidPath(detail) => Self::new(ErrorCode::InvalidInput, detail),
            WorkspaceError::Io(detail) => Self::new(ErrorCode::Workspace, detail),
            WorkspaceError::Git(detail) => Self::new(ErrorCode::Workspace, detail),
            WorkspaceError::BrowserConnection(detail) => {
                Self::new(ErrorCode::BrowserConnection, detail)
            }
        }
    }
}
