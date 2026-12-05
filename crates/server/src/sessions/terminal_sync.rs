//! 本机终端续聊命令生成。

use mesh_protocol::ProviderKind;
use mesh_providers::ProviderRegistry;

use crate::sessions::manager::SessionError;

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
