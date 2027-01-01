//! 常驻会话公共生命周期辅助、LIFO 流式写入栈与图片附件白名单校验（由 `session_kit` 统一重导出）。

use std::future::Future;
use std::sync::Arc;

use mesh_protocol::{ErrorPayload, ExternalMcpServer, StreamChannel};
use tokio::sync::watch;

use crate::conn_slot::{ConnClosed, ConnSlot, LiveProcess, on_conn_closed};
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{STOP_DRAIN_TIMEOUT, TurnFlags};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::{DriverEvent, ProviderError};

/// 单条用户消息允许携带的最大图片附件数量（V50-367）。
pub(crate) const MAX_IMAGE_ATTACHMENTS: usize = 16;

/// 等待 `fut` 完成，若会话在此期间停机则立即中止并返回停机错误。
pub(crate) async fn or_stopped<T>(
    flags: &TurnFlags,
    rx: &mut watch::Receiver<bool>,
    fut: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    tokio::select! {
        biased;
        () = async {
            if !flags.is_stopped() {
                let _ = rx.wait_for(|&stopped| stopped).await;
            }
        } => Err(ProviderError::Process("会话已停止".into())),
        res = fut => res,
    }
}

/// 启动受 `stopped_rx` 守护的入站消息泵：停机时有界等待排空，超时则执行 `on_abort` 强停清理。
pub(crate) fn spawn_guarded_pump<P, A>(mut stopped_rx: watch::Receiver<bool>, pump: P, on_abort: A)
where
    P: Future<Output = ()> + Send + 'static,
    A: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let needs_abort = {
            let mut pump = std::pin::pin!(pump);
            tokio::select! {
                biased;
                () = &mut pump => false,
                () = async {
                    let _ = stopped_rx.wait_for(|&stopped| stopped).await;
                } => tokio::time::timeout(STOP_DRAIN_TIMEOUT, &mut pump)
                    .await
                    .is_err(),
            }
        };
        if needs_abort {
            on_abort.await;
        }
    });
}

/// 启动仅持 `Weak` 的后台静默预热任务，失败仅记脱敏调试日志，不阻断会话提前丢弃。
pub(crate) fn spawn_warm_up<S, Fut>(
    state: &Arc<S>,
    driver_name: &'static str,
    is_stopped: fn(&S) -> bool,
    mcp_servers: fn(&S) -> &[ExternalMcpServer],
    warm_fn: impl FnOnce(Arc<S>) -> Fut + Send + 'static,
) -> tokio::task::AbortHandle
where
    S: Send + Sync + 'static,
    Fut: Future<Output = Result<(), ProviderError>> + Send + 'static,
{
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let Some(state) = weak.upgrade() else {
            return;
        };
        if is_stopped(&state) {
            return;
        }
        let mcp_ref = Arc::clone(&state);
        if let Err(err) = warm_fn(state).await {
            tracing::debug!(
                "{driver_name} 后台预热未就绪，将在首轮发送时重试: {}",
                redact_mcp_secrets(&err.to_string(), mcp_servers(&mcp_ref))
            );
        }
    })
    .abort_handle()
}

/// JSON-RPC 连接关闭统一收尾：按槽位所有权摘槽收口 -> 执行驱动清理 -> 非在任连接主动关停。
pub(crate) async fn on_rpc_closed<T, F1, Fut1, F2, Fut2>(
    slot: &ConnSlot<T>,
    rpc: &Arc<JsonRpcClient>,
    is_owner: impl FnOnce(&Arc<T>) -> bool,
    closed: ConnClosed<'_>,
    finish_turn: F1,
    on_cleanup: F2,
) where
    T: LiveProcess,
    F1: FnOnce(u64, bool, Option<ErrorPayload>) -> Fut1,
    Fut1: Future<Output = ()>,
    F2: FnOnce() -> Fut2,
    Fut2: Future<Output = ()>,
{
    let owned = on_conn_closed(slot, is_owner, closed, finish_turn).await;
    on_cleanup().await;
    if !owned {
        rpc.shutdown().await;
    }
}

/// 未落定草稿通道的 LIFO 写入栈（供 Claude 与 Codex 共用，严格对齐前端 `rollbackParts` 尾部边界）。
#[derive(Default)]
pub(crate) struct WriteStack {
    entries: Vec<(StreamChannel, usize)>,
}

impl WriteStack {
    pub(crate) fn push(&mut self, channel: StreamChannel, chars: usize) {
        if chars == 0 {
            return;
        }
        if let Some((last_ch, last_chars)) = self.entries.last_mut()
            && *last_ch == channel
        {
            *last_chars = last_chars.saturating_add(chars);
            return;
        }
        self.entries.push((channel, chars));
    }

    pub(crate) fn pop(&mut self) -> Option<(StreamChannel, usize)> {
        self.entries.pop()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn contains(&self, channel: StreamChannel) -> bool {
        self.entries.iter().any(|(ch, _)| *ch == channel)
    }

    /// 判断 `channel` 的全部未落定草稿是否严格位于写入栈顶（没有被其它通道压在下方）。
    pub(crate) fn is_exclusively_at_top(&self, channel: StreamChannel) -> bool {
        self.entries.last().is_some_and(|(ch, _)| *ch == channel)
            && self.entries.iter().filter(|(ch, _)| *ch == channel).count() == 1
    }

    /// 仅当 `channel` 独占栈顶且栈顶字符数足以覆盖 `chars` 时，才允许向前端发射回滚事件。
    pub(crate) fn can_rollback_chars(&self, channel: StreamChannel, chars: usize) -> bool {
        chars > 0
            && self.is_exclusively_at_top(channel)
            && self.entries.last().is_some_and(|&(_, top)| top >= chars)
    }

    /// 按 LIFO 逆序构造当前未落定草稿的回滚事件列表（不消耗栈）。
    pub(crate) fn rollback_events(&self) -> Vec<DriverEvent> {
        self.entries
            .iter()
            .rev()
            .filter(|(_, chars)| *chars > 0)
            .map(|&(channel, chars)| DriverEvent::StreamRollback { channel, chars })
            .collect()
    }

    /// 按 LIFO 顺序清空写入栈并返回回滚事件列表。
    pub(crate) fn drain_rollback_events(&mut self) -> Vec<DriverEvent> {
        let mut out = Vec::with_capacity(self.entries.len());
        while let Some((channel, chars)) = self.entries.pop() {
            if chars > 0 {
                out.push(DriverEvent::StreamRollback { channel, chars });
            }
        }
        out
    }

    /// 推进 `channel` 已确认字符数并封口位于最后命中确认点之前的跨通道旧草稿，返回被前置封口的异通道字符数。
    pub(crate) fn consume_confirmed(
        &mut self,
        channel: StreamChannel,
        mut confirmed_chars: usize,
    ) -> usize {
        if confirmed_chars == 0 {
            return 0;
        }
        let mut drop_prefix = 0usize;
        let mut pending_other = 0usize;
        let mut sealed_other = 0usize;
        for idx in 0..self.entries.len() {
            let (ch, chars) = self.entries[idx];
            if ch != channel {
                pending_other = pending_other.saturating_add(chars);
                continue;
            }
            sealed_other = sealed_other.saturating_add(pending_other);
            pending_other = 0;
            if chars <= confirmed_chars {
                confirmed_chars -= chars;
                drop_prefix = idx + 1;
                if confirmed_chars == 0 {
                    break;
                }
            } else {
                self.entries[idx].1 -= confirmed_chars;
                drop_prefix = idx;
                break;
            }
        }
        if drop_prefix > 0 {
            self.entries.drain(..drop_prefix);
        }
        sealed_other
    }

    /// 弹出至最后一个 `channel` 项（含）为止的前缀，返回 `(drained_text, drained_thinking)`；未命中时返回 `None`。
    pub(crate) fn drain_through(&mut self, channel: StreamChannel) -> Option<(usize, usize)> {
        let pos = self.entries.iter().rposition(|(ch, _)| *ch == channel)?;
        let mut drained_text = 0usize;
        let mut drained_thinking = 0usize;
        for (ch, chars) in self.entries.drain(..=pos) {
            match ch {
                StreamChannel::Text => drained_text = drained_text.saturating_add(chars),
                StreamChannel::Thinking => {
                    drained_thinking = drained_thinking.saturating_add(chars);
                }
            }
        }
        Some((drained_text, drained_thinking))
    }
}

fn normalize_image_mime(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == ';')
    {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png".to_owned()),
        "image/jpg" | "image/jpeg" => Some("image/jpeg".to_owned()),
        "image/gif" => Some("image/gif".to_owned()),
        "image/webp" => Some("image/webp".to_owned()),
        _ => None,
    }
}

fn is_valid_base64(s: &str) -> bool {
    if s.is_empty() || s.len() % 4 == 1 {
        return false;
    }
    let bytes = s.as_bytes();
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 || (pad > 0 && !bytes.len().is_multiple_of(4)) {
        return false;
    }
    bytes[..bytes.len() - pad]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// 严格校验图片附件：仅放行安全栅格图片 MIME（拒绝 SVG/HTML/CRLF 注入，归一 `image/jpg`），
/// 要求 `data:` URI 含逗号与合法 base64 正文（V50-238 / V50-367）。
pub(crate) fn sanitize_image_attachment(
    mime_type: &str,
    raw_data: &str,
) -> Option<(String, String)> {
    let trimmed = raw_data.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (has_data_prefix, data_mime, payload) = if trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        let rest = trimmed.get(5..)?;
        let (header, body) = rest.split_once(',')?;
        if header.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return None;
        }
        let mut segments = header.split(';');
        let inferred_mime = segments.next().filter(|s| !s.is_empty());
        let rest_segs: Vec<&str> = segments.collect();
        let (last, extra) = rest_segs.split_last()?;
        // 要求 `;base64` 位于末段、至多一个合法 `charset=` 参数，且拒绝空白/控制字符注入。
        if !last.eq_ignore_ascii_case("base64")
            || extra.len() > 1
            || extra.iter().any(|s| {
                !s.eq_ignore_ascii_case("charset=utf-8")
                    && !s.eq_ignore_ascii_case("charset=us-ascii")
            })
        {
            return None;
        }
        (true, inferred_mime, body)
    } else {
        (false, None, trimmed)
    };
    let clean: String = payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if !is_valid_base64(&clean) {
        return None;
    }
    let normalized_data = match data_mime {
        Some(raw) => Some(normalize_image_mime(raw)?),
        None => None,
    };
    let explicit = {
        let m = mime_type.trim();
        if m.is_empty() {
            None
        } else {
            Some(normalize_image_mime(m)?)
        }
    };
    let mime = match (explicit, normalized_data) {
        (Some(e), Some(d)) if e != d => return None,
        (Some(e), _) => e,
        (None, Some(d)) => d,
        (None, None) if !has_data_prefix => "image/png".to_owned(),
        (None, None) => return None,
    };
    Some((mime, clean))
}
