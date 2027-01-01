//! 一次性配对兑换连接：独立于连接池槽位与广播流，天然取消安全，不污染 `HubPool` 与全局事件流。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ErrorPayload, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Channel, Dialer};

use super::ConnTiming;
use crate::conn::routes::{DialError, dial_candidates_with_head_start, dial_relay_candidates};
use crate::traits::{ConnectionVia, ConnectorError, HubConfig, NetworkMode};

/// 配对命令发送到收到兑换响应的时限。
const PAIR_RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// 自动模式且有中继兜底时，局域网 `Hello -> Welcome` 握手快速回退上限。
const PAIR_LAN_HANDSHAKE_CAP: Duration = Duration::from_secs(3);

fn map_dial_err(err: DialError) -> ConnectorError {
    match err {
        DialError::NoEndpoints => ConnectorError::Transport("未配置可用连接地址".into()),
        DialError::KeyMismatch(detail) => {
            ConnectorError::Remote(ErrorPayload::new(ErrorCode::HubKeyMismatch, detail))
        }
        DialError::Timeout(msg) => ConnectorError::Timeout(msg),
        DialError::Transient(msg) => ConnectorError::Transport(msg),
        DialError::Cancelled => ConnectorError::Transport("配对已取消".into()),
    }
}

/// 兑换成功后保留固定公钥的加密通道，供本地保存成功后确认。
/// 若自动模式下局域网在 `Hello -> Welcome` 阶段黑洞超时（尚未发送一次性配对码），立即回退健康中继。
pub(crate) async fn redeem_pairing_once(
    dialer: Arc<dyn Dialer>,
    config: &HubConfig,
    code: &str,
    link_name: &str,
    timing: ConnTiming,
) -> Result<(String, Box<dyn Channel>), ConnectorError> {
    let handshake_timeout = timing.handshake_timeout;
    let has_relay_fallback = config.network_mode == NetworkMode::Auto
        && config
            .relay_url
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
    let (channel, via) = dial_candidates_with_head_start(
        &dialer,
        config,
        handshake_timeout,
        timing.lan_head_start,
        false,
        None,
    )
    .await
    .map_err(map_dial_err)?;
    let hs_timeout = if via == ConnectionVia::Lan && has_relay_fallback {
        handshake_timeout.min(PAIR_LAN_HANDSHAKE_CAP)
    } else {
        handshake_timeout
    };
    let active = match handshake_pairing(channel.as_ref(), hs_timeout).await {
        Ok(()) => channel,
        Err(err @ ConnectorError::Remote(_)) => {
            let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
            return Err(err);
        }
        Err(lan_err) if via == ConnectionVia::Lan && has_relay_fallback => {
            tracing::debug!("配对局域网握手失败，回退中继重试: {lan_err}");
            let _ = tokio::time::timeout(Duration::from_millis(200), channel.close()).await;
            let (relay_ch, _) = dial_relay_candidates(&dialer, config, handshake_timeout, None)
                .await
                .map_err(map_dial_err)?;
            if let Err(err) = handshake_pairing(relay_ch.as_ref(), handshake_timeout).await {
                let _ = tokio::time::timeout(Duration::from_secs(1), relay_ch.close()).await;
                return Err(err);
            }
            relay_ch
        }
        Err(err) => {
            let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
            return Err(err);
        }
    };
    let res = exchange_pairing_command(
        active.as_ref(),
        Command::RedeemPairingCode {
            code: code.to_owned(),
            link_name: link_name.to_owned(),
        },
        PAIR_RPC_TIMEOUT,
    )
    .await;
    Ok((res?, active))
}

/// 在临时配对通道上完成 `Hello -> Welcome` 匿名握手并校验协议版本。
pub(crate) async fn handshake_pairing(
    channel: &dyn Channel,
    handshake_timeout: Duration,
) -> Result<(), ConnectorError> {
    let hello = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: None,
        since_seq: None,
    };
    send_json(channel, &hello, handshake_timeout).await?;
    let welcome = recv_frame(channel, handshake_timeout).await?;
    match welcome {
        ServerFrame::Welcome {
            protocol_version, ..
        } => super::verify_protocol_version(protocol_version).map_err(ConnectorError::Remote),
        ServerFrame::Rejected { error } => Err(ConnectorError::Remote(error)),
        _ => Err(ConnectorError::Transport("配对握手响应无效".into())),
    }
}

/// 在已握手的临时配对通道上发送配对命令并等待 `Reply::Paired { token }`。
pub(crate) async fn exchange_pairing_command(
    channel: &dyn Channel,
    command: Command,
    rpc_timeout: Duration,
) -> Result<String, ConnectorError> {
    let req = ClientFrame::Request { id: 1, command };
    let deadline = tokio::time::Instant::now() + rpc_timeout;
    send_json(channel, &req, rpc_timeout).await?;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(ConnectorError::Timeout("配对兑换超时".into()));
        }
        match recv_frame(channel, remain).await? {
            ServerFrame::Response { id: 1, result } => match result {
                RpcResult::Ok(reply) => match *reply {
                    Reply::Paired { token } => return Ok(token),
                    other => {
                        tracing::warn!("配对返回了意外响应: {other:?}");
                        return Err(ConnectorError::Transport("配对返回了意外响应".into()));
                    }
                },
                RpcResult::Err(err) => return Err(ConnectorError::Remote(err)),
            },
            ServerFrame::Rejected { error } => return Err(ConnectorError::Remote(error)),
            _ => continue,
        }
    }
}

/// 在原配对通道发送落盘回执。若此时断线，下一次正常鉴权仍可确认凭证。
pub(crate) async fn confirm_saved(
    channel: Box<dyn Channel>,
    token: String,
    previous_token: Option<String>,
) {
    let frame = ClientFrame::PairingSaved {
        token,
        previous_token,
    };
    if let Err(err) = send_json(channel.as_ref(), &frame, Duration::from_secs(2)).await {
        tracing::warn!("配对凭证已保存，发送确认失败: {err}");
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
}

async fn send_json(
    channel: &dyn Channel,
    frame: &ClientFrame,
    timeout: Duration,
) -> Result<(), ConnectorError> {
    let bytes = serde_json::to_vec(frame)
        .map_err(|err| ConnectorError::Transport(format!("编码配对帧失败: {err}")))?;
    tokio::time::timeout(timeout, channel.send(bytes))
        .await
        .map_err(|_| ConnectorError::Timeout("发送配对请求超时".into()))?
        .map_err(|err| ConnectorError::Transport(err.to_string()))
}

async fn recv_frame(
    channel: &dyn Channel,
    timeout: Duration,
) -> Result<ServerFrame, ConnectorError> {
    let bytes = tokio::time::timeout(timeout, channel.recv())
        .await
        .map_err(|_| ConnectorError::Timeout("配对等待响应超时".into()))?
        .map_err(|err| ConnectorError::Transport(err.to_string()))?
        .ok_or_else(|| ConnectorError::Transport("配对期间连接被对端关闭".into()))?;
    serde_json::from_slice(&bytes)
        .map_err(|err| ConnectorError::Transport(format!("解码配对帧失败: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::test_harness::{SendGateMode, lan_config, mock_pair};
    use async_trait::async_trait;
    use mesh_transport::{Endpoint, TransportError};
    use tokio::sync::oneshot;

    #[tokio::test(start_paused = true)]
    async fn mobile_pair_waits_for_second_discovery_round() {
        use crate::conn::test_harness::{auto_config, finish_hello};
        struct Discovery(
            ReadyDialer,
            std::sync::atomic::AtomicBool,
            tokio::sync::Notify,
        );
        #[async_trait]
        impl Dialer for Discovery {
            async fn connect(
                &self,
                endpoint: &Endpoint,
            ) -> Result<Box<dyn Channel>, TransportError> {
                match endpoint {
                    Endpoint::LanWs { url, .. } if url.contains("192.168.2.3") => {
                        self.0.connect(endpoint).await
                    }
                    Endpoint::LanWs { .. } => Err(TransportError::Connect("旧地址".into())),
                    Endpoint::WssRelay { .. } => {
                        self.1.store(true, std::sync::atomic::Ordering::SeqCst);
                        self.0.connect(endpoint).await
                    }
                }
            }
            async fn discover_lan_urls(&self, _: &str, _: Duration) -> Vec<String> {
                tokio::time::timeout(Duration::from_millis(400), self.2.notified())
                    .await
                    .unwrap();
                vec!["ws://192.168.2.3:1/ws".into()]
            }
        }
        let (ch, mut peer) = mock_pair("lan");
        let d = Arc::new(Discovery(
            ReadyDialer(std::sync::Mutex::new(Some(ch))),
            Default::default(),
            Default::default(),
        ));
        let server = async {
            tokio::time::advance(Duration::from_millis(380)).await;
            tokio::task::yield_now().await;
            d.2.notify_one();
            finish_hello(&mut peer, 0).await;
            let _ = peer.next_frame().await;
            peer.send(&ServerFrame::Response {
                id: 1,
                result: RpcResult::Ok(Box::new(Reply::Paired { token: "ok".into() })),
            });
        };
        let cfg = auto_config(NetworkMode::Auto);
        let timing = crate::conn::ConnTiming::for_profile(crate::conn::ConnectionProfile::Mobile);
        let (res, _) = tokio::join!(biased;
            redeem_pairing_once(d.clone(), &cfg, "code", "手机", timing),
            server
        );
        assert_eq!(res.unwrap().0, "ok");
        assert!(!d.1.load(std::sync::atomic::Ordering::SeqCst));
    }

    struct HangingDialer;

    #[async_trait]
    impl Dialer for HangingDialer {
        async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            std::future::pending().await
        }
    }

    struct ReadyDialer(std::sync::Mutex<Option<Box<dyn Channel>>>);

    #[async_trait]
    impl Dialer for ReadyDialer {
        async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            self.0
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| TransportError::Connect("used".into()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dial_timeout_maps_to_timeout_error_and_stalled_send_json_times_out() {
        let err = redeem_pairing_once(
            Arc::new(HangingDialer),
            &lan_config(),
            "code",
            "Mac",
            ConnTiming {
                handshake_timeout: Duration::from_millis(50),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("拨号超时应返回 Timeout");
        assert!(matches!(err, ConnectorError::Timeout(_)));

        let (_gate_tx, gate_rx) = oneshot::channel();
        let (ch, _peer) = mock_pair("stalled-send");
        let ch: Box<dyn Channel> = Box::new(ch.with_send_gate(SendGateMode::Any, gate_rx, None));
        let dialer = Arc::new(ReadyDialer(std::sync::Mutex::new(Some(ch))));
        let send_err = redeem_pairing_once(
            dialer,
            &lan_config(),
            "code",
            "Mac",
            ConnTiming {
                handshake_timeout: Duration::from_millis(50),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("发送挂起应触发 send_json 超时");
        assert!(matches!(send_err, ConnectorError::Timeout(_)));
    }

    #[tokio::test]
    async fn pairing_handshake_rejects_protocol_version_mismatch() {
        let (client_ch, mut server_ch) = mock_pair("pair-proto-mismatch");
        let server = tokio::spawn(async move {
            let _ = server_ch.next_frame().await;
            let welcome = ServerFrame::Welcome {
                protocol_version: PROTOCOL_VERSION.wrapping_add(1),
                server: mesh_protocol::ServerInfo {
                    node_id: "node-1".into(),
                    name: "Hub".into(),
                    version: "0.1.0".into(),
                    platform: "macos".into(),
                    data_dir: "/tmp".into(),
                    log_path: String::new(),
                },
                latest_seq: 0,
                link: None,
                lan_addrs: Vec::new(),
            };
            server_ch.send(&welcome);
        });
        let err = handshake_pairing(client_ch.as_ref(), Duration::from_secs(1))
            .await
            .expect_err("协议版本不一致应立即拒绝");
        assert!(matches!(
            err,
            ConnectorError::Remote(ref payload) if payload.code == ErrorCode::ProtocolMismatch
        ));
        server.await.unwrap();
    }
}
