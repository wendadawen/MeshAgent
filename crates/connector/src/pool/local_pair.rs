//! 本机回环一键直连配对：复用公钥钉扎的加密传输向本机 Hub 发送 `Command::PairLocalHost`。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;

use mesh_protocol::{Command, ErrorCode, ErrorPayload};
use mesh_transport::{Channel, Dialer, Endpoint};

use crate::conn::pair::{exchange_pairing_command, handshake_pairing};
use crate::traits::{ConnectionState, ConnectorError, HubConfig, NetworkMode};

use super::HubPool;

const LOCAL_PAIR_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// 校验地址严格为 `ws://<loopback>:<port>[/path]`，防止本机私钥误发往非回环主机。
pub(crate) fn is_loopback_ws_url(raw: &str) -> bool {
    let url = raw.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("ws") {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Ok(addr) = authority.parse::<SocketAddr>() {
        return addr.port() != 0 && addr.ip().to_canonical().is_loopback();
    }
    if let Some(port_str) = authority
        .strip_prefix("localhost:")
        .or_else(|| authority.strip_prefix("LOCALHOST:"))
    {
        return port_str.parse::<u16>().is_ok_and(|p| p != 0);
    }
    false
}

impl HubPool {
    /// 凭同机私有目录密钥向本机回环 Hub 发起公钥钉扎握手并换取平等的 Link 凭证（持防重入守卫直至调用方完成落盘）。
    pub(crate) async fn pair_local_guarded(
        &self,
        name: &str,
        node_id: &str,
        hub_pub_key: &str,
        lan_url: &str,
        secret: &str,
        link_name: &str,
    ) -> Result<(HubConfig, OwnedMutexGuard<()>, Box<dyn Channel>), ConnectorError> {
        let node_id = node_id.trim().to_owned();
        if node_id.is_empty() {
            return Err(ConnectorError::InvalidPairingCode("缺少本机 Hub ID".into()));
        }
        let pub_key = hub_pub_key.trim().to_owned();
        if pub_key.is_empty() {
            return Err(ConnectorError::InvalidPairingCode(
                "缺少本机 Hub 公钥".into(),
            ));
        }
        let url = lan_url.trim().to_owned();
        if !is_loopback_ws_url(&url) {
            return Err(ConnectorError::InvalidPairingCode(
                "本机一键配对仅允许 ws:// 回环地址".into(),
            ));
        }
        let secret = secret.trim();
        if secret.is_empty() {
            return Err(ConnectorError::InvalidPairingCode(
                "缺少本机配对密钥".into(),
            ));
        }
        let guard = self.lock_pair(&node_id).await?;
        let (token, channel) = pair_local_once(
            Arc::clone(&self.dialer),
            &url,
            &pub_key,
            secret,
            link_name,
            self.timing.handshake_timeout,
        )
        .await?;
        let display_name = name.trim();
        Ok((
            HubConfig {
                hub_id: node_id,
                name: if display_name.is_empty() {
                    "本机 Hub".to_owned()
                } else {
                    display_name.to_owned()
                },
                lan_urls: vec![url],
                relay_url: None,
                hub_pub_key: Some(pub_key),
                token: Some(token),
                network_mode: NetworkMode::default(),
            },
            guard,
            channel,
        ))
    }

    /// 凭同机私有目录密钥向本机回环 Hub 发起公钥钉扎握手并换取平等的 Link 凭证。
    pub async fn pair_local(
        &self,
        name: &str,
        node_id: &str,
        hub_pub_key: &str,
        lan_url: &str,
        secret: &str,
        link_name: &str,
    ) -> Result<HubConfig, ConnectorError> {
        self.pair_local_guarded(name, node_id, hub_pub_key, lan_url, secret, link_name)
            .await
            .map(|(hub, _, _)| hub)
    }

    /// 同一节点的两种配对共用槽位锁，直到凭证保存完毕。兑换后不再按旧连接状态丢弃结果。
    pub(crate) async fn lock_pair(
        &self,
        node_id: &str,
    ) -> Result<OwnedMutexGuard<()>, ConnectorError> {
        let guard = self.hub_mutex(node_id).try_lock_owned().map_err(|_| {
            ConnectorError::Remote(ErrorPayload::new(
                ErrorCode::RateLimited,
                "正在操作该 Hub，请稍候",
            ))
        })?;
        match self.state(node_id).await {
            Some(ConnectionState::Connected { .. }) => {
                return Err(ConnectorError::Remote(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "已连接该 Hub，无需重复配对",
                )));
            }
            Some(ConnectionState::Connecting) => {
                return Err(ConnectorError::Remote(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "正在连接该 Hub，请稍候",
                )));
            }
            _ => {}
        }
        Ok(guard)
    }
}

async fn pair_local_once(
    dialer: Arc<dyn Dialer>,
    lan_url: &str,
    pub_key: &str,
    secret: &str,
    link_name: &str,
    handshake_timeout: Duration,
) -> Result<(String, Box<dyn Channel>), ConnectorError> {
    let endpoint = Endpoint::LanWs {
        url: lan_url.to_owned(),
        expected_pub_key: Some(pub_key.to_owned()),
    };
    let channel = tokio::time::timeout(handshake_timeout, dialer.connect(&endpoint))
        .await
        .map_err(|_| ConnectorError::Timeout(format!("无法连接本机 Hub: {lan_url}")))?
        .map_err(|err| match err {
            mesh_transport::TransportError::PublicKeyMismatch(detail) => {
                ConnectorError::Remote(ErrorPayload::new(ErrorCode::HubKeyMismatch, detail))
            }
            other => ConnectorError::Transport(other.to_string()),
        })?;
    let res = exchange_local_pair(channel.as_ref(), secret, link_name, handshake_timeout).await;
    Ok((res?, channel))
}

async fn exchange_local_pair(
    channel: &dyn Channel,
    secret: &str,
    link_name: &str,
    handshake_timeout: Duration,
) -> Result<String, ConnectorError> {
    handshake_pairing(channel, handshake_timeout).await?;
    exchange_pairing_command(
        channel,
        Command::PairLocalHost {
            secret: secret.to_owned(),
            link_name: link_name.to_owned(),
        },
        LOCAL_PAIR_RPC_TIMEOUT,
    )
    .await
}

#[cfg(test)]
#[path = "local_pair_tests.rs"]
mod tests;
