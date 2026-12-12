//! 一次性配对兑换连接：独立于连接池槽位与广播流，天然取消安全，不污染 `HubPool` 与全局事件流。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ErrorPayload, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Channel, Endpoint, Transport, TransportError};

use crate::conn::routes::build_endpoints;
use crate::conn::session::LAN_FALLBACK_PROBE;
use crate::traits::{ConnectionVia, ConnectorError, HubConfig};

/// 单次配对兑换总超时（覆盖 LAN 快速探测 + WSS 中继握手 + 兑换往返）。
const PAIR_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// 临时连上目标 Hub 兑换一次性配对码，成功后立即关闭通道并返回带凭证的 `HubConfig`。
pub(crate) async fn redeem_pairing_once(
    transport: Arc<dyn Transport>,
    config: &HubConfig,
    code: &str,
    link_name: &str,
    handshake_timeout: Duration,
) -> Result<String, ConnectorError> {
    let channel = dial_once(transport, config, handshake_timeout).await?;
    let res = exchange_code(channel.as_ref(), code, link_name, handshake_timeout).await;
    let _ = channel.close().await;
    res
}

async fn dial_once(
    transport: Arc<dyn Transport>,
    config: &HubConfig,
    handshake_timeout: Duration,
) -> Result<Box<dyn Channel>, ConnectorError> {
    let candidates = build_endpoints(config);
    if candidates.is_empty() {
        return Err(ConnectorError::Transport("未配置可用连接地址".into()));
    }
    let mut groups: Vec<(ConnectionVia, Vec<Endpoint>)> = Vec::new();
    for (via, endpoint) in candidates {
        if let Some((last_via, list)) = groups.last_mut()
            && *last_via == via
        {
            list.push(endpoint);
        } else {
            groups.push((via, vec![endpoint]));
        }
    }
    let total = groups.len();
    let mut key_mismatch: Option<String> = None;
    let mut last_err = String::from("建立连接超时");
    for (idx, (via, endpoints)) in groups.into_iter().enumerate() {
        let has_more = idx + 1 < total;
        let limit = if matches!(via, ConnectionVia::Lan) && has_more {
            handshake_timeout.min(LAN_FALLBACK_PROBE)
        } else {
            handshake_timeout
        };
        let mut tasks = tokio::task::JoinSet::new();
        for endpoint in endpoints {
            let t = Arc::clone(&transport);
            tasks.spawn(async move { t.connect(&endpoint).await });
        }
        let deadline = tokio::time::sleep(limit);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    tasks.abort_all();
                    break;
                }
                next = tasks.join_next() => {
                    let Some(joined) = next else { break; };
                    match joined {
                        Ok(Ok(ch)) => {
                            tasks.abort_all();
                            return Ok(ch);
                        }
                        Ok(Err(TransportError::PublicKeyMismatch(detail))) => {
                            key_mismatch = Some(detail.clone());
                            last_err = detail;
                        }
                        Ok(Err(err)) => {
                            last_err = err.to_string();
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }
    if let Some(detail) = key_mismatch {
        return Err(ConnectorError::Remote(ErrorPayload::new(
            ErrorCode::HubKeyMismatch,
            detail,
        )));
    }
    Err(ConnectorError::Transport(last_err))
}

async fn exchange_code(
    channel: &dyn Channel,
    code: &str,
    link_name: &str,
    handshake_timeout: Duration,
) -> Result<String, ConnectorError> {
    let hello = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: None,
        since_seq: None,
    };
    send_json(channel, &hello).await?;
    let welcome = recv_frame(channel, handshake_timeout).await?;
    match welcome {
        ServerFrame::Welcome { .. } => {}
        ServerFrame::Rejected { error } => return Err(ConnectorError::Remote(error)),
        _ => return Err(ConnectorError::Transport("配对握手响应无效".into())),
    }

    let req = ClientFrame::Request {
        id: 1,
        command: Command::RedeemPairingCode {
            code: code.to_owned(),
            link_name: link_name.to_owned(),
        },
    };
    send_json(channel, &req).await?;
    let deadline = tokio::time::Instant::now() + PAIR_RPC_TIMEOUT;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(ConnectorError::Timeout(config_timeout_label()));
        }
        match recv_frame(channel, remain).await? {
            ServerFrame::Response { id: 1, result } => match result {
                RpcResult::Ok(reply) => match *reply {
                    Reply::Paired { token, .. } => return Ok(token),
                    other => {
                        return Err(ConnectorError::Transport(format!(
                            "配对返回了意外结果: {other:?}"
                        )));
                    }
                },
                RpcResult::Err(err) => return Err(ConnectorError::Remote(err)),
            },
            ServerFrame::Rejected { error } => return Err(ConnectorError::Remote(error)),
            _ => continue,
        }
    }
}

fn config_timeout_label() -> String {
    "配对兑换超时".into()
}

async fn send_json(channel: &dyn Channel, frame: &ClientFrame) -> Result<(), ConnectorError> {
    let bytes = serde_json::to_vec(frame)
        .map_err(|err| ConnectorError::Transport(format!("编码配对帧失败: {err}")))?;
    channel
        .send(bytes)
        .await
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
