//! 端到端配对、权限拒绝与原始帧验证辅助。
//!
//! 所有已配对连接均经临时 Hub 正常签发和核销一次性配对码建立，不向数据库写入旧角色。

use std::sync::Arc;

use mesh_connector::{ConnectionState, ConnectorError, HubConfig, HubEvent, HubPool};
use mesh_protocol::{
    ClientFrame, Command, ErrorCode, LinkInfo, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Dialer, Endpoint, MeshDialer, PAIRING_PREFIX};
use tokio::sync::broadcast;
use tokio::time::{Instant, timeout};

use super::{CONNECT_TIMEOUT, connect, current_link, rpc};

/// 由已配对端生成一次性配对码，完成真实配对并建立新连接。
pub async fn pair_link(
    issuer: &HubPool,
    issuer_hub: &str,
    ws_url: &str,
    pub_key: &str,
    peer_hub: &str,
    link_name: &str,
) -> Result<(LinkInfo, String, HubPool, broadcast::Receiver<HubEvent>), String> {
    let Reply::PairingCode { code, .. } =
        rpc(issuer, issuer_hub, Command::CreatePairingCode).await?
    else {
        return Err("CreatePairingCode 返回类型不符".into());
    };
    if !code.starts_with(PAIRING_PREFIX) {
        return Err(format!("配对码前缀不正确: {code}"));
    }
    let token = HubPool::new(Arc::new(MeshDialer))
        .pair(&code, link_name)
        .await
        .map_err(|err| format!("配对 {link_name} 失败: {err}"))?
        .token
        .ok_or_else(|| format!("配对 {link_name} 未返回凭证"))?;
    let (pool, events) = connect(ws_url, pub_key, Some(&token), peer_hub).await?;
    let info = current_link(&pool, peer_hub).await?;
    if info.name != link_name.trim() {
        return Err(format!("配对后的 Link 名称不符: {info:?}"));
    }
    Ok((info, token, pool, events))
}

/// 断言指令返回指定的服务端错误码。
pub async fn assert_remote_code(
    pool: &HubPool,
    hub_id: &str,
    command: Command,
    expected: ErrorCode,
) -> Result<(), String> {
    match pool.send_command(hub_id, command).await {
        Err(ConnectorError::Remote(err)) if err.code == expected => Ok(()),
        other => Err(format!("期望错误码 {expected:?}，实际 {other:?}")),
    }
}

/// 逐条验证未配对连接发送任意非配对指令均返回 `Unauthorized`。
///
/// 服务端限制未认证连接单次只受理一条请求，因此每条指令各自建立一次未认证短连接。
pub async fn assert_unpaired_unauthorized(
    ws_url: &str,
    pub_key: &str,
    commands: impl IntoIterator<Item = Command>,
) -> Result<(), String> {
    for (index, command) in commands.into_iter().enumerate() {
        let slot = format!("e2e-unpaired-{index}");
        let (pool, _) = connect(ws_url, pub_key, None, &slot).await?;
        let checked = assert_remote_code(&pool, &slot, command, ErrorCode::Unauthorized).await;
        let _ = pool.disconnect(&slot).await;
        checked?;
    }
    Ok(())
}

/// 等待连接因指定错误码断连并停止重连（如被撤销踢下线或密钥不匹配）。
pub async fn wait_disconnected_code(
    pool: &HubPool,
    hub_id: &str,
    events: &mut broadcast::Receiver<HubEvent>,
    expected: ErrorCode,
    reject_connected: bool,
) -> Result<(), String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match pool.state(hub_id).await {
            Some(ConnectionState::Disconnected { reason: Some(err) }) if err.code == expected => {
                return Ok(());
            }
            Some(ConnectionState::Disconnected { reason }) => {
                return Err(format!("期望断连错误码 {expected:?}，实际 {reason:?}"));
            }
            Some(ConnectionState::Connected { .. }) if reject_connected => {
                return Err(format!("连接 {hub_id} 应被 {expected:?} 拒绝，却意外连通"));
            }
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("等待 {hub_id} 因 {expected:?} 断连超时"));
        }
        match timeout(remaining, events.recv()).await {
            Ok(Ok(HubEvent::StateChanged { hub_id: id, state })) if id == hub_id => match state {
                ConnectionState::Disconnected { reason: Some(err) } if err.code == expected => {
                    return Ok(());
                }
                ConnectionState::Disconnected { reason } => {
                    return Err(format!("期望断连错误码 {expected:?}，实际 {reason:?}"));
                }
                ConnectionState::Connected { .. } if reject_connected => {
                    return Err(format!("连接 {hub_id} 应被 {expected:?} 拒绝，却意外连通"));
                }
                _ => {}
            },
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => return Err("连接事件通道已关闭".into()),
            Err(_) => return Err(format!("等待 {hub_id} 因 {expected:?} 断连超时")),
        }
    }
}

/// 验证使用指定凭证建连会被服务端以预期错误码拒绝（不自动重试、不连通）。
pub async fn assert_connect_rejected(
    ws_url: &str,
    pub_key: &str,
    token: &str,
    expected: ErrorCode,
) -> Result<(), String> {
    let pool = HubPool::new(Arc::new(MeshDialer));
    let mut events = pool.subscribe();
    let hub_id = "e2e-rejected";
    pool.connect(HubConfig {
        hub_id: hub_id.to_owned(),
        name: hub_id.to_owned(),
        lan_urls: vec![ws_url.to_owned()],
        relay_url: None,
        hub_pub_key: Some(pub_key.to_owned()),
        token: Some(token.to_owned()),
        network_mode: Default::default(),
    })
    .await
    .map_err(|err| format!("发起拒绝验证连接失败: {err}"))?;
    let res = wait_disconnected_code(&pool, hub_id, &mut events, expected, true).await;
    let _ = pool.disconnect(hub_id).await;
    res
}

/// 经已认证原始通道发送任意 JSON 指令帧（用于黑盒验证已退役指令返回 `Unsupported`）。
pub async fn raw_authenticated_request(
    ws_url: &str,
    pub_key: &str,
    token: &str,
    command: serde_json::Value,
) -> Result<RpcResult, String> {
    let ch = MeshDialer
        .connect(&Endpoint::LanWs {
            url: ws_url.to_owned(),
            expected_pub_key: Some(pub_key.to_owned()),
        })
        .await
        .map_err(|err| format!("直连原始验证通道失败: {err}"))?;
    let hello = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: Some(token.to_owned()),
        since_seq: None,
    })
    .map_err(|err| err.to_string())?;
    ch.send(hello).await.map_err(|err| err.to_string())?;
    let welcome_raw = timeout(CONNECT_TIMEOUT, ch.recv())
        .await
        .map_err(|_| "等待握手响应超时".to_owned())?
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "握手前连接已关闭".to_owned())?;
    let welcome: ServerFrame =
        serde_json::from_slice(&welcome_raw).map_err(|err| err.to_string())?;
    if !matches!(welcome, ServerFrame::Welcome { .. }) {
        let _ = ch.close().await;
        return Err(format!("原始请求握手未返回 Welcome: {welcome:?}"));
    }

    let req = serde_json::to_vec(&serde_json::json!({
        "frame": "request",
        "id": 99,
        "command": command,
    }))
    .map_err(|err| err.to_string())?;
    ch.send(req).await.map_err(|err| err.to_string())?;
    let reply = timeout(CONNECT_TIMEOUT, async {
        loop {
            let Some(bytes) = ch.recv().await.map_err(|err| err.to_string())? else {
                return Err("等待原始指令响应前通道关闭".to_owned());
            };
            let frame: ServerFrame =
                serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
            if let ServerFrame::Response { id: 99, result } = frame {
                return Ok(result);
            }
        }
    })
    .await
    .map_err(|_| "等待原始指令响应超时".to_owned())??;
    let _ = ch.close().await;
    Ok(reply)
}

/// 发送带 `since_seq` 的原始 Hello，返回收到的首帧及补齐事件帧（用于验证撤销拒绝与有效重连补齐）。
pub async fn raw_hello_since_seq(
    ws_url: &str,
    pub_key: &str,
    token: Option<&str>,
    since_seq: u64,
) -> Result<Vec<ServerFrame>, String> {
    let ch = MeshDialer
        .connect(&Endpoint::LanWs {
            url: ws_url.to_owned(),
            expected_pub_key: Some(pub_key.to_owned()),
        })
        .await
        .map_err(|err| format!("直连补齐验证通道失败: {err}"))?;
    let hello = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: token.map(ToOwned::to_owned),
        since_seq: Some(since_seq),
    })
    .map_err(|err| err.to_string())?;
    ch.send(hello).await.map_err(|err| err.to_string())?;
    let first_raw = timeout(CONNECT_TIMEOUT, ch.recv())
        .await
        .map_err(|_| "等待补齐握手响应超时".to_owned())?
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "补齐握手前连接已关闭".to_owned())?;
    let first: ServerFrame = serde_json::from_slice(&first_raw).map_err(|err| err.to_string())?;
    let mut frames = vec![first.clone()];
    if let ServerFrame::Welcome { latest_seq, .. } = first
        && token.is_some()
        && since_seq < latest_seq
    {
        let mut cursor = since_seq;
        while cursor < latest_seq {
            let next_raw = timeout(CONNECT_TIMEOUT, ch.recv())
                .await
                .map_err(|_| "等待补齐事件超时".to_owned())?
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "补齐未完成前连接关闭".to_owned())?;
            let frame: ServerFrame =
                serde_json::from_slice(&next_raw).map_err(|err| err.to_string())?;
            if let ServerFrame::Event { ref envelope } = frame {
                cursor = cursor.max(envelope.seq);
            }
            let rejected = matches!(frame, ServerFrame::Rejected { .. });
            frames.push(frame);
            if rejected {
                break;
            }
        }
    }
    let _ = ch.close().await;
    Ok(frames)
}

/// 黑盒验证已退役的角色配对参数与改级指令在线路上均返回 `Unsupported`。
pub async fn assert_retired_role_commands_rejected(
    ws_url: &str,
    pub_key: &str,
    token: &str,
    link_id: &str,
) -> Result<(), String> {
    for retired in [
        serde_json::json!({ "type": "create_pairing_code", "level": "write" }),
        serde_json::json!({ "type": "create_pairing_code", "level": "admin" }),
        serde_json::json!({
            "type": "update_link_level",
            "link_id": link_id,
            "level": "write",
        }),
        serde_json::json!({
            "type": "update_link_level",
            "link_id": link_id,
            "level": "admin",
        }),
    ] {
        let reply = raw_authenticated_request(ws_url, pub_key, token, retired).await?;
        if !matches!(reply, RpcResult::Err(ref e) if e.code == ErrorCode::Unsupported) {
            return Err(format!("已退役角色指令应返回 Unsupported，实际 {reply:?}"));
        }
    }
    Ok(())
}

/// 撤销踢下线校验所需的调用上下文（收口入参，避免长参数列表）。
pub struct RevokeCheck<'a> {
    pub revoker: &'a HubPool,
    pub revoker_hub: &'a str,
    pub target_id: &'a str,
    pub target_token: &'a str,
    pub target_pool: &'a HubPool,
    pub target_hub: &'a str,
    pub ws_url: &'a str,
    pub pub_key: &'a str,
}

/// 验证目标端禁止自撤；随后由另一端撤销，确认在线连接立刻退出且旧凭证无法重连。
pub async fn revoke_and_verify_kicked(
    check: RevokeCheck<'_>,
    target_events: &mut broadcast::Receiver<HubEvent>,
) -> Result<(), String> {
    assert_remote_code(
        check.target_pool,
        check.target_hub,
        Command::RevokeLink {
            link_id: check.target_id.to_owned(),
        },
        ErrorCode::InvalidInput,
    )
    .await?;
    rpc(
        check.revoker,
        check.revoker_hub,
        Command::RevokeLink {
            link_id: check.target_id.to_owned(),
        },
    )
    .await?;
    wait_disconnected_code(
        check.target_pool,
        check.target_hub,
        target_events,
        ErrorCode::Unauthorized,
        false,
    )
    .await?;
    let _ = check.target_pool.disconnect(check.target_hub).await;
    assert_connect_rejected(
        check.ws_url,
        check.pub_key,
        check.target_token,
        ErrorCode::Unauthorized,
    )
    .await
}
