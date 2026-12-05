//! 客户端网络入口层：承接 `Transport` 连接、鉴权配对、指令分发与基于 `seq` 的实时事件推送。

pub mod auth;
pub mod router;
pub mod stream;

use std::path::PathBuf;
use std::sync::Arc;

use mesh_providers::ProviderRegistry;
use mesh_transport::Transport;

use crate::storage::Store;
use crate::workspace::FileSystem;
use crate::{ServerError, ServerHandle};

/// 网关启动配置。
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub bind_addr: String,
    pub data_dir: PathBuf,
    pub node_name: String,
}

/// 启动网关并监听连接（占位骨架，由服务端核心子代理完整落地）。
pub async fn serve(
    _config: GatewayConfig,
    _transport: Arc<dyn Transport>,
    _store: Arc<dyn Store>,
    _fs: Arc<dyn FileSystem>,
    _providers: Arc<ProviderRegistry>,
) -> Result<ServerHandle, ServerError> {
    Err(ServerError::Runtime("网关服务尚未实现".into()))
}
