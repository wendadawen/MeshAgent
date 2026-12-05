//! 本机终端会话互通辅助（导入终端历史会话、生成终端续聊命令，由服务端核心子代理落地）。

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
