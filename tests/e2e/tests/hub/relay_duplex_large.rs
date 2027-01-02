//! 端到端回归：经真实 `wss-relay` + `mesh-server` 双工大帧（> 1 MiB）并发收发与超限帧断连恢复。
//!
//! 覆盖：
//! - 两条 `ConnectionVia::Relay` 连接并发双向发送不可压缩 > 1 MiB 图片附件（绕过 Zstd 高压缩率，
//!   真实产生 > 1.05 MiB 线密文与 16+ 片 RFC 6455 64 KiB 分片），及同连接并发上行 + 下行大载荷，
//!   验证零 64 KiB 死锁与字节级完整；
//! - 经真实 `wss-relay` 向未解锁 `/link` 与控制通道 `/hub` 发送超限帧，验证中继安全断连且随后
//!   `/health` 与新正常连接立即恢复通信。
//!
//! 注：向 `mesh-server` 注入 Noise XX 加密层内的 Zstd 压缩炸弹需在 E2E 侧直接调用 `snow` 握手并加密；
//! 因不改根 `Cargo.lock` 未引入 `snow`，Zstd 解压炸弹拦截由 `mesh-transport` 单测
//! `decode_blocks_compression_bomb_and_unknown_tags` 覆盖。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_connector::{ConnectionState, ConnectionVia, HubPool};
use mesh_protocol::{Command, Event, ImageAttachment, ModelSelection, ProviderKind, Reply};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::start_server;
use mesh_transport::{Dialer, MeshDialer, PairingPayload};
use mesh_wss_relay::{RelayConfig, serve as serve_relay};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::ws_probe::{
    assert_rejected_disconnect, raw_ws_open, read_http_head, read_server_ws_frame,
    read_server_ws_text, send_masked_binary,
};
use crate::common::*;

const LARGE_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const RAW_PNG_BYTES: usize = 1_100_000;

async fn spawn_relay_observer(
    upstream: SocketAddr,
) -> Result<(SocketAddr, Arc<Notify>, AbortOnDrop), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let ready = Arc::new(Notify::new());
    let notify = Arc::clone(&ready);
    let task = tokio::spawn(async move {
        let mut conns = AbortOnDrop::empty();
        while let Ok((mut client, _)) = listener.accept().await {
            let notify = Arc::clone(&notify);
            conns.push(tokio::spawn(async move {
                let (Ok(mut srv), Some(req)) = (
                    TcpStream::connect(upstream).await,
                    read_http_head(&mut client).await,
                ) else {
                    return;
                };
                let is_hub = String::from_utf8_lossy(&req).starts_with("GET /hub");
                if srv.write_all(&req).await.is_err() {
                    return;
                }
                if is_hub {
                    let Some(resp) = read_http_head(&mut srv).await else {
                        return;
                    };
                    if client.write_all(&resp).await.is_err() {
                        return;
                    }
                    if resp.starts_with(b"HTTP/1.1 101") {
                        notify.notify_waiters();
                    }
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut srv).await;
            }));
        }
    });
    Ok((addr, ready, AbortOnDrop::new(task)))
}

fn make_incompressible_png_b64(seed: u64, raw_len: usize) -> String {
    let mut raw = vec![0u8; raw_len];
    let magic = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    raw[..magic.len()].copy_from_slice(&magic);
    let mut state = seed | 1;
    for byte in &mut raw[magic.len()..] {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state >> 24) as u8;
    }
    STANDARD.encode(raw)
}

async fn pair_relay_only(
    pool: &HubPool,
    relay_only_code: &str,
    link_name: &str,
    hub_node_id: &str,
) -> Result<tokio::sync::broadcast::Receiver<mesh_connector::HubEvent>, String> {
    let cfg = timeout(Duration::from_secs(5), async {
        // mesh_wss_relay 无登记完成回调，仅在明确返回“未在线”时按短节拍重试。
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match pool.pair(relay_only_code, link_name).await {
                Ok(cfg) => return Ok(cfg),
                Err(err) if err.to_string().contains("未在线") => {}
                Err(err) => return Err(format!("经 WSS 中继配对 {link_name} 失败: {err}")),
            }
        }
    })
    .await
    .map_err(|_| format!("经 WSS 中继配对 {link_name} 超时"))??;
    let mut events = pool.subscribe();
    pool.connect(cfg)
        .await
        .map_err(|e| format!("{link_name} 中继建连失败: {e}"))?;
    wait_connected(pool, hub_node_id, &mut events).await?;
    assert!(matches!(
        pool.state(hub_node_id).await,
        Some(ConnectionState::Connected {
            via: ConnectionVia::Relay,
            ..
        })
    ));
    Ok(events)
}

async fn send_image_turn(
    pool: &HubPool,
    hub_id: &str,
    session_id: &str,
    label: &str,
    b64: String,
) -> Result<(), String> {
    let reply = rpc(
        pool,
        hub_id,
        Command::SendMessage {
            turn_id: None,
            session_id: session_id.to_owned(),
            text: label.to_owned(),
            images: vec![ImageAttachment {
                name: format!("{label}.png"),
                mime_type: "image/png".into(),
                data_base64: b64,
            }],
            steer: false,
            idempotency_key: None,
        },
    )
    .await?;
    if !matches!(reply, Reply::MessageAccepted { .. }) {
        return Err(format!("{label} 期望 MessageAccepted，实际: {reply:?}"));
    }
    Ok(())
}

fn find_image_b64<'a>(events: &'a [mesh_protocol::EventEnvelope], label: &str) -> Option<&'a str> {
    events.iter().find_map(|env| match &env.event {
        Event::UserMessage { text, images, .. } if text == label => {
            images.first().map(|img| img.data_base64.as_str())
        }
        _ => None,
    })
}

async fn wait_image_and_finish(
    rx: &mut tokio::sync::broadcast::Receiver<mesh_connector::HubEvent>,
    session_id: &str,
    label: &str,
    expected_b64: &str,
) -> Result<(), String> {
    let window = collect_own_turn(rx, session_id, label, LARGE_FRAME_TIMEOUT).await?;
    ensure_finished_ok(&window, session_id)?;
    let got = find_image_b64(&window, label).ok_or_else(|| format!("未收到 {label} 图片事件"))?;
    if got != expected_b64 {
        return Err(format!(
            "{label} 图片完整性不匹配: 期望 {} 字节，实际 {} 字节",
            expected_b64.len(),
            got.len()
        ));
    }
    Ok(())
}

fn build_relay_only_code(code: &str) -> Result<String, String> {
    let mut payload = PairingPayload::decode(code).map_err(|e| e.to_string())?;
    payload.lan_addrs.clear();
    payload.encode().map_err(|e| e.to_string())
}

#[tokio::test]
async fn relay_duplex_concurrent_over_1mib_incompressible_and_recovery() -> Result<(), String> {
    let secret = "relay-duplex-secret";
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
                token: Some(secret.into()),
                trusted_proxies: Vec::new(),
            },
        )
        .await;
    }));
    let (relay_addr, ready, mut observer_task) = spawn_relay_observer(raw_relay_addr).await?;
    let ready_wait = ready.notified();
    tokio::pin!(ready_wait);
    ready_wait.as_mut().enable();

    let dir = temp_dir()?;
    let work = temp_dir()?;
    let handle = start_server(server_config(dir.path()))
        .await
        .map_err(|e| format!("启动 Hub 失败: {e}"))?;
    let hub_id = handle.info.node_id.clone();
    let mut running = Running::new(handle, String::new());

    let res = async {
        let first_code = std::fs::read_to_string(dir.path().join(FIRST_PAIRING_FILE))
            .map_err(|e| format!("读取首次配对码失败: {e}"))?;
        let dialer: Arc<dyn Dialer> = Arc::new(MeshDialer);
        let setup_pool = HubPool::new(Arc::clone(&dialer));
        let setup_cfg = setup_pool
            .pair(&first_code, "setup-link")
            .await
            .map_err(|e| format!("首次配对失败: {e}"))?;
        let mut setup_events = setup_pool.subscribe();
        setup_pool
            .connect(setup_cfg)
            .await
            .map_err(|e| format!("连接 Hub 失败: {e}"))?;
        wait_connected(&setup_pool, &hub_id, &mut setup_events).await?;

        let _ = rpc(
            &setup_pool,
            &hub_id,
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: None,
                hidden_models: None,
                pinned_models: None,
                delegated_models: None,
                max_running_children: None,
                relay_url: Some(format!("ws://{relay_addr}?token={secret}")),
                auto_compact: None,
                claude_cache_ttl: None,
                browser_mcp_enabled: None,
            },
        )
        .await?;
        timeout(Duration::from_secs(5), ready_wait)
            .await
            .map_err(|_| "等待 Hub 控制通道接入中继超时".to_owned())?;

        let code_a = build_relay_only_code(&rpc_expect!(
            &setup_pool,
            &hub_id,
            Command::CreatePairingCode,
            Reply::PairingCode { code, .. } => code
        ))?;
        let code_b = build_relay_only_code(&rpc_expect!(
            &setup_pool,
            &hub_id,
            Command::CreatePairingCode,
            Reply::PairingCode { code, .. } => code
        ))?;

        let pool_a = HubPool::new(Arc::clone(&dialer));
        let pool_b = HubPool::new(Arc::clone(&dialer));
        let mut events_a = pair_relay_only(&pool_a, &code_a, "relay-a", &hub_id).await?;
        let mut events_b = pair_relay_only(&pool_b, &code_b, "relay-b", &hub_id).await?;

        let sess_a = rpc_expect!(
            &pool_a,
            &hub_id,
            session_cmd(
                ProviderKind::Mock,
                Some(work.path()),
                Some("duplex-a"),
                ModelSelection::default(),
            ),
            Reply::Session(s) => s.id
        );
        let sess_b = rpc_expect!(
            &pool_b,
            &hub_id,
            session_cmd(
                ProviderKind::Mock,
                Some(work.path()),
                Some("duplex-b"),
                ModelSelection::default(),
            ),
            Reply::Session(s) => s.id
        );

        let img_a = make_incompressible_png_b64(0x0001_A11C, RAW_PNG_BYTES);
        let img_b = make_incompressible_png_b64(0x0002_B0B0, RAW_PNG_BYTES);
        let img_c = make_incompressible_png_b64(0x0003_CAFE, RAW_PNG_BYTES);
        assert!(img_a.len() > 1_400_000 && img_b.len() > 1_400_000);

        // 1. 双连接双向并发上传 + 交叉接收 > 1 MiB 不可压缩图片载荷。
        let (send_a, send_b, recv_a, recv_b) = tokio::join!(
            send_image_turn(&pool_a, &hub_id, &sess_a, "duplex-img-a", img_a.clone()),
            send_image_turn(&pool_b, &hub_id, &sess_b, "duplex-img-b", img_b.clone()),
            wait_image_and_finish(&mut events_a, &sess_b, "duplex-img-b", &img_b),
            wait_image_and_finish(&mut events_b, &sess_a, "duplex-img-a", &img_a),
        );
        send_a?;
        send_b?;
        recv_a?;
        recv_b?;

        // 2. 单中继连接真全双工：同时上行 img_c（> 1.4 MiB）与下行读取 sess_a 历史（含 img_a）。
        let (upload_c, download_a) = tokio::join!(
            send_image_turn(&pool_a, &hub_id, &sess_a, "duplex-img-c", img_c.clone()),
            timeout(
                LARGE_FRAME_TIMEOUT,
                session_events(&pool_a, &hub_id, &sess_a),
            ),
        );
        upload_c?;
        let (_, hist_a) = download_a.map_err(|_| {
            "单中继连接并发上行/下行 GetSession 超时（疑似 64 KiB 死锁）".to_owned()
        })??;
        assert_eq!(
            find_image_b64(&hist_a, "duplex-img-a"),
            Some(img_a.as_str())
        );
        wait_image_and_finish(&mut events_b, &sess_a, "duplex-img-c", &img_c).await?;

        // 3. 核验经中继读取的另一端历史字节完全一致。
        let (_, hist_a_final) = session_events(&pool_b, &hub_id, &sess_a).await?;
        assert_eq!(
            find_image_b64(&hist_a_final, "duplex-img-c"),
            Some(img_c.as_str())
        );

        let _ = pool_a.disconnect(&hub_id).await;
        let _ = pool_b.disconnect(&hub_id).await;
        let _ = setup_pool.disconnect(&hub_id).await;
        Ok::<(), String>(())
    }
    .await;

    running.shutdown_async().await;
    observer_task.abort_all();
    relay_task.abort_all();
    res
}

#[tokio::test]
async fn relay_oversized_frames_disconnect_and_recover() -> Result<(), String> {
    let secret = "relay-oversize-secret";
    let relay_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定中继端口失败: {e}"))?;
    let relay_addr = relay_listener
        .local_addr()
        .map_err(|e| format!("获取中继地址失败: {e}"))?;
    let mut relay_task = AbortOnDrop::new(tokio::spawn(async move {
        let _ = serve_relay(
            relay_listener,
            RelayConfig {
                token: Some(secret.into()),
                trusted_proxies: Vec::new(),
            },
        )
        .await;
    }));

    // 1. 先在线挂起真实 /hub 控制连接，单次建链等待 accept（仅在 /link 被拒断开时重试），消除延迟 accept 串位。
    let (mut target_hub_ws, mut hub_acc) =
        raw_ws_open(relay_addr, "/hub?node_id=target-hub", Some(secret)).await?;
    let (mut link_ws, link_acc) = timeout(Duration::from_secs(5), async {
        // mesh_wss_relay 无登记完成回调，仅在 /link 因 Hub 未登记而提前断开时按短节拍重连。
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let (mut ws, mut ws_acc) =
                raw_ws_open(relay_addr, "/link?node_id=target-hub", None).await?;
            enum Outcome {
                Accepted,
                Retry,
            }
            let outcome = tokio::select! {
                biased;
                res = read_server_ws_text(&mut target_hub_ws, &mut hub_acc, "/hub accept") => {
                    match res? {
                        Some(text) if text.contains("\"accept\"") => Outcome::Accepted,
                        Some(other) => {
                            return Err(format!("目标 /hub 收到非预期控制消息: {other}"));
                        }
                        None => return Err("目标 /hub 控制连接异常关闭".to_owned()),
                    }
                }
                link_res = read_server_ws_frame(&mut ws, &mut ws_acc, "/link pre-accept") => {
                    match link_res {
                        Ok(None) | Ok(Some(crate::common::ws_probe::WsServerFrame { opcode: 0x08, .. })) => {
                            Outcome::Retry
                        }
                        Ok(Some(other)) => {
                            return Err(format!("/link 建桥前收到非预期帧 opcode=0x{:02x}", other.opcode));
                        }
                        Err(err) => return Err(err),
                    }
                }
            };
            match outcome {
                Outcome::Accepted => return Ok::<(TcpStream, Vec<u8>), String>((ws, ws_acc)),
                Outcome::Retry => {
                    let _ = ws.shutdown().await;
                }
            }
        }
    })
    .await
    .map_err(|_| "等待 /link 进入目标 Hub 待建桥态超时".to_owned())??;
    let _ = send_masked_binary(&mut link_ws, &vec![0x41u8; 80 * 1024], "/link 80 KiB").await?;
    assert_rejected_disconnect(&mut link_ws, link_acc, true, "/link 80 KiB 超限帧").await?;
    // 在独立 /hub 控制通道上发 Ping 等待 Pong，确认控制通道存活且无异常尾字节残留。
    let ping_req = [0x89, 0x80, 0x00, 0x00, 0x00, 0x00];
    target_hub_ws
        .write_all(&ping_req)
        .await
        .map_err(|e| e.to_string())?;
    let pong = timeout(
        Duration::from_secs(2),
        read_server_ws_frame(&mut target_hub_ws, &mut hub_acc, "/hub Pong"),
    )
    .await
    .map_err(|_| "等待目标 /hub Pong 超时".to_owned())??
    .ok_or_else(|| "等待目标 /hub Pong 前控制连接关闭".to_owned())?;
    assert_eq!(pong.opcode, 0x0a, "控制通道应返回 Pong 帧");
    assert!(pong.payload.is_empty(), "空 Ping 应回空 Pong");
    assert!(hub_acc.is_empty(), "控制通道 Pong 后不应残留未预期尾字节");
    target_hub_ws.shutdown().await.map_err(|e| e.to_string())?;

    // 2. 控制通道 /hub 路由发送 32 KiB（> 16 KiB 控制帧上限）必须安全断开。
    let (mut hub_ws, hub_probe_acc) =
        raw_ws_open(relay_addr, "/hub?node_id=probe-hub", Some(secret)).await?;
    let _ = send_masked_binary(&mut hub_ws, &vec![0x42u8; 32 * 1024], "/hub 32 KiB").await?;
    assert_rejected_disconnect(&mut hub_ws, hub_probe_acc, false, "/hub 32 KiB 超限帧").await?;

    // 3. 异常断开后中继健康检查与新正常 /hub 控制连接立即可恢复。
    let mut health = TcpStream::connect(relay_addr)
        .await
        .map_err(|e| e.to_string())?;
    health
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    let _ = timeout(Duration::from_secs(2), health.read_to_end(&mut resp))
        .await
        .map_err(|_| "健康检查超时".to_owned())?
        .map_err(|e| e.to_string())?;
    assert!(String::from_utf8_lossy(&resp).ends_with("\r\n\r\nok"));
    raw_ws_open(relay_addr, "/hub?node_id=probe-hub", Some(secret))
        .await?
        .0
        .shutdown()
        .await
        .map_err(|e| e.to_string())?;
    relay_task.abort_all();
    Ok(())
}
