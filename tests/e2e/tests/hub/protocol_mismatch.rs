//! 端到端回归：v4 ↔ v5 协议版本不匹配握手拒绝与 `HubPool` 状态流转。
//!
//! 覆盖：
//! - 真实 `mesh-server` 网关拒绝 `protocol_version = 4`（匿名与携有效凭证）、超前版本、
//!   非 `Hello` 首帧、畸形 JSON 首帧与超长 `Hello` 帧，统一返回 `Rejected(ProtocolMismatch)`
//!   且不崩不泄露，随后合法 v5 连接仍可正常工作；
//! - `HubPool` 经真实 `mesh-server` 双向覆盖客户端旧版本（真实服务端拒接）与服务端旧版本
//!   （`Welcome` 携带 v4）两条路径，均收敛为 `Disconnected { reason: Some(ProtocolMismatch) }`
//!   且不陷入自动重连风暴。
//!
//! 注：无 `0x00` 编码头的纯 JSON 首帧（`0x7b`）需在 E2E 侧直说 Noise XX（`snow`），
//! 因不改根 `Cargo.lock` 未引入 `snow`，该线级互通由 `mesh-transport` 单测
//! `v4_legacy_json_and_v5_codec_interop_delivers_protocol_mismatch_both_ways` 覆盖。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mesh_connector::{ConnectionState, HubConfig, HubEvent, HubPool};
use mesh_protocol::{ClientFrame, Command, ErrorCode, PROTOCOL_VERSION, Reply, ServerFrame};
use mesh_transport::{Channel, Dialer, Endpoint, MeshDialer, TransportError};
use tokio::time::timeout;

use crate::common::*;

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const HANDSHAKE_WAIT: Duration = Duration::from_secs(5);

async fn dial_raw(ws_url: &str, pub_key: &str) -> Result<Box<dyn Channel>, String> {
    MeshDialer
        .connect(&Endpoint::LanWs {
            url: ws_url.to_owned(),
            expected_pub_key: Some(pub_key.to_owned()),
        })
        .await
        .map_err(|e| format!("直连 Hub 失败: {e}"))
}

async fn send_first_and_expect_mismatch(
    ws_url: &str,
    pub_key: &str,
    payload: Vec<u8>,
    label: &str,
) -> Result<String, String> {
    let ch = dial_raw(ws_url, pub_key).await?;
    ch.send(payload)
        .await
        .map_err(|e| format!("{label} 发送首帧失败: {e}"))?;
    let raw = timeout(HANDSHAKE_WAIT, ch.recv())
        .await
        .map_err(|_| format!("{label} 等待 Rejected 超时"))?
        .map_err(|e| format!("{label} 读取响应失败: {e}"))?
        .ok_or_else(|| format!("{label} 服务端静默断开，未返回 ProtocolMismatch"))?;
    let frame: ServerFrame =
        serde_json::from_slice(&raw).map_err(|e| format!("{label} 响应 JSON 解码失败: {e}"))?;
    let detail = match frame {
        ServerFrame::Rejected { error } if error.code == ErrorCode::ProtocolMismatch => {
            error.detail
        }
        other => {
            let _ = ch.close().await;
            return Err(format!(
                "{label} 期望 Rejected(ProtocolMismatch)，实际: {other:?}"
            ));
        }
    };
    // 拒绝后服务端必须关闭通道，不得继续下发 Welcome 或事件。
    let trailing = timeout(HANDSHAKE_WAIT, ch.recv()).await;
    match trailing {
        Ok(Ok(None)) | Ok(Err(_)) => {}
        other => {
            let _ = ch.close().await;
            return Err(format!("{label} 拒绝后连接应关闭，实际: {other:?}"));
        }
    }
    let _ = ch.close().await;
    Ok(detail)
}

#[derive(Clone, Copy)]
enum VersionFault {
    DowngradeHelloToV4,
    DowngradeWelcomeToV4,
}

struct VersionRewriteChannel {
    inner: Box<dyn Channel>,
    fault: VersionFault,
}

impl Channel for VersionRewriteChannel {
    fn send<'life0, 'async_trait>(
        &'life0 self,
        payload: Vec<u8>,
    ) -> BoxFut<'async_trait, Result<(), TransportError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if matches!(self.fault, VersionFault::DowngradeHelloToV4)
                && let Ok(ClientFrame::Hello {
                    token, since_seq, ..
                }) = serde_json::from_slice::<ClientFrame>(&payload)
            {
                let downgraded = serde_json::to_vec(&ClientFrame::Hello {
                    protocol_version: 4,
                    token,
                    since_seq,
                })
                .map_err(|e| TransportError::Codec(e.to_string()))?;
                return self.inner.send(downgraded).await;
            }
            self.inner.send(payload).await
        })
    }

    fn recv<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFut<'async_trait, Result<Option<Vec<u8>>, TransportError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let Some(bytes) = self.inner.recv().await? else {
                return Ok(None);
            };
            if matches!(self.fault, VersionFault::DowngradeWelcomeToV4)
                && let Ok(ServerFrame::Welcome {
                    server,
                    latest_seq,
                    link,
                    ..
                }) = serde_json::from_slice::<ServerFrame>(&bytes)
            {
                let downgraded = serde_json::to_vec(&ServerFrame::Welcome {
                    protocol_version: 4,
                    server,
                    latest_seq,
                    link,
                    lan_addrs: Vec::new(),
                })
                .map_err(|e| TransportError::Codec(e.to_string()))?;
                return Ok(Some(downgraded));
            }
            Ok(Some(bytes))
        })
    }

    fn close<'life0, 'async_trait>(&'life0 self) -> BoxFut<'async_trait, Result<(), TransportError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.close().await })
    }

    fn close_now(&self) {
        self.inner.close_now();
    }

    fn peer_label(&self) -> String {
        self.inner.peer_label()
    }

    fn unlock_large_frames<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxFut<'async_trait, Result<(), TransportError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.unlock_large_frames().await })
    }
}

struct VersionRewriteDialer {
    fault: VersionFault,
    dials: Arc<AtomicUsize>,
}

impl Dialer for VersionRewriteDialer {
    fn connect<'life0, 'life1, 'async_trait>(
        &'life0 self,
        endpoint: &'life1 Endpoint,
    ) -> BoxFut<'async_trait, Result<Box<dyn Channel>, TransportError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.dials.fetch_add(1, Ordering::AcqRel);
            let inner = MeshDialer.connect(endpoint).await?;
            Ok(Box::new(VersionRewriteChannel {
                inner,
                fault: self.fault,
            }) as Box<dyn Channel>)
        })
    }
}

#[tokio::test]
async fn gateway_rejects_v4_hello_and_malformed_first_frames_with_protocol_mismatch()
-> Result<(), String> {
    let data = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;

    let v4_unauth = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: 4,
        token: None,
        since_seq: None,
    })
    .map_err(|e| e.to_string())?;
    let detail_unauth = send_first_and_expect_mismatch(
        running.ws_url(),
        running.pub_key(),
        v4_unauth,
        "匿名 v4 Hello",
    )
    .await?;
    assert!(
        detail_unauth.contains(&PROTOCOL_VERSION.to_string()) && detail_unauth.contains('4'),
        "拒绝详情应标明双方版本号: {detail_unauth}"
    );

    let v4_auth = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: 4,
        token: Some(running.token().to_owned()),
        since_seq: Some(0),
    })
    .map_err(|e| e.to_string())?;
    let detail_auth = send_first_and_expect_mismatch(
        running.ws_url(),
        running.pub_key(),
        v4_auth,
        "携带有效凭证 v4 Hello",
    )
    .await?;
    assert!(
        detail_auth.contains(&PROTOCOL_VERSION.to_string()) && detail_auth.contains('4'),
        "鉴权前拒绝详情应标明双方版本号: {detail_auth}"
    );

    let future_ver = PROTOCOL_VERSION + 1;
    let future_hello = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: future_ver,
        token: None,
        since_seq: None,
    })
    .map_err(|e| e.to_string())?;
    let detail_future = send_first_and_expect_mismatch(
        running.ws_url(),
        running.pub_key(),
        future_hello,
        "超前版本 Hello",
    )
    .await?;
    assert!(detail_future.contains(&future_ver.to_string()));

    let non_hello =
        serde_json::to_vec(&ClientFrame::Heartbeat { ts: 42 }).map_err(|e| e.to_string())?;
    send_first_and_expect_mismatch(
        running.ws_url(),
        running.pub_key(),
        non_hello,
        "非 Hello 首帧",
    )
    .await?;

    send_first_and_expect_mismatch(
        running.ws_url(),
        running.pub_key(),
        b"{not-valid-json".to_vec(),
        "畸形 JSON 首帧",
    )
    .await?;

    let oversized = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: Some("t".repeat(17 * 1024)),
        since_seq: None,
    })
    .map_err(|e| e.to_string())?;
    send_first_and_expect_mismatch(
        running.ws_url(),
        running.pub_key(),
        oversized,
        "超长 Hello 首帧",
    )
    .await?;

    // 连续拒绝多种异常握手后，真实 Hub 仍保持健康并可正常服务合法 v5 连接。
    let (pool, _) = running.connect("e2e-v5-healthy").await?;
    let sessions = rpc_expect!(
        &pool,
        "e2e-v5-healthy",
        Command::ListSessions {
            include_archived: false,
            query: None,
        },
        Reply::Sessions { sessions } => sessions
    );
    assert!(sessions.is_empty());

    let _ = pool.disconnect("e2e-v5-healthy").await;
    running.shutdown_async().await;
    Ok(())
}

async fn assert_hub_pool_protocol_mismatch(
    ws_url: &str,
    pub_key: &str,
    token: &str,
    hub_id: &str,
    fault: VersionFault,
) -> Result<(), String> {
    let dials = Arc::new(AtomicUsize::new(0));
    let pool = HubPool::new(Arc::new(VersionRewriteDialer {
        fault,
        dials: Arc::clone(&dials),
    }));
    let mut events = pool.subscribe();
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
    .map_err(|e| format!("发起 {hub_id} 建连失败: {e}"))?;

    pairing::wait_disconnected_code(
        &pool,
        hub_id,
        &mut events,
        ErrorCode::ProtocolMismatch,
        true,
    )
    .await?;

    // 确认错误状态可观测且后续 RPC 明确失败，不发生静默重试或二次拨号。
    assert!(matches!(
        pool.state(hub_id).await,
        Some(ConnectionState::Disconnected { reason: Some(ref err) })
            if err.code == ErrorCode::ProtocolMismatch
    ));
    assert!(
        pool.send_command(
            hub_id,
            Command::ListSessions {
                include_archived: false,
                query: None,
            },
        )
        .await
        .is_err(),
        "ProtocolMismatch 断连后指令应明确失败"
    );
    assert_eq!(
        dials.load(Ordering::Acquire),
        1,
        "收到 ProtocolMismatch 后不应继续自动重连"
    );
    // 负向观测窗口须严格大于首次最大抖动退避（250ms）并留足高负载 CI 调度余量。
    let next_unexpected = timeout(Duration::from_millis(600), async {
        loop {
            match events.recv().await {
                Ok(HubEvent::StateChanged { hub_id: id, state }) if id == hub_id => {
                    return Some(state);
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
    .await;
    assert!(
        next_unexpected.is_err(),
        "ProtocolMismatch 后不应再有状态重连流转: {next_unexpected:?}"
    );
    assert_eq!(
        dials.load(Ordering::Acquire),
        1,
        "观测窗口结束后拨号次数仍必须保持为 1"
    );

    let _ = pool.disconnect(hub_id).await;
    Ok(())
}

#[tokio::test]
async fn hub_pool_surfaces_protocol_mismatch_without_retry_loop() -> Result<(), String> {
    let data = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;

    assert_hub_pool_protocol_mismatch(
        running.ws_url(),
        running.pub_key(),
        running.token(),
        "e2e-v4-client",
        VersionFault::DowngradeHelloToV4,
    )
    .await?;

    assert_hub_pool_protocol_mismatch(
        running.ws_url(),
        running.pub_key(),
        running.token(),
        "e2e-v4-server",
        VersionFault::DowngradeWelcomeToV4,
    )
    .await?;

    running.shutdown_async().await;
    Ok(())
}
