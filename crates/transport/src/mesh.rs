//! 统一客户端多传输拨号器：根据 `Endpoint` 类型自动路由局域网直连或远程 WSS 中继，全程 Noise XX 加密。

use async_trait::async_trait;

use crate::lan::connect_lan;
use crate::traits::{Channel, Dialer, Endpoint, TransportError};
use crate::wss::connect_wss;

/// Link 端默认拨号器，透明支持局域网直连与 WSS 中继两端加密通道。
#[derive(Debug, Default, Clone, Copy)]
pub struct MeshDialer;

#[async_trait]
impl Dialer for MeshDialer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        match endpoint {
            Endpoint::LanWs {
                url,
                expected_pub_key,
            } => connect_lan(url, expected_pub_key.as_deref()).await,
            Endpoint::WssRelay {
                relay_url,
                node_id,
                expected_pub_key,
            } => connect_wss(relay_url, node_id, expected_pub_key.as_deref(), None).await,
        }
    }
}
