//! 本机回环一键直连配对：复用公钥钉扎的加密传输向本机 Hub 发送 `Command::PairLocalHost`。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ErrorPayload, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Channel, Dialer, Endpoint};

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
        if matches!(
            self.state(&node_id).await,
            Some(ConnectionState::Connected { .. })
        ) {
            return Err(ConnectorError::Remote(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "已连接该 Hub，无需重复配对",
            )));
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
        Ok(HubConfig {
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
        })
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
        ServerFrame::Welcome { .. } => {}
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
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mesh_protocol::ServerInfo;
    use mesh_transport::TransportError;
    use tokio::sync::{Mutex as AsyncMutex, mpsc};

    struct MemChannel {
        tx: mpsc::UnboundedSender<Vec<u8>>,
        rx: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    }

    #[async_trait]
    impl Channel for MemChannel {
        async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
            self.tx.send(frame).map_err(|_| TransportError::Closed)
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            Ok(self.rx.lock().await.recv().await)
        }
        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn peer_label(&self) -> String {
            "local-pair-test".into()
        }
    }

    fn mem_pair() -> (MemChannel, MemChannel) {
        let (a_tx, a_rx) = mpsc::unbounded_channel();
        let (b_tx, b_rx) = mpsc::unbounded_channel();
        (
            MemChannel {
                tx: a_tx,
                rx: AsyncMutex::new(b_rx),
            },
            MemChannel {
                tx: b_tx,
                rx: AsyncMutex::new(a_rx),
            },
        )
    }

    struct SingleDialer(
        std::sync::Mutex<Option<Box<dyn Channel>>>,
        std::sync::Mutex<Option<Endpoint>>,
    );

    #[async_trait]
    impl Dialer for SingleDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            *self.1.lock().unwrap() = Some(endpoint.clone());
            self.0
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| TransportError::Connect("used".into()))
        }
    }

    #[test]
    fn loopback_ws_url_rejects_non_loopback_and_wss() {
        for ok in [
            "ws://127.0.0.1:39771/ws",
            "WS://127.0.0.2:8080/ws",
            "ws://[::1]:39771/ws",
            "ws://[::ffff:127.0.0.1]:39771/ws",
            "ws://localhost:39771/ws",
        ] {
            assert!(is_loopback_ws_url(ok), "应允许 {ok}");
        }
        for bad in [
            "wss://127.0.0.1:39771/ws",
            "ws://10.0.0.2:39771/ws",
            "ws://192.168.1.5:39771/ws",
            "ws://user@127.0.0.1:39771/ws",
            "ws://127.0.0.1:0/ws",
            "ws://example.com:39771/ws",
            "http://127.0.0.1:39771/ws",
        ] {
            assert!(!is_loopback_ws_url(bad), "应拒绝 {bad}");
        }
    }

    #[tokio::test]
    async fn pair_local_pins_pub_key_and_returns_hub_config() {
        let (client_ch, server_ch) = mem_pair();
        let dialer = Arc::new(SingleDialer(
            std::sync::Mutex::new(Some(Box::new(client_ch))),
            std::sync::Mutex::new(None),
        ));
        let pool = HubPool::new(dialer.clone());

        let server = tokio::spawn(async move {
            let hello: ClientFrame =
                serde_json::from_slice(&server_ch.recv().await.unwrap().unwrap()).unwrap();
            assert!(matches!(hello, ClientFrame::Hello { token: None, .. }));
            let welcome = ServerFrame::Welcome {
                protocol_version: PROTOCOL_VERSION,
                server: ServerInfo {
                    node_id: "node-1".into(),
                    name: "本机".into(),
                    version: "0.1.0".into(),
                    platform: "macos".into(),
                    data_dir: "/tmp".into(),
                    log_path: String::new(),
                },
                link: None,
                latest_seq: 0,
            };
            server_ch
                .send(serde_json::to_vec(&welcome).unwrap())
                .await
                .unwrap();

            let req: ClientFrame =
                serde_json::from_slice(&server_ch.recv().await.unwrap().unwrap()).unwrap();
            match req {
                ClientFrame::Request {
                    id: 1,
                    command: Command::PairLocalHost { secret, link_name },
                } => {
                    assert_eq!(secret, "sec-123");
                    assert_eq!(link_name, "MacBook");
                }
                other => panic!("unexpected frame: {other:?}"),
            }
            let resp = ServerFrame::Response {
                id: 1,
                result: RpcResult::Ok(Box::new(Reply::Paired {
                    token: "tok-abc".into(),
                })),
            };
            server_ch
                .send(serde_json::to_vec(&resp).unwrap())
                .await
                .unwrap();
        });

        let cfg = pool
            .pair_local(
                "演示 Hub",
                "node-1",
                "pub-key-b64",
                "ws://127.0.0.1:39771/ws",
                "sec-123",
                "MacBook",
            )
            .await
            .expect("本机配对应成功");
        server.await.unwrap();

        assert_eq!(cfg.hub_id, "node-1");
        assert_eq!(cfg.name, "演示 Hub");
        assert_eq!(cfg.lan_urls, vec!["ws://127.0.0.1:39771/ws"]);
        assert_eq!(cfg.relay_url, None);
        assert_eq!(cfg.hub_pub_key.as_deref(), Some("pub-key-b64"));
        assert_eq!(cfg.token.as_deref(), Some("tok-abc"));
        let dialed = dialer.1.lock().unwrap().take().unwrap();
        assert!(matches!(
            dialed,
            Endpoint::LanWs {
                expected_pub_key: Some(pk),
                ..
            } if pk == "pub-key-b64"
        ));
    }
}
