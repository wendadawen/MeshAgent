//! 连接握手、协议版本核验、鉴权与断线补齐游标初始化。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, PROTOCOL_VERSION, ServerFrame, ServerInfo,
};
use mesh_transport::Channel;
use tokio::sync::{OwnedSemaphorePermit, broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::stream_sync::{ChildSessionCache, VisibleLatest, visible_latest_seq};

/// 未认证连接最长存活时长与单帧大小上限（仅用于单次兑换配对码）。
const UNAUTH_CONN_TTL: Duration = Duration::from_secs(8);
const UNAUTH_MAX_FRAME_BYTES: usize = 16 * 1024;
/// 含 `read_hello` 与鉴权/查库在内的整段握手总超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 拒帧关闭前最长等待时间，防止写阻塞连接拖住未认证槽位、焦点回收与连接退出。
pub(super) const REJECT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// `Welcome` 首帧写出最长等待时间，防止写阻塞连接长期占用 `unauth_conns` 与焦点槽位。
const WELCOME_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn reject_with_timeout(
    writer: &crate::gateway::stream_sync::OutboundWriter,
    error: ErrorPayload,
) {
    if tokio::time::timeout(REJECT_CLOSE_TIMEOUT, writer.reject_and_close(error))
        .await
        .is_err()
    {
        writer.abort();
    }
}

/// 在有界超时内写出 `Welcome` 首帧，同时响应停机、热切取消与同 Link 淘汰信号。
pub(super) async fn send_welcome_bounded(
    writer: &crate::gateway::stream_sync::OutboundWriter,
    welcome: ServerFrame,
    mut shutdown_rx: watch::Receiver<bool>,
    mut extra_cancel: Option<watch::Receiver<bool>>,
    mut evict_rx: Option<watch::Receiver<bool>>,
) -> bool {
    if *shutdown_rx.borrow()
        || extra_cancel.as_ref().is_some_and(|rx| *rx.borrow())
        || evict_rx.as_ref().is_some_and(|rx| *rx.borrow())
    {
        return false;
    }
    tokio::select! {
        biased;
        _ = wait_watch_true_local(&mut shutdown_rx) => false,
        _ = wait_cancel_pair(&mut extra_cancel, &mut evict_rx) => false,
        res = tokio::time::timeout(WELCOME_WRITE_TIMEOUT, writer.send_and_wait(true, welcome)) => {
            res.unwrap_or(false)
        }
    }
}

/// 未认证连接的帧数、请求数与存活截止守卫（仅允许单次配对兑换与建连探活）。
pub(super) struct UnauthGuard {
    deadline: Option<tokio::time::Instant>,
    frames: u8,
    requests: u8,
}

impl UnauthGuard {
    pub(super) fn new(authenticated: bool) -> Self {
        Self {
            deadline: (!authenticated).then(|| tokio::time::Instant::now() + UNAUTH_CONN_TTL),
            frames: 0,
            requests: 0,
        }
    }

    pub(super) async fn wait_deadline(&self) {
        match self.deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    /// 解析入站客户端帧并执行未认证帧数/体积/请求上限校验。
    /// 返回 `Ok(Some(frame))` 继续处理，`Ok(None)` 跳过当前帧，`Err(())` 立即断开。
    pub(super) async fn decode_frame(
        &mut self,
        bytes: &[u8],
        writer: &crate::gateway::stream_sync::OutboundWriter,
    ) -> Result<Option<ClientFrame>, ()> {
        use crate::gateway::stream_sync::{SendState, parse_malformed_request};
        use mesh_protocol::RpcResult;

        let authenticated = self.deadline.is_none();
        if !authenticated {
            if bytes.len() > UNAUTH_MAX_FRAME_BYTES {
                tracing::warn!("未认证连接发送超大帧，已断开");
                return Err(());
            }
            self.frames = self.frames.saturating_add(1);
            if self.frames > 3 {
                reject_with_timeout(writer, ErrorCode::Unauthorized.into()).await;
                return Err(());
            }
        }
        let frame = match serde_json::from_slice::<ClientFrame>(bytes) {
            Ok(frame) => frame,
            Err(err) => {
                let err_msg = err.to_string();
                if authenticated
                    && let Some((id, code, detail)) = parse_malformed_request(bytes, &err_msg)
                {
                    tracing::warn!(?code, "请求帧解析失败: {err}");
                    let result = RpcResult::Err(ErrorPayload::new(code, detail));
                    if matches!(
                        writer.try_send_control(ServerFrame::Response { id, result }),
                        SendState::Sent
                    ) {
                        return Ok(None);
                    }
                } else {
                    tracing::warn!("无法解析的帧，断开连接: {err}");
                }
                return Err(());
            }
        };
        match frame {
            ClientFrame::PairingSaved { .. } if authenticated => return Err(()),
            _ if authenticated => return Ok(Some(frame)),
            ClientFrame::Request { .. } => {
                self.requests = self.requests.saturating_add(1);
                if self.requests > 1 {
                    reject_with_timeout(writer, ErrorCode::Unauthorized.into()).await;
                    return Err(());
                }
            }
            ClientFrame::PairingSaved { .. } if self.requests == 1 => self.requests += 1,
            ClientFrame::Hello { .. } | ClientFrame::PairingSaved { .. } => return Err(()),
            ClientFrame::Heartbeat { .. } => {}
        }
        Ok(Some(frame))
    }
}

pub(super) async fn confirm_saved(state: &AppState, peer: &str, frame: ClientFrame) -> bool {
    if let ClientFrame::PairingSaved {
        token: t,
        previous_token: p,
    } = frame
    {
        let auth = &state.auth;
        match auth.confirm_saved(peer, &t, p.as_deref()).await {
            Ok(_) => super::router::notify_hub(state, mesh_protocol::HubScope::Links).await,
            Err(err) => tracing::warn!("确认配对失败: {err}"),
        }
    }
    false
}

/// 断线补齐与实时推流共享的游标状态。
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SyncCursor {
    pub(super) last_sent: u64,
    pub(super) catchup_until: Option<u64>,
    pub(super) initial_raw_seq: Option<u64>,
    pub(super) force_resync: bool,
}

pub(super) struct Handshake {
    pub(super) principal: Option<Principal>,
    pub(super) unauth_permit: Option<OwnedSemaphorePermit>,
    pub(super) revocations: broadcast::Receiver<String>,
    pub(super) events: Option<broadcast::Receiver<EventEnvelope>>,
    pub(super) ephemeral: Option<broadcast::Receiver<EventEnvelope>>,
    pub(super) welcome: ServerFrame,
    pub(super) sync: SyncCursor,
    pub(super) child_cache: ChildSessionCache,
    pub(super) lan_addrs_rev: u64,
}

async fn wait_watch_true_local(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

pub(super) async fn wait_opt_watch_true(rx: &mut Option<watch::Receiver<bool>>) {
    match rx.as_mut() {
        Some(receiver) => wait_watch_true_local(receiver).await,
        None => std::future::pending().await,
    }
}

pub(super) async fn wait_cancel_pair(
    extra_cancel: &mut Option<watch::Receiver<bool>>,
    evict_rx: &mut Option<watch::Receiver<bool>>,
) -> &'static str {
    tokio::select! {
        biased;
        _ = wait_opt_watch_true(extra_cancel) => "relay_cancelled",
        _ = wait_opt_watch_true(evict_rx) => "evicted",
    }
}

/// 结算单步补齐结果：仅在真正完成且无待下发 `StreamResync` 时重置补齐页。
pub(super) fn settle_catchup_step(
    catchup: &mut crate::gateway::stream_sync::CatchupPage<'_>,
    sync: &mut SyncCursor,
    cursor: u64,
    done: bool,
) {
    sync.last_sent = cursor;
    if done
        || (!catchup.has_pending_resync()
            && sync
                .catchup_until
                .is_some_and(|target| sync.last_sent >= target))
    {
        if let Some(raw) = sync.initial_raw_seq.take() {
            sync.last_sent = sync.last_sent.max(raw);
        }
        *catchup = crate::gateway::stream_sync::CatchupPage::default();
        sync.catchup_until = None;
    }
}

pub(super) async fn handshake(
    channel: &dyn Channel,
    peer: &str,
    state: &Arc<AppState>,
    mut extra_cancel: Option<watch::Receiver<bool>>,
) -> Result<Handshake, Option<ErrorPayload>> {
    let mut shutdown_rx = state.shutdown_rx.clone();
    if *shutdown_rx.borrow() || extra_cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(None);
    }
    tokio::select! {
        biased;
        _ = wait_watch_true_local(&mut shutdown_rx) => Err(None),
        _ = wait_opt_watch_true(&mut extra_cancel) => Err(None),
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake_inner(channel, peer, state)) => {
            match res {
                Ok(out) => out,
                Err(_) => Err(Some(ErrorCode::Timeout.into())),
            }
        }
    }
}

async fn handshake_inner(
    channel: &dyn Channel,
    peer: &str,
    state: &Arc<AppState>,
) -> Result<Handshake, Option<ErrorPayload>> {
    // 预握手槽仅覆盖 read_hello 读帧阶段，读完即释放，绝不在鉴权或查库期间阻塞正常 Link 登录。
    let (protocol_version, hello_token, since_seq) = {
        let _pre_hello_permit = Arc::clone(&state.pre_hello_conns)
            .try_acquire_owned()
            .map_err(|_| {
                Some(ErrorPayload::new(
                    ErrorCode::RateLimited,
                    "握手并发连接已达上限，请稍后重试",
                ))
            })?;
        read_hello(channel).await.map_err(Some)?
    };
    if protocol_version != PROTOCOL_VERSION {
        let detail = format!("Hub {PROTOCOL_VERSION}，Link {protocol_version}");
        return Err(Some(ErrorPayload::new(ErrorCode::ProtocolMismatch, detail)));
    }

    // 先订阅撤销广播再做鉴权，消除建连握手期间的 TOCTOU 逃逸窗口。
    let revocations = state.auth.subscribe_revocations();
    let mut unauth_permit = None;
    let principal = if let Some(token) = hello_token.as_deref() {
        let (principal, first) = state
            .auth
            .authenticate_with_status(peer, token)
            .await
            .map_err(|err| Some(err.into()))?;
        if first {
            super::router::notify_hub(state, mesh_protocol::HubScope::Links).await;
        }
        if let Err(err) = channel.unlock_large_frames().await {
            tracing::warn!(%peer, "鉴权后放行大帧限额失败，关闭连接: {err}");
            return Err(None);
        }
        Some(principal)
    } else {
        let permit = Arc::clone(&state.unauth_conns)
            .try_acquire_owned()
            .map_err(|_| {
                Some(ErrorPayload::new(
                    ErrorCode::RateLimited,
                    "未认证配对连接数已达上限，请稍后重试",
                ))
            })?;
        unauth_permit = Some(permit);
        None
    };

    let events = principal.as_ref().map(|_| state.sessions.subscribe());
    let ephemeral = principal.as_ref().map(|_| state.ephemeral_tx.subscribe());
    let mut child_cache = ChildSessionCache::default();
    let (server, raw_seq, visible, link) = if let Some(auth_principal) = principal.as_ref() {
        let raw_seq = state.store.latest_seq().await.map_err(|e| Some(e.into()))?;
        let visible = visible_latest_seq(state, &mut child_cache, raw_seq)
            .await
            .map_err(|e| Some(e.into()))?;
        let link = state
            .auth
            .link(&auth_principal.link_id)
            .await
            .map_err(|e| Some(e.into()))?;
        (state.server_info().await, raw_seq, visible, Some(link))
    } else {
        // 未认证连接最小化暴露，不泄漏 node_id、主机名、本机路径与真实事件活动序号。
        (
            ServerInfo {
                node_id: String::new(),
                name: String::new(),
                version: state.meta.version.clone(),
                platform: String::new(),
                data_dir: String::new(),
                log_path: String::new(),
            },
            0,
            VisibleLatest::Seq(0),
            None,
        )
    };
    let (welcome_seq, sync) = build_sync_cursor(principal.is_some(), since_seq, raw_seq, visible);
    let (lan_addrs_rev, lan_addrs) = if principal.is_some() {
        state.remote_lan_addrs_snapshot()
    } else {
        (0, Vec::new())
    };
    Ok(Handshake {
        principal,
        unauth_permit,
        revocations,
        events,
        ephemeral,
        welcome: ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server,
            latest_seq: welcome_seq,
            link,
            lan_addrs,
        },
        sync,
        child_cache,
        lan_addrs_rev,
    })
}

/// 根据认证态、客户端断线游标与尾部可见性计算 `Welcome.latest_seq` 和补齐游标。
pub(super) fn build_sync_cursor(
    authenticated: bool,
    since_seq: Option<u64>,
    raw_seq: u64,
    visible: VisibleLatest,
) -> (u64, SyncCursor) {
    if !authenticated {
        return (0, SyncCursor::default());
    }
    match visible {
        VisibleLatest::Seq(visible_seq) => {
            let sync = match since_seq {
                Some(since) if since < visible_seq => SyncCursor {
                    last_sent: since,
                    catchup_until: Some(visible_seq),
                    initial_raw_seq: Some(raw_seq),
                    force_resync: false,
                },
                Some(since) if since > raw_seq => SyncCursor {
                    last_sent: raw_seq,
                    catchup_until: Some(visible_seq),
                    initial_raw_seq: Some(raw_seq),
                    force_resync: true,
                },
                _ => SyncCursor {
                    last_sent: raw_seq,
                    catchup_until: None,
                    initial_raw_seq: None,
                    force_resync: false,
                },
            };
            // 客户端可能因订阅子会话而收到过默认不可见的尾部正文：对外水位不得低于它已确认的合法进度，
            // 否则会被误判为 Hub 重建。
            let acked = since_seq.filter(|&since| since <= raw_seq).unwrap_or(0);
            (visible_seq.max(acked), sync)
        }
        VisibleLatest::Oversized(oversized_seq) => {
            // 尾部存在超过单帧上限的可见父事件：游标早于该事件或超前于服务端时，
            // 显式下发 `StreamResync { latest_seq: raw_seq }`，绝不静默跳过尾部大事件。
            let sync = match since_seq {
                Some(since) if since < oversized_seq || since > raw_seq => SyncCursor {
                    last_sent: raw_seq,
                    catchup_until: Some(raw_seq),
                    initial_raw_seq: Some(raw_seq),
                    force_resync: true,
                },
                _ => SyncCursor {
                    last_sent: raw_seq,
                    catchup_until: None,
                    initial_raw_seq: None,
                    force_resync: false,
                },
            };
            (raw_seq, sync)
        }
        VisibleLatest::Exhausted => {
            let sync = match since_seq {
                Some(_) => SyncCursor {
                    last_sent: raw_seq,
                    catchup_until: Some(raw_seq),
                    initial_raw_seq: Some(raw_seq),
                    force_resync: true,
                },
                None => SyncCursor {
                    last_sent: raw_seq,
                    catchup_until: None,
                    initial_raw_seq: None,
                    force_resync: false,
                },
            };
            (raw_seq, sync)
        }
    }
}

async fn read_hello(
    channel: &dyn Channel,
) -> Result<(u16, Option<String>, Option<u64>), ErrorPayload> {
    let bytes = match tokio::time::timeout(Duration::from_secs(5), channel.recv()).await {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) | Ok(Err(_)) => return Err(ErrorCode::Disconnected.into()),
        Err(_) => return Err(ErrorCode::Timeout.into()),
    };
    if bytes.len() > 16 * 1024 {
        return Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            "Hello 帧超出大小上限",
        ));
    }
    match serde_json::from_slice::<ClientFrame>(&bytes) {
        Ok(ClientFrame::Hello {
            protocol_version,
            token,
            since_seq,
        }) => Ok((protocol_version, token, since_seq)),
        Ok(_) => Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            "首帧不是 Hello",
        )),
        Err(err) => {
            tracing::warn!("握手帧解析失败: {err}");
            Err(ErrorPayload::new(
                ErrorCode::ProtocolMismatch,
                "握手帧格式无效",
            ))
        }
    }
}

pub(super) fn validate_focus_args(
    session_id: Option<&str>,
    stream: &mesh_protocol::StreamFilter,
) -> Result<(), ErrorPayload> {
    if let Some(sid) = session_id
        && !sid.is_empty()
    {
        crate::gateway::router::validate_id(sid, "会话 ID")?;
    }
    if let mesh_protocol::StreamFilter::Session { session_id: sid } = stream
        && !sid.is_empty()
    {
        crate::gateway::router::validate_id(sid, "会话 ID")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_never_reports_below_client_progress_unless_hub_was_rebuilt() {
        let welcome = |since| build_sync_cursor(true, since, 20, VisibleLatest::Seq(12)).0;
        // 尾部 13..=20 是默认过滤的子会话正文，已订阅该子会话的客户端可能已收到 18。
        assert_eq!(welcome(Some(18)), 18);
        assert_eq!(welcome(Some(5)), 12);
        assert_eq!(welcome(None), 12);
        // 游标超前于真实库尾才是重建。
        let (seq, sync) = build_sync_cursor(true, Some(30), 20, VisibleLatest::Seq(12));
        assert_eq!(seq, 12);
        assert!(sync.force_resync);
    }

    #[test]
    fn oversized_tail_forces_resync_only_when_cursor_missed_it_or_is_ahead() {
        let (welcome, sync) = build_sync_cursor(true, Some(10), 19, VisibleLatest::Oversized(16));
        assert_eq!(welcome, 19);
        assert!(sync.force_resync);
        assert_eq!(sync.catchup_until, Some(19));

        // 游标已越过超大父事件（尾部仅剩不可见子事件）时不再循环触发重同步。
        let (welcome_done, sync_done) =
            build_sync_cursor(true, Some(16), 19, VisibleLatest::Oversized(16));
        assert_eq!(welcome_done, 19);
        assert!(!sync_done.force_resync);
        assert_eq!(sync_done.catchup_until, None);
        assert_eq!(sync_done.last_sent, 19);

        let (welcome_ahead, sync_ahead) =
            build_sync_cursor(true, Some(25), 19, VisibleLatest::Oversized(16));
        assert_eq!(welcome_ahead, 19);
        assert!(sync_ahead.force_resync);
        assert_eq!(sync_ahead.catchup_until, Some(19));
    }

    #[test]
    fn large_request_id_and_decode_error_classification_work() {
        use crate::gateway::stream_sync::{classify_decode_error, request_id};
        let pad = "a".repeat(70 * 1024);
        let unknown = format!(
            r#"{{"frame":"request","id":42,"command":{{"type":"no_such_cmd","pad":"{pad}"}}}}"#
        );
        assert_eq!(request_id(unknown.as_bytes()), Some(42));
        let unknown_err = serde_json::from_slice::<ClientFrame>(unknown.as_bytes())
            .expect_err("unknown command must fail")
            .to_string();
        assert_eq!(
            classify_decode_error(unknown.as_bytes(), &unknown_err).0,
            ErrorCode::Unsupported
        );

        let retired = br#"{"frame":"request","id":44,"command":{"type":"create_pairing_code","level":"write"}}"#;
        let retired_err = serde_json::from_slice::<ClientFrame>(retired)
            .expect_err("retired field must fail")
            .to_string();
        assert_eq!(
            classify_decode_error(retired, &retired_err).0,
            ErrorCode::Unsupported
        );

        let bad_arg = format!(
            r#"{{"frame":"request","id":43,"command":{{"type":"send_message","session_id":123,"pad":"{pad}"}}}}"#
        );
        assert_eq!(request_id(bad_arg.as_bytes()), Some(43));
        let bad_err = serde_json::from_slice::<ClientFrame>(bad_arg.as_bytes())
            .expect_err("bad arg must fail")
            .to_string();
        assert_eq!(
            classify_decode_error(bad_arg.as_bytes(), &bad_err).0,
            ErrorCode::InvalidInput
        );

        let bad_cmd_shape = br#"{"frame":"request","id":45,"command":123}"#;
        let parsed = crate::gateway::stream_sync::parse_malformed_request(bad_cmd_shape, "");
        assert_eq!(
            parsed.map(|(id, code, _)| (id, code)),
            Some((45, ErrorCode::Unsupported))
        );
    }

    #[tokio::test]
    async fn handshake_returns_immediately_when_extra_cancel_is_set()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let (ch, _in_tx, _out_rx) = crate::gateway::tests::TestChannel::pair(None, None);
        let (_tx, rx) = watch::channel(true);
        let res = handshake(ch.as_ref(), "127.0.0.1:0", &state, Some(rx)).await;
        assert!(matches!(res, Err(None)));
        Ok(())
    }

    #[tokio::test]
    async fn send_welcome_bounded_exits_immediately_on_cancel_or_evict()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let (ch, _in_tx, _out_rx) = crate::gateway::tests::TestChannel::pair(None, None);
        let (writer, task) = crate::gateway::stream_sync::OutboundWriter::spawn(Arc::from(ch));
        let (_tx, evict_rx) = watch::channel(true);
        let welcome = ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: state.server_info().await,
            latest_seq: 0,
            link: None,
            lan_addrs: Vec::new(),
        };
        let sent = send_welcome_bounded(
            &writer,
            welcome,
            state.shutdown_rx.clone(),
            None,
            Some(evict_rx),
        )
        .await;
        assert!(!sent);
        writer.abort();
        drop(writer);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        Ok(())
    }
}
