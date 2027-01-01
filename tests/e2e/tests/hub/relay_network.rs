//! 第 2 阶段端到端测试：Noise XX 端到端加密、WSS 中继自动回退、公钥钉扎、平等 Link、并发互撤与补齐保护。

use std::sync::Arc;
use std::time::Duration;

use crate::common::{
    AbortOnDrop, EVENT_TIMEOUT, Running, collect_own_turn, current_link, ensure_finished_ok,
    pairing, rpc, rpc_expect, send_text, server_config, session_cmd, session_events, temp_dir,
    wait_connected,
};
use mesh_connector::{ConnectionState, ConnectionVia, ConnectorError, HubPool};
use mesh_protocol::{Command, ErrorCode, ModelSelection, ProviderKind, Reply, ServerFrame};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::start_server;
use mesh_transport::{Dialer, MeshDialer, NoiseKeypair, PairingPayload};
use mesh_wss_relay::{RelayConfig, serve as serve_relay};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;

async fn read_http_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    const MAX_HEAD: usize = 16 * 1024;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(buf);
        }
        if buf.len() >= MAX_HEAD {
            return None;
        }
    }
}

/// 透明回环观测代理：完整读取 Hub 向中继发起的 `GET /hub` 握手头及 `HTTP/1.1 101` 响应头后再发出就绪信号。
async fn spawn_relay_observer(
    upstream: std::net::SocketAddr,
) -> Result<(std::net::SocketAddr, Arc<Notify>, AbortOnDrop), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定观测代理端口失败: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("读取观测代理端口失败: {e}"))?;
    let hub_ready = Arc::new(Notify::new());
    let notify = Arc::clone(&hub_ready);
    let task = tokio::spawn(async move {
        let mut conns = AbortOnDrop::empty();
        while let Ok((mut client, _)) = listener.accept().await {
            let notify = Arc::clone(&notify);
            conns.push(tokio::spawn(async move {
                let Ok(mut server) = TcpStream::connect(upstream).await else {
                    return;
                };
                let Some(req) = read_http_head(&mut client).await else {
                    return;
                };
                let is_hub = String::from_utf8_lossy(&req)
                    .lines()
                    .next()
                    .is_some_and(|line| line.starts_with("GET /hub"));
                if server.write_all(&req).await.is_err() {
                    return;
                }
                if is_hub {
                    let Some(resp) = read_http_head(&mut server).await else {
                        return;
                    };
                    if client.write_all(&resp).await.is_err() {
                        return;
                    }
                    if String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 101") {
                        notify.notify_waiters();
                    }
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }));
        }
    });
    Ok((addr, hub_ready, AbortOnDrop::new(task)))
}

#[tokio::test]
async fn relay_fallback_noise_pinning_and_equal_links() -> Result<(), String> {
    // 1. 启动带口令校验的本地 WSS 盲转中继 + 显式就绪观测代理（均由 AbortOnDrop 托管）
    let relay_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定中继端口失败: {e}"))?;
    let raw_relay_addr = relay_listener
        .local_addr()
        .map_err(|e| format!("获取中继地址失败: {e}"))?;
    let mut relay_task = AbortOnDrop::new(tokio::spawn(async move {
        let _ = serve_relay(
            relay_listener,
            RelayConfig {
                token: Some("relay-secret".into()),
                trusted_proxies: Vec::new(),
            },
        )
        .await;
    }));
    let (relay_addr, relay_hub_ready, mut observer_task) =
        spawn_relay_observer(raw_relay_addr).await?;
    let relay_ready_wait = relay_hub_ready.notified();
    tokio::pin!(relay_ready_wait);
    relay_ready_wait.as_mut().enable();

    // 2. 启动真实 Hub 并交由 Running 托管，确保任何早退分支均会优雅停机并释放 hub.lock
    let dir = temp_dir()?;
    let handle = start_server(server_config(dir.path()))
        .await
        .map_err(|e| format!("启动 Hub 失败: {e}"))?;
    let hub_ws_url = handle.ws_url.clone();
    let hub_node_id = handle.info.node_id.clone();
    let hub_pub_key = handle.pub_key.clone();
    let mut running = Running::new(handle, String::new());

    let phase1 = async {
        let first_code = std::fs::read_to_string(dir.path().join(FIRST_PAIRING_FILE))
            .map_err(|e| format!("读取首次配对码失败: {e}"))?;

        let dialer: Arc<dyn Dialer> = Arc::new(MeshDialer);
        let desktop_pool = HubPool::new(Arc::clone(&dialer));
        let desktop_cfg = desktop_pool
            .pair(&first_code, "桌面端")
            .await
            .map_err(|e| format!("首次配对失败: {e}"))?;
        assert_eq!(
            desktop_cfg.hub_pub_key.as_deref(),
            Some(hub_pub_key.as_str())
        );
        let desktop_token = desktop_cfg.token.clone().ok_or("首次配对未返回凭证")?;

        let mut desktop_events = desktop_pool.subscribe();
        desktop_pool
            .connect(desktop_cfg.clone())
            .await
            .map_err(|e| format!("连接 Hub 失败: {e}"))?;
        wait_connected(&desktop_pool, &hub_node_id, &mut desktop_events).await?;

        // 3. 动态配置 WSS 中继地址（含注册口令）并生成新 Link 配对码
        let relay_with_token = format!("ws://{relay_addr}?token=relay-secret");
        let reply = rpc(
            &desktop_pool,
            &hub_node_id,
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: None,
                hidden_models: None,
                pinned_models: None,
                delegated_models: None,
                max_running_children: None,
                relay_url: Some(relay_with_token),
                auto_compact: None,
                claude_cache_ttl: None,
                browser_mcp_enabled: None,
            },
        )
        .await?;
        assert!(matches!(
            reply,
            Reply::HubSettings(ref s)
                if s.relay_url.as_deref() == Some(format!("ws://{relay_addr}").as_str())
        ));

        let mobile_code = rpc_expect!(
            &desktop_pool,
            &hub_node_id,
            Command::CreatePairingCode,
            Reply::PairingCode { code, .. } => code
        );
        let parsed = PairingPayload::decode(&mobile_code).map_err(|e| e.to_string())?;
        assert_eq!(parsed.hub_pub_key, hub_pub_key);
        assert_eq!(
            parsed.relay_url.as_deref(),
            Some(format!("ws://{relay_addr}").as_str()),
            "配对码中必须剥离 Hub 私有中继注册口令"
        );

        // 4. 构造纯公网场景（局域网地址不可达），验证经 WSS 中继完成配对与加密通信
        let dead_port = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let dead_addr = dead_port.local_addr().map_err(|e| e.to_string())?;
        drop(dead_port);

        let mut relay_only_payload = parsed;
        relay_only_payload.lan_addrs = vec![dead_addr.to_string()];
        let relay_only_code = relay_only_payload.encode().map_err(|e| e.to_string())?;

        // 等待 Hub 控制通道在中继完成 WebSocket 升级注册（显式信号，零轮询）。
        timeout(Duration::from_secs(5), relay_ready_wait)
            .await
            .map_err(|_| "等待 Hub 控制通道接入 WSS 中继超时".to_string())?;
        let mobile_pool = HubPool::new(Arc::clone(&dialer));
        // mesh_wss_relay 属跨 crate 盲转服务且未暴露登记钩子；此处仅在明确返回“未在线”时按短节拍退让重试，避免紧自旋触发中继单 IP 频控。
        let mobile_cfg = timeout(Duration::from_secs(5), async {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                match mobile_pool.pair(&relay_only_code, "测试手机").await {
                    Ok(cfg) => return Ok(cfg),
                    Err(err) if err.to_string().contains("未在线") => {}
                    Err(err) => return Err(format!("经 WSS 中继配对失败: {err}")),
                }
            }
        })
        .await
        .map_err(|_| "经 WSS 中继配对超时".to_string())??;
        let mobile_token = mobile_cfg.token.clone().ok_or("中继配对未返回凭证")?;

        let mut mobile_events = mobile_pool.subscribe();
        mobile_pool
            .connect(mobile_cfg.clone())
            .await
            .map_err(|e| format!("手机中继连接失败: {e}"))?;
        wait_connected(&mobile_pool, &hub_node_id, &mut mobile_events).await?;
        assert!(matches!(
            mobile_pool.state(&hub_node_id).await,
            Some(ConnectionState::Connected {
                via: ConnectionVia::Relay,
                ..
            })
        ));

        let mobile_info = current_link(&mobile_pool, &hub_node_id).await?;
        assert_eq!(mobile_info.name, "测试手机");

        // 4.5 验证经 WSS 中继双向传输 > 64 KiB 大帧（覆盖 /hub 显式 unlock 放行与 RFC 6455 64 KiB 分片重组）
        let work_dir = temp_dir()?;
        let session = rpc_expect!(
            &mobile_pool,
            &hub_node_id,
            session_cmd(
                ProviderKind::Mock,
                Some(work_dir.path()),
                Some("relay-large-frame"),
                ModelSelection::default(),
            ),
            Reply::Session(session) => session
        );
        let large_text = format!("BEGIN:{}:END", "R".repeat(96 * 1024));
        let _ = send_text(&mobile_pool, &hub_node_id, &session.id, &large_text, false).await?;
        let turn_events =
            collect_own_turn(&mut desktop_events, &session.id, &large_text, EVENT_TIMEOUT).await?;
        ensure_finished_ok(&turn_events, &session.id)?;
        let (_s, mobile_history) = session_events(&mobile_pool, &hub_node_id, &session.id).await?;
        let echoed = mobile_history.iter().find_map(|env| match &env.event {
            mesh_protocol::Event::UserMessage { text, .. } if text.starts_with("BEGIN:") => {
                Some(text.as_str())
            }
            _ => None,
        });
        if echoed != Some(large_text.as_str()) {
            return Err(format!(
                "96 KiB 双向正文完整性校验失败: 期望 {} 字节，实际 {:?} 字节",
                large_text.len(),
                echoed.map(str::len)
            ));
        }

        // 5. 公钥钉扎防中间人校验：伪造期望公钥时连接必须被 HubKeyMismatch 拒绝
        let fake_key = NoiseKeypair::generate()
            .map_err(|e| e.to_string())?
            .public_base64();
        let bad_pool = HubPool::new(Arc::clone(&dialer));
        let mut bad_events = bad_pool.subscribe();
        let mut bad_cfg = mobile_cfg.clone();
        bad_cfg.hub_pub_key = Some(fake_key);
        bad_pool.connect(bad_cfg).await.map_err(|e| e.to_string())?;
        pairing::wait_disconnected_code(
            &bad_pool,
            &hub_node_id,
            &mut bad_events,
            ErrorCode::HubKeyMismatch,
            true,
        )
        .await?;
        let _ = bad_pool.disconnect(&hub_node_id).await;

        // 6. 两端平等、不能自撤、并发互撤至少保留一端、落后补齐拒绝被撤销端且重启后保持生效
        let desktop_info = current_link(&desktop_pool, &hub_node_id).await?;
        for (pool, info) in [(&desktop_pool, &desktop_info), (&mobile_pool, &mobile_info)] {
            let links = rpc_expect!(
                pool,
                &hub_node_id,
                Command::ListLinks,
                Reply::Links { links } => links
            );
            assert_eq!(links.len(), 2);
            assert!(matches!(
                rpc(pool, &hub_node_id, Command::CreatePairingCode).await?,
                Reply::PairingCode { .. }
            ));
            pairing::assert_remote_code(
                pool,
                &hub_node_id,
                Command::RevokeLink {
                    link_id: info.id.clone(),
                },
                ErrorCode::Forbidden,
            )
            .await?;
        }

        // 并发互撤：服务端在写锁内复核调用方，必然恰好一端成功、一端失败，至少保留一台有效设备。
        let (desktop_res, mobile_res) = tokio::join!(
            desktop_pool.send_command(
                &hub_node_id,
                Command::RevokeLink {
                    link_id: mobile_info.id.clone(),
                },
            ),
            mobile_pool.send_command(
                &hub_node_id,
                Command::RevokeLink {
                    link_id: desktop_info.id.clone(),
                },
            ),
        );
        let (
            survivor_pool,
            survivor_id,
            survivor_token,
            revoked_pool,
            revoked_events,
            revoked_token,
        ) = match (desktop_res, mobile_res) {
            (Ok(Reply::Ok), Err(ConnectorError::Remote(ref err)))
                if err.code == ErrorCode::Unauthorized =>
            {
                (
                    &desktop_pool,
                    &desktop_info.id,
                    &desktop_token,
                    &mobile_pool,
                    &mut mobile_events,
                    &mobile_token,
                )
            }
            (Err(ConnectorError::Remote(ref err)), Ok(Reply::Ok))
                if err.code == ErrorCode::Unauthorized =>
            {
                (
                    &mobile_pool,
                    &mobile_info.id,
                    &mobile_token,
                    &desktop_pool,
                    &mut desktop_events,
                    &desktop_token,
                )
            }
            other => {
                return Err(format!(
                    "并发互撤应恰好一方成功、另一方返回 Unauthorized，实际: {other:?}"
                ));
            }
        };

        pairing::wait_disconnected_code(
            revoked_pool,
            &hub_node_id,
            revoked_events,
            ErrorCode::Unauthorized,
            false,
        )
        .await?;
        assert!(
            revoked_pool
                .send_command(&hub_node_id, Command::ListLinks)
                .await
                .is_err()
        );
        let links = rpc_expect!(
            survivor_pool,
            &hub_node_id,
            Command::ListLinks,
            Reply::Links { links } => links
        );
        assert_eq!(links.len(), 1);
        assert_eq!(&links[0].id, survivor_id);
        pairing::assert_remote_code(
            survivor_pool,
            &hub_node_id,
            Command::RevokeLink {
                link_id: survivor_id.clone(),
            },
            ErrorCode::Forbidden,
        )
        .await?;

        // 被撤销凭证带 since_seq 重连补齐必须直接拒绝且不泄露 Welcome/历史事件；有效端补齐完整。
        let rejected_frames =
            pairing::raw_hello_since_seq(&hub_ws_url, &hub_pub_key, Some(revoked_token), 0).await?;
        assert!(
            rejected_frames.len() == 1
                && matches!(
                    rejected_frames.first(),
                    Some(ServerFrame::Rejected { error }) if error.code == ErrorCode::Unauthorized
                ),
            "被撤销端重连补齐应立即被 Unauthorized 拒绝且无泄露: {rejected_frames:?}"
        );
        let unpaired_frames =
            pairing::raw_hello_since_seq(&hub_ws_url, &hub_pub_key, None, 0).await?;
        assert!(matches!(
            unpaired_frames.as_slice(),
            [ServerFrame::Welcome {
                latest_seq: 0,
                link: None,
                ..
            }]
        ));
        let catchup_frames =
            pairing::raw_hello_since_seq(&hub_ws_url, &hub_pub_key, Some(survivor_token), 0)
                .await?;
        let Some(ServerFrame::Welcome { latest_seq, .. }) = catchup_frames.first() else {
            return Err(format!("有效端重连补齐缺少 Welcome: {catchup_frames:?}"));
        };
        assert!(*latest_seq > 0);
        let caught_events: Vec<_> = catchup_frames
            .iter()
            .filter_map(|f| match f {
                ServerFrame::Event { envelope } => Some(envelope.seq),
                _ => None,
            })
            .collect();
        assert_eq!(caught_events.last().copied(), Some(*latest_seq));

        let survivor_token = survivor_token.clone();
        let revoked_token = revoked_token.clone();
        let survivor_id = survivor_id.clone();
        let _ = desktop_pool.disconnect(&hub_node_id).await;
        let _ = mobile_pool.disconnect(&hub_node_id).await;
        Ok::<(String, String, String), String>((survivor_token, revoked_token, survivor_id))
    }
    .await;
    running.shutdown_async().await;
    observer_task.abort_all();
    relay_task.abort_all();
    let (survivor_token, revoked_token, survivor_id) = phase1?;

    // 重启 Hub 后撤销保持持久化：旧凭证不可登录，留存端可重新配对新平等设备。
    let mut restarted = Running::restart(dir.path(), survivor_token).await?;
    let phase2 = async {
        pairing::assert_connect_rejected(
            restarted.ws_url(),
            restarted.pub_key(),
            &revoked_token,
            ErrorCode::Unauthorized,
        )
        .await?;
        let (survivor2, _) = restarted.connect("hub-survivor").await?;
        let (repaired_info, _, repaired_pool, _) = restarted
            .pair_link(&survivor2, "hub-survivor", "hub-repaired", "重新配对手机")
            .await?;
        let links = rpc_expect!(
            &repaired_pool,
            "hub-repaired",
            Command::ListLinks,
            Reply::Links { links } => links
        );
        assert_eq!(links.len(), 2);
        assert!(links.iter().any(|l| l.id == survivor_id));
        assert!(links.iter().any(|l| l.id == repaired_info.id));

        let _ = survivor2.disconnect("hub-survivor").await;
        let _ = repaired_pool.disconnect("hub-repaired").await;
        Ok::<(), String>(())
    }
    .await;
    restarted.shutdown_async().await;
    phase2
}
