//! 统一多传输分发器：根据 `Endpoint` 类型自动路由局域网直连或远程 WSS 中继，全程 Noise XX 加密。

use async_trait::async_trait;

use crate::crypto::NoiseKeypair;
use crate::lan::LanTransport;
use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};
use crate::wss::WssTransport;

/// Link 端默认传输实现，透明支持局域网与 WSS 中继两端加密通道。
#[derive(Debug, Clone)]
pub struct MeshTransport {
    lan: LanTransport,
    wss: WssTransport,
}

impl Default for MeshTransport {
    fn default() -> Self {
        Self::client()
    }
}

impl MeshTransport {
    /// 创建客户端统一传输器（每次连接自动生成临时 Noise 密钥对并校验 Hub 公钥）。
    pub fn client() -> Self {
        Self {
            lan: LanTransport::encrypted(None),
            wss: WssTransport::client(None),
        }
    }

    /// 使用指定静态密钥对创建客户端传输器。
    pub fn client_with_keypair(keypair: NoiseKeypair) -> Self {
        Self {
            lan: LanTransport::encrypted(Some(keypair.clone())),
            wss: WssTransport::client(Some(keypair)),
        }
    }
}

#[async_trait]
impl Transport for MeshTransport {
    fn name(&self) -> &'static str {
        "mesh"
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        match endpoint {
            Endpoint::LanWs { .. } => self.lan.connect(endpoint).await,
            Endpoint::WssRelay { .. } => self.wss.connect(endpoint).await,
        }
    }

    async fn listen(&self, bind_addr: &str) -> Result<Box<dyn Listener>, TransportError> {
        self.lan.listen(bind_addr).await
    }
}
