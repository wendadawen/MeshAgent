//! 配对撤销、断线补齐与帧发送辅助。

use std::collections::HashMap;

use mesh_protocol::{ErrorPayload, Event, EventEnvelope, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::broadcast;

use crate::gateway::AppState;
use crate::gateway::auth::{AuthService, Principal};
use crate::sessions::SessionError;
use crate::storage::StoreError;

/// 交错补齐单步批量上限，确保大积压重连期间及时让出给入站心跳、紧急指令与撤销。
const CATCHUP_CHUNK_LIMIT: u32 = 16;
const VISIBLE_SEQ_SCAN_PAGE: u32 = 64;
const MAX_VISIBLE_SEQ_SCAN_PAGES: usize = 32;
const CHILD_CACHE_CAP: usize = 512;

#[path = "frame_fit.rs"]
mod frame_fit;
#[cfg(test)]
pub(super) use crate::gateway::stream_budget::QueuedDataItem;
pub(super) use crate::gateway::stream_budget::{OutboundWriter, SendState, estimate_frame_bytes};
pub(in crate::gateway) use frame_fit::send_frame;
use frame_fit::{FRAME_BUDGET, fit_frame};

/// 精确可见水位查询结果：区分“精确可见序号”“尾部超单帧上限父事件”与“扫描页耗尽”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VisibleLatest {
    Seq(u64),
    Oversized(u64),
    Exhausted,
}

/// 单连接级子会话归属 LRU 缓存：全局流仅推送子会话的状态、审批、提问与协作进度，不广播其海量正文与工具输出。
#[derive(Default)]
pub(super) struct ChildSessionCache {
    entries: HashMap<String, (bool, u64)>,
    tick: u64,
}

impl ChildSessionCache {
    pub(super) async fn should_skip_for_link(
        &mut self,
        state: &AppState,
        envelope: &EventEnvelope,
    ) -> Result<bool, SessionError> {
        if let Event::SessionUpdated { session } = &envelope.event {
            self.record(&session.id, session.parent_id.is_some());
            return Ok(false);
        }
        let Some(sid) = envelope.session_id.as_deref() else {
            return Ok(false);
        };
        if !is_heavy_session_body_event(&envelope.event) {
            return Ok(false);
        }
        self.is_child(state, sid).await
    }

    async fn is_child(&mut self, state: &AppState, sid: &str) -> Result<bool, SessionError> {
        if let Some((is_child, last_used)) = self.entries.get_mut(sid) {
            self.tick = self.tick.wrapping_add(1);
            *last_used = self.tick;
            return Ok(*is_child);
        }
        match state.sessions.get_session(sid).await {
            Ok(session) => {
                let is_child = session.parent_id.is_some();
                self.record(sid, is_child);
                Ok(is_child)
            }
            // 会话不存在时不写入缓存且按可见处理（绝不误杀正文），瞬态存储报错则显式上抛由调用方退回补齐/断连。
            Err(SessionError::NotFound(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn record(&mut self, sid: &str, is_child: bool) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(sid) {
            *entry = (is_child, self.tick);
            return;
        }
        if self.entries.len() >= CHILD_CACHE_CAP
            && let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&lru_key);
        }
        self.entries.insert(sid.to_owned(), (is_child, self.tick));
    }
}

/// 高频正文与工具流水（非聚焦会话按 `StreamFilter` 跳过，切回后由 `get_session` 一次补齐）。
/// 保留 `UserMessage` / `UserSteered` 等低频控制事件，保证队列消费与缓存失效信号零遗漏。
pub(super) fn is_stream_body_event(event: &Event) -> bool {
    matches!(
        event,
        Event::TextDelta { .. }
            | Event::ThinkingDelta { .. }
            | Event::StreamRollback { .. }
            | Event::ToolStarted { .. }
            | Event::ToolFinished { .. }
    )
}

/// 属于子会话高吞吐正文/工具流水；仅当连接显式聚焦该子会话或按需展开子轮次时放行，不占全局实时通道。
pub(super) fn is_heavy_session_body_event(event: &Event) -> bool {
    is_stream_body_event(event)
        || matches!(event, Event::UserMessage { .. } | Event::UserSteered { .. })
}

/// 判断是否属于可能返回数 MiB 负载的重型只读指令（按 Link 共享并发上限，防进队前峰值内存暴涨）。
pub(super) fn is_heavy_read_command(command: &mesh_protocol::Command) -> bool {
    use mesh_protocol::Command as C;
    matches!(
        command,
        C::GetSession { .. }
            | C::GetSessionHistory { .. }
            | C::GetCollabTurnEvents { .. }
            | C::WorkspaceReadFile { .. }
            | C::WorkspaceReadFileChunk { .. }
            | C::WorkspaceSearchFiles { .. }
            | C::WorkspaceGitGraph { .. }
            | C::WorkspaceGitDiff { .. }
            | C::WorkspaceGitCommit { .. }
            | C::WorkspaceGitBranchDiff { .. }
            | C::WebRemoteSnapshot { .. }
            | C::ReadServerLog { .. }
            | C::BgTaskLog { .. }
    )
}

/// 结合静态子会话归属结论与连接实时焦点过滤，单一真源判定该事件是否应跳过发送：
/// - 子会话重正文事件仅放行给显式订阅该子会话的活跃连接（`StreamFilter::Session(child_id)`），其余一律跳过；
/// - 顶层会话高频正文/工具流按连接声明的 `StreamFilter` 过滤。
pub(super) fn should_skip_for_conn(
    state: &AppState,
    conn_id: Option<uuid::Uuid>,
    envelope: &EventEnvelope,
    is_child_heavy: bool,
) -> bool {
    if is_child_heavy {
        return !conn_id.is_some_and(|id| {
            state
                .focus
                .is_watching_session(id, envelope.session_id.as_deref())
        });
    }
    conn_id.is_some_and(|id| {
        is_stream_body_event(&envelope.event)
            && state
                .focus
                .should_skip_body_stream(id, envelope.session_id.as_deref())
    })
}

/// 握手前告知对端拒绝原因并关闭连接（此时尚未启动并发出站写任务）。
pub(super) async fn reject(channel: &dyn Channel, error: ErrorPayload) {
    let _ = send_frame(channel, ServerFrame::Rejected { error }).await;
    let _ = channel.close().await;
}

/// 从 `raw_latest_seq` 倒序跳过对 Link 不可见的子会话正文（SQL 层直接过滤）与超预算帧，算出精确可见水位。
pub(super) async fn visible_latest_seq(
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    raw_latest_seq: u64,
) -> Result<VisibleLatest, StoreError> {
    visible_latest_seq_with_budget(state, child_cache, raw_latest_seq, FRAME_BUDGET).await
}

async fn visible_latest_seq_with_budget(
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    raw_latest_seq: u64,
    budget: usize,
) -> Result<VisibleLatest, StoreError> {
    if raw_latest_seq == 0 {
        return Ok(VisibleLatest::Seq(0));
    }
    // 先仅查单条可见序号索引：若顶层可见序号未变则复用缓存，避免每次建连重复水合 16 MiB 图片。
    let top_probe = state
        .store
        .recent_visible_event_seqs(raw_latest_seq, 1)
        .await?;
    let Some(&top_seq) = top_probe.first() else {
        return Ok(VisibleLatest::Seq(0));
    };
    if let Some((cached_top, cached_budget, cached)) = *state.visible_latest_cache.lock().await
        && cached_top == top_seq
        && cached_budget == budget
    {
        return Ok(cached);
    }
    let mut through = raw_latest_seq;
    let mut resolved = None;
    'scan: for _ in 0..MAX_VISIBLE_SEQ_SCAN_PAGES {
        if through == 0 {
            resolved = Some(VisibleLatest::Seq(0));
            break;
        }
        let page = state
            .store
            .recent_visible_event_seqs(through, VISIBLE_SEQ_SCAN_PAGE)
            .await?;
        let Some(&lowest) = page.last() else {
            resolved = Some(VisibleLatest::Seq(0));
            break;
        };
        through = lowest.saturating_sub(1);
        for seq in page {
            let before = (seq < i64::MAX as u64).then_some(seq + 1);
            let Some(envelope) = state.store.list_recent_events(before, 1).await?.pop() else {
                resolved = Some(VisibleLatest::Seq(0));
                break 'scan;
            };
            if envelope.seq != seq {
                continue;
            }
            let skip = child_cache
                .should_skip_for_link(state, &envelope)
                .await
                .map_err(|err| StoreError::Query(err.to_string()))?;
            if skip {
                continue;
            }
            // 可见父事件超出单帧上限时绝不静默跳回旧序号，显式返回 `Oversized(seq)` 触发 `StreamResync`。
            resolved = Some(
                if fit_frame(ServerFrame::Event { envelope }, budget, false)
                    .is_ok_and(|out| out.is_some())
                {
                    VisibleLatest::Seq(seq)
                } else {
                    VisibleLatest::Oversized(seq)
                },
            );
            break 'scan;
        }
    }
    let result = resolved.unwrap_or(if through == 0 {
        VisibleLatest::Seq(0)
    } else {
        VisibleLatest::Exhausted
    });
    *state.visible_latest_cache.lock().await = Some((top_seq, budget, result));
    Ok(result)
}

#[path = "catchup.rs"]
mod catchup;
pub(super) use catchup::CatchupPage;

/// 只关心本连接。广播滞后时以持久化记录为准，避免漏掉对本机的撤销。
pub(super) async fn wait_revoked(
    auth: &AuthService,
    principal: Option<&Principal>,
    mut rx: broadcast::Receiver<String>,
) {
    let Some(principal) = principal else {
        return std::future::pending().await;
    };
    loop {
        match rx.recv().await {
            Ok(id) if id == principal.link_id => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if auth.link(&principal.link_id).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[derive(serde::Deserialize)]
struct MalformedRequestHeader<'a> {
    frame: std::borrow::Cow<'a, str>,
    id: u64,
    #[serde(default)]
    command: Option<MaybeCommandTag<'a>>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum MaybeCommandTag<'a> {
    Tagged {
        #[serde(rename = "type")]
        kind: Option<std::borrow::Cow<'a, str>>,
    },
    Other(serde::de::IgnoredAny),
}

fn classify_command_kind(
    kind: Option<std::borrow::Cow<'_, str>>,
    err_msg: &str,
) -> (mesh_protocol::ErrorCode, &'static str) {
    if err_msg.contains("unknown variant") || err_msg.contains("unknown field") {
        return (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式");
    }
    let Some(kind) = kind else {
        return (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式");
    };
    let probe = serde_json::json!({ "type": kind.as_ref() });
    match serde_json::from_value::<mesh_protocol::Command>(probe) {
        Ok(_) => (mesh_protocol::ErrorCode::InvalidInput, "指令参数无效"),
        Err(err) if err.to_string().contains("unknown variant") => {
            (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式")
        }
        Err(_) => (mesh_protocol::ErrorCode::InvalidInput, "指令参数无效"),
    }
}

/// 单次解析畸形请求帧，同时提取请求 `id` 并区分 `InvalidInput` 与 `Unsupported`。
pub(super) fn parse_malformed_request(
    bytes: &[u8],
    err_msg: &str,
) -> Option<(u64, mesh_protocol::ErrorCode, &'static str)> {
    let header: MalformedRequestHeader<'_> = serde_json::from_slice(bytes).ok()?;
    if header.frame != "request" {
        return None;
    }
    let kind = match header.command {
        Some(MaybeCommandTag::Tagged { kind }) => kind,
        Some(MaybeCommandTag::Other(_)) | None => None,
    };
    let (code, detail) = classify_command_kind(kind, err_msg);
    Some((header.id, code, detail))
}

#[cfg(test)]
pub(super) fn request_id(bytes: &[u8]) -> Option<u64> {
    parse_malformed_request(bytes, "").map(|(id, _, _)| id)
}

#[cfg(test)]
pub(super) fn classify_decode_error(
    bytes: &[u8],
    err_msg: &str,
) -> (mesh_protocol::ErrorCode, &'static str) {
    parse_malformed_request(bytes, err_msg).map_or(
        (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式"),
        |(_, c, d)| (c, d),
    )
}

#[cfg(test)]
#[path = "stream_sync_tests.rs"]
mod tests;
