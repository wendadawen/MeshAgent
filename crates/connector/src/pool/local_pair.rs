//! 本机回环一键直连配对：复用公钥钉扎的加密传输向本机 Hub 发送 `Command::PairLocalHost`。

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ErrorPayload, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Channel, Dialer, Endpoint};

use crate::traits::{ConnectionState, ConnectorError, HubConfig, NetworkMode};

use super::HubPool;

const LOCAL_PAIR_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// 本机一键配对按 `hub_id` 防重入守卫：退出或取消时自动释放。
pub(crate) struct LocalPairGuard {
    in_flight: Arc<StdMutex<HashSet<String>>>,
    hub_id: String,
}

impl LocalPairGuard {
    fn acquire(
        in_flight: &Arc<StdMutex<HashSet<String>>>,
        hub_id: &str,
    ) -> Result<Self, ConnectorError> {
        let inserted = in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(hub_id.to_owned());
        if !inserted {
            return Err(ConnectorError::Remote(ErrorPayload::new(
                ErrorCode::RateLimited,
                "正在配对该 Hub，请稍候",
            )));
        }
        Ok(Self {
            in_flight: Arc::clone(in_flight),
            hub_id: hub_id.to_owned(),
        })
    }
}

impl Drop for LocalPairGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.hub_id);
    }
}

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
    ) -> Result<(HubConfig, LocalPairGuard), ConnectorError> {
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
        let guard = LocalPairGuard::acquire(&self.local_pairing, &node_id)?;
        match self.state(&node_id).await {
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
        let token = pair_local_once(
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
            .map(|(hub, _guard)| hub)
    }

    #[cfg(test)]
    pub(crate) fn acquire_local_pair_for_test(
        &self,
        hub_id: &str,
    ) -> Result<LocalPairGuard, ConnectorError> {
        LocalPairGuard::acquire(&self.local_pairing, hub_id)
    }
}

async fn pair_local_once(
    dialer: Arc<dyn Dialer>,
    lan_url: &str,
    pub_key: &str,
    secret: &str,
    link_name: &str,
    handshake_timeout: Duration,
) -> Result<String, ConnectorError> {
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
    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
    res
}

async fn exchange_local_pair(
    channel: &dyn Channel,
    secret: &str,
    link_name: &str,
    handshake_timeout: Duration,
) -> Result<String, ConnectorError> {
    let hello = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: None,
        since_seq: None,
    };
    send_json(channel, &hello, handshake_timeout).await?;
    match recv_frame(channel, handshake_timeout).await? {
        ServerFrame::Welcome {
            protocol_version, ..
        } => crate::conn::verify_protocol_version(protocol_version)
            .map_err(ConnectorError::Remote)?,
        ServerFrame::Rejected { error } => return Err(ConnectorError::Remote(error)),
        _ => return Err(ConnectorError::Transport("本机配对握手响应无效".into())),
    }
    let req = ClientFrame::Request {
        id: 1,
        command: Command::PairLocalHost {
            secret: secret.to_owned(),
            link_name: link_name.to_owned(),
        },
    };
    let deadline = tokio::time::Instant::now() + LOCAL_PAIR_RPC_TIMEOUT;
    send_json(channel, &req, LOCAL_PAIR_RPC_TIMEOUT).await?;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(ConnectorError::Timeout("本机配对超时".into()));
        }
        match recv_frame(channel, remain).await? {
            ServerFrame::Response { id: 1, result } => match result {
                RpcResult::Ok(reply) => match *reply {
                    Reply::Paired { token } => return Ok(token),
                    _ => return Err(ConnectorError::Transport("本机配对返回了意外响应".into())),
                },
                RpcResult::Err(err) => return Err(ConnectorError::Remote(err)),
            },
            ServerFrame::Rejected { error } => return Err(ConnectorError::Remote(error)),
            _ => continue,
        }
    }
}

async fn send_json(
    channel: &dyn Channel,
    frame: &ClientFrame,
    timeout: Duration,
) -> Result<(), ConnectorError> {
    let bytes = serde_json::to_vec(frame)
        .map_err(|err| ConnectorError::Transport(format!("编码本机配对帧失败: {err}")))?;
    tokio::time::timeout(timeout, channel.send(bytes))
        .await
        .map_err(|_| ConnectorError::Timeout("发送本机配对请求超时".into()))?
        .map_err(|err| ConnectorError::Transport(err.to_string()))
}

async fn recv_frame(
    channel: &dyn Channel,
    timeout: Duration,
) -> Result<ServerFrame, ConnectorError> {
    let bytes = tokio::time::timeout(timeout, channel.recv())
        .await
        .map_err(|_| ConnectorError::Timeout("等待本机配对响应超时".into()))?
        .map_err(|err| ConnectorError::Transport(err.to_string()))?
        .ok_or_else(|| ConnectorError::Transport("本机配对期间连接被关闭".into()))?;
    serde_json::from_slice(&bytes)
        .map_err(|err| ConnectorError::Transport(format!("解码本机配对帧失败: {err}")))
}

#[cfg(test)]
#[path = "local_pair_tests.rs"]
mod tests;
