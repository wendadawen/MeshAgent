//! 本机与同局域网 WebSocket 直连传输实现（占位骨架，由传输子代理完整落地）。

use async_trait::async_trait;

use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};

/// 局域网 WebSocket 传输实现。
#[derive(Debug, Default, Clone)]
pub struct LanTransport;

impl LanTransport {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Transport for LanTransport {
    fn name(&self) -> &'static str {
        "lan"
    }

    async fn connect(&self, _endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        Err(TransportError::Connect("LAN 传输尚未实现".into()))
    }

    async fn listen(&self, _bind_addr: &str) -> Result<Box<dyn Listener>, TransportError> {
        Err(TransportError::Bind("LAN 监听尚未实现".into()))
    }
}
