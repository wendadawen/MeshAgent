//! 多主机连接池（占位骨架，由传输与连接子代理完整落地）。

use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{Command, Reply};
use mesh_transport::Transport;
use tokio::sync::broadcast;

use crate::traits::{ConnectionState, ConnectorError, HostConfig, HostConnector, HostEvent};

/// 原生端共享多主机连接池。
pub struct HostPool {
    _transport: Arc<dyn Transport>,
    events_tx: broadcast::Sender<HostEvent>,
}

impl HostPool {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            _transport: transport,
            events_tx,
        }
    }
}

#[async_trait]
impl HostConnector for HostPool {
    async fn connect(&self, _config: HostConfig) -> Result<(), ConnectorError> {
        Err(ConnectorError::Transport("连接池尚未实现".into()))
    }

    async fn disconnect(&self, _host_id: &str) -> Result<(), ConnectorError> {
        Ok(())
    }

    async fn state(&self, _host_id: &str) -> Option<ConnectionState> {
        None
    }

    async fn send_command(&self, host_id: &str, _command: Command) -> Result<Reply, ConnectorError> {
        Err(ConnectorError::HostNotFound(host_id.to_owned()))
    }

    fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.events_tx.subscribe()
    }
}
