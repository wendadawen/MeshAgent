//! 局域网 WebSocket 接入监听器。

use async_trait::async_trait;
use tokio::net::TcpListener;

use crate::traits::{Channel, Listener, TransportError};

use super::channel::LanChannel;

pub(super) struct LanListener {
    listener: TcpListener,
    local_addr: String,
}

impl LanListener {
    pub(super) async fn bind(bind_addr: &str) -> Result<Self, TransportError> {
        let listener = TcpListener::bind(bind_addr)
            .await
            .map_err(|err| TransportError::Bind(err.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| TransportError::Bind(err.to_string()))?
            .to_string();
        Ok(Self {
            listener,
            local_addr,
        })
    }
}

#[async_trait]
impl Listener for LanListener {
    async fn accept(&self) -> Result<Box<dyn Channel>, TransportError> {
        let (stream, peer) = self
            .listener
            .accept()
            .await
            .map_err(|err| TransportError::Io(err.to_string()))?;
        let socket = tokio_tungstenite::accept_async(stream)
            .await
            .map_err(|err| TransportError::Io(err.to_string()))?;
        Ok(Box::new(LanChannel::from_server(socket, peer.to_string())))
    }

    fn local_addr(&self) -> String {
        self.local_addr.clone()
    }
}
