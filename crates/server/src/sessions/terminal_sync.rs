//! 本机终端会话互通：扫描可导入历史，并生成终端续聊命令。

use mesh_protocol::{ProviderKind, TerminalSessionCandidate};
use mesh_providers::ProviderRegistry;

use crate::sessions::manager::SessionError;

/// 扫描指定厂商本机终端里可导入的历史会话。
pub async fn scan_terminal_sessions(
    providers: &ProviderRegistry,
    kind: ProviderKind,
) -> Result<Vec<TerminalSessionCandidate>, SessionError> {
    let driver = providers
        .get(kind)
        .ok_or_else(|| SessionError::Provider(format!("未注册厂商: {}", kind.as_str())))?;
    driver
        .list_terminal_sessions()
        .await
        .map_err(|err| SessionError::Provider(err.to_string()))
}

/// 生成在本机终端中续聊指定会话的命令。
pub fn resume_command(
    providers: &ProviderRegistry,
    kind: ProviderKind,
    external_id: &str,
    cwd: &str,
) -> Result<String, SessionError> {
    let driver = providers
        .get(kind)
        .ok_or_else(|| SessionError::Provider(format!("未注册厂商: {}", kind.as_str())))?;
    driver
        .resume_command(external_id, cwd)
        .ok_or_else(|| SessionError::Provider("当前厂商未提供终端续聊命令".into()))
}
