//! 常驻 CLI 会话的公共生命周期原语与纯映射工具（供 ACP / Codex / Claude 复用）。

use std::collections::HashMap;
use std::sync::{Mutex as StateLock, MutexGuard};
use std::time::Duration;

use mesh_protocol::{
    ErrorCode, ErrorPayload, ExternalMcpServer, ModelInfo, ProviderInfo, ProviderKind, TurnUsage,
};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::auto_compact::auto_compact_spec;
pub(crate) use crate::conn_slot::{ConnClosed, ConnSlot, DetachedConn, on_conn_closed};
use crate::redact::redact_mcp_secrets;
use crate::traits::{DriverEvent, ProviderError, TurnInput};

#[path = "session_kit_extra.rs"]
mod extra;
pub(crate) use extra::{
    MAX_IMAGE_ATTACHMENTS, WriteStack, on_rpc_closed, or_stopped, sanitize_image_attachment,
    spawn_guarded_pump, spawn_warm_up,
};

/// `stop()` / `interrupt()` 排空待决审批/提问回调的有界超时。
pub(crate) const STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);

impl TurnInput {
    pub(crate) fn valid_images(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.images
            .iter()
            .filter_map(|img| sanitize_image_attachment(&img.mime_type, &img.data_base64))
            .take(MAX_IMAGE_ATTACHMENTS)
    }
}

/// 裁剪可选字符串，空白视为空。
pub(crate) fn trim_non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 构造经 MCP 密钥脱敏的协议错误载荷（供各 CLI 驱动统一收口，防止漏脱敏）。
pub(crate) fn redacted_error(
    code: ErrorCode,
    detail: &str,
    mcp_servers: &[ExternalMcpServer],
) -> ErrorPayload {
    ErrorPayload::new(code, redact_mcp_secrets(detail, mcp_servers))
}

/// 判断错误说明是否明确来自子进程退出、管道断开、stdin 锁/写超时熔断或单行超限断流（非远端业务拒绝）。
pub(crate) fn is_channel_exit_detail(detail: &str) -> bool {
    [
        "底层常驻进程",
        "底层子进程通道已关闭",
        "底层子进程输入管道已关闭",
        "等待子进程输入管道锁超时",
        "写入子进程输入管道超时",
        "写入子进程失败",
        "JSON-RPC 等待响应时通道断开",
        "JSON-RPC 通道已关闭",
        "无法确认入站消息已处理完毕",
        "等待 Claude 控制回包时通道断开",
        "Claude 常驻进程已退出",
        "Claude 常驻进程退出",
        "连接在发送前已断开",
        "NDJSON 单行超过",
    ]
    .iter()
    .any(|marker| detail.contains(marker))
}

/// 将非空 `stderr` 诊断拼接到进程退出错误说明末尾（已包含时不重复附加）。
pub(crate) fn append_stderr_detail(detail: &str, stderr: &str) -> String {
    let trimmed_err = stderr.trim();
    let trimmed_detail = detail.trim();
    if trimmed_err.is_empty() || trimmed_detail.contains(trimmed_err) {
        return trimmed_detail.to_owned();
    }
    if trimmed_detail.is_empty() {
        trimmed_err.to_owned()
    } else {
        format!("{trimmed_detail}（stderr: {trimmed_err}）")
    }
}

/// 三家驱动统一将缺失 CLI、通道断开/子进程退出、常规执行失败映射为标准 `ErrorPayload`（自动脱敏）。
pub(crate) fn classify_driver_error(
    err: &ProviderError,
    conn_exited: bool,
    raw_stderr: &str,
    fallback_code: ErrorCode,
    mcp_servers: &[ExternalMcpServer],
) -> ErrorPayload {
    match err {
        ProviderError::Unavailable(detail) => {
            redacted_error(ErrorCode::ProviderUnavailable, detail, mcp_servers)
        }
        ProviderError::Process(detail) if conn_exited || is_channel_exit_detail(detail) => {
            let full = append_stderr_detail(detail, raw_stderr);
            redacted_error(ErrorCode::AgentExited, &full, mcp_servers)
        }
        other => redacted_error(fallback_code, &other.to_string(), mcp_servers),
    }
}

/// 同一轮分段上报的用量相加。
pub(crate) fn merge_turn_usage(acc: &mut Option<TurnUsage>, next: Option<TurnUsage>) {
    let Some(next) = next else {
        return;
    };
    match acc {
        Some(total) => {
            total.input_tokens = total.input_tokens.saturating_add(next.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(next.output_tokens);
            total.total_tokens = total.total_tokens.saturating_add(next.total_tokens);
            total.cache_read_tokens = total
                .cache_read_tokens
                .saturating_add(next.cache_read_tokens);
            total.cache_creation_tokens = total
                .cache_creation_tokens
                .saturating_add(next.cache_creation_tokens);
            if let Some(more) = next.inferences {
                let list = total.inferences.get_or_insert_with(Vec::new);
                let remain = 64usize.saturating_sub(list.len());
                list.extend(more.into_iter().take(remain));
            }
        }
        None => *acc = Some(next),
    }
}

/// 构造未安装或不可用 CLI 的标准 `ProviderInfo`。
pub(crate) fn unavailable_provider_info(
    kind: ProviderKind,
    label: &str,
    protocol: &str,
) -> ProviderInfo {
    ProviderInfo {
        kind,
        label: label.into(),
        protocol: protocol.into(),
        available: false,
        version: None,
        default_model: None,
        models: Vec::new(),
        native_steer: false,
        native_compact: false,
        auto_compact: auto_compact_spec(kind),
        stale: None,
        checked_at: None,
    }
}

/// 构造已就绪 CLI 的标准 `ProviderInfo`。
pub(crate) fn available_provider_info(
    kind: ProviderKind,
    meta: (&str, &str),
    version: Option<String>,
    default_model: Option<String>,
    models: Vec<ModelInfo>,
    native_steer: bool,
    native_compact: bool,
) -> ProviderInfo {
    ProviderInfo {
        available: true,
        version,
        default_model,
        models,
        native_steer,
        native_compact,
        ..unavailable_provider_info(kind, meta.0, meta.1)
    }
}

/// 按首选键顺序提取 JSON 字符串或具名文本字段，未命中时不序列化原始 JSON。
pub(crate) fn brief_json_text(value: &Value, keys: &[&str]) -> Option<String> {
    if let Some(text) = value.as_str() {
        return trim_non_empty(Some(text));
    }
    keys.iter()
        .find_map(|key| trim_non_empty(value.get(*key).and_then(Value::as_str)))
}

/// 按首选键顺序提取工具输入/输出 JSON 的可读摘要，空字符串与空容器返回空串。
pub(crate) fn brief_json_value(value: &Value, keys: &[&str]) -> String {
    if let Some(text) = brief_json_text(value, keys) {
        return text;
    }
    match value {
        Value::String(_) | Value::Null => String::new(),
        _ => match value.to_string() {
            raw if matches!(raw.as_str(), "{}" | "[]") => String::new(),
            raw => raw,
        },
    }
}

/// 去重更新并推送 `DriverEvent::ExternalId`（仅在 ID 变化时发事件）。
pub(crate) async fn publish_external_id(
    slot: &Mutex<Option<String>>,
    events: &mpsc::UnboundedSender<DriverEvent>,
    next: String,
) {
    let changed = {
        let mut guard = slot.lock().await;
        let diff = guard.as_deref() != Some(next.as_str());
        *guard = Some(next.clone());
        diff
    };
    if changed {
        let _ = events.send(DriverEvent::ExternalId { external_id: next });
    }
}

/// 脱敏异常退出 stderr 并按非主动停止状态记录警告日志，返回脱敏后的 stderr。
pub(crate) fn log_process_exit(
    driver_name: &str,
    raw_stderr: &str,
    mcp_servers: &[ExternalMcpServer],
    stopped: bool,
) -> String {
    let stderr = redact_mcp_secrets(raw_stderr, mcp_servers);
    if !stderr.is_empty() && !stopped {
        warn!("{driver_name} 常驻进程退出，stderr: {stderr}");
    }
    stderr
}

/// 回合终态归一化并推送 `TurnFinished`：已取消的轮次一律按打断收尾，且不携带成功标记与错误。
pub(crate) fn emit_turn_finished(
    events: &mpsc::UnboundedSender<DriverEvent>,
    cancelled: bool,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) {
    let _ = events.send(DriverEvent::TurnFinished {
        ok: ok && !cancelled,
        interrupted: interrupted || cancelled,
        error: error.filter(|_| !cancelled),
        usage,
    });
}

/// 轮号和状态在同一短临界区内变更，过期任务不能用上一轮的检查结果结束新轮。
#[derive(Default)]
struct TurnState {
    generation: u64,
    active: bool,
    cancelled: bool,
    stopped: bool,
    /// 最近 64 轮是否曾被 `mark_cancelled` / `mark_stopped` 取消的滑动位图（最低位对应当前 `generation`）。
    cancelled_history: u64,
    /// 当前活跃轮次绑定的连接安装代号（`ConnSlot::generation`），防止旧连接延迟收尾误杀新轮。
    owner_conn_gen: Option<u64>,
}

#[derive(Default)]
pub(crate) struct TurnFlags {
    state: StateLock<TurnState>,
    cancel_signal: Notify,
    done_signal: Notify,
}

impl TurnFlags {
    fn snapshot(&self) -> MutexGuard<'_, TurnState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn ensure_running(&self) -> Result<(), ProviderError> {
        (!self.is_stopped())
            .then_some(())
            .ok_or_else(|| ProviderError::Process("会话已停止".into()))
    }

    pub(crate) fn try_begin_turn(&self) -> Result<u64, ProviderError> {
        let mut state = self.snapshot();
        if state.stopped {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if state.active {
            return Err(ProviderError::Process("当前已有轮次在执行".into()));
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| ProviderError::Process("会话轮次已耗尽".into()))?;
        state.cancelled_history <<= 1;
        state.active = true;
        state.cancelled = false;
        state.owner_conn_gen = None;
        Ok(state.generation)
    }

    /// 将当前活跃轮次绑定到指定连接安装代号；轮号变化、已取消或已停机时返回 `false`。
    pub(crate) fn bind_conn(&self, turn_gen: u64, conn_gen: u64) -> bool {
        let mut state = self.snapshot();
        if !state.active || state.generation != turn_gen || state.cancelled || state.stopped {
            return false;
        }
        state.owner_conn_gen = Some(conn_gen);
        true
    }

    /// 仅当活跃轮次确实绑定到指定连接代号时返回轮号。
    pub(crate) fn current_for_conn(&self, conn_gen: u64) -> Option<u64> {
        self.current_and_cancelled_for_conn(conn_gen)
            .map(|(g, _)| g)
    }

    /// 仅当活跃轮次确实绑定到指定连接代号时返回 `(轮号, 是否已取消)`。
    pub(crate) fn current_and_cancelled_for_conn(&self, conn_gen: u64) -> Option<(u64, bool)> {
        let state = self.snapshot();
        (state.active && state.owner_conn_gen == Some(conn_gen))
            .then_some((state.generation, state.cancelled))
    }

    pub(crate) fn current(&self) -> Option<u64> {
        let state = self.snapshot();
        state.active.then_some(state.generation)
    }

    pub(crate) fn running(&self, turn_gen: u64) -> bool {
        let state = self.snapshot();
        state.active && state.generation == turn_gen && !state.cancelled && !state.stopped
    }

    /// 查询指定 `turn_gen` 是否曾被 `mark_cancelled` 或 `mark_stopped` 取消；正常 `finish_turn` 返回 `false`。
    /// 停机时 `mark_stopped()` 已为在途轮次置位，此处严格查历史位图，避免 `stop()` 覆盖已正常结束的历史轮次。
    pub(crate) fn was_cancelled(&self, turn_gen: u64) -> bool {
        if turn_gen == 0 {
            return false;
        }
        let state = self.snapshot();
        let Some(age) = state.generation.checked_sub(turn_gen) else {
            return false;
        };
        age < u64::from(u64::BITS) && ((state.cancelled_history >> age) & 1) != 0
    }

    /// 原子认领本轮收尾权并返回最终取消状态；旧轮和重复收尾都没有认领权。
    pub(crate) fn finish_turn(&self, turn_gen: u64) -> Option<bool> {
        let cancelled = {
            let mut state = self.snapshot();
            if !state.active || state.generation != turn_gen {
                return None;
            }
            state.active = false;
            state.owner_conn_gen = None;
            state.cancelled
        };
        self.done_signal.notify_waiters();
        // 正常收尾同样须唤醒已挂载的 wait_cancelled 等待者，避免永久挂起。
        self.cancel_signal.notify_waiters();
        Some(cancelled)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.snapshot().active
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.snapshot().cancelled
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.snapshot().stopped
    }

    pub(crate) fn is_active_uncancelled(&self) -> bool {
        let state = self.snapshot();
        state.active && !state.cancelled && !state.stopped
    }

    pub(crate) fn mark_cancelled(&self) -> Option<u64> {
        let generation = {
            let mut state = self.snapshot();
            if !state.active || state.cancelled {
                return None;
            }
            state.cancelled = true;
            state.cancelled_history |= 1;
            state.generation
        };
        self.cancel_signal.notify_waiters();
        Some(generation)
    }

    pub(crate) async fn wait_cancelled(&self, turn_gen: u64) {
        loop {
            let notified = self.cancel_signal.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.running(turn_gen) {
                return;
            }
            notified.await;
        }
    }

    /// 等待指定 `turn_gen` 收尾或会话停机（供后台 `cancel_grace` 看门狗在正常收尾时零延迟退出）。
    pub(crate) async fn wait_finished(&self, turn_gen: u64) {
        loop {
            let notified = self.done_signal.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.snapshot();
                if state.stopped || !state.active || state.generation != turn_gen {
                    return;
                }
            }
            notified.await;
        }
    }

    pub(crate) fn mark_stopped(&self) {
        {
            let mut state = self.snapshot();
            state.stopped = true;
            state.cancelled = true;
            if state.active {
                state.cancelled_history |= 1;
            }
        }
        self.cancel_signal.notify_waiters();
        self.done_signal.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn set_active_for_test(&self, active: bool) {
        self.snapshot().active = active;
    }
}

/// 待决审批或提问请求表（统一生成 UUID、按 ID 取出校验与全量排空）。
pub(crate) struct PendingMap<T> {
    items: Mutex<HashMap<String, T>>,
}

impl<T> Default for PendingMap<T> {
    fn default() -> Self {
        Self {
            items: Mutex::new(HashMap::new()),
        }
    }
}

/// `PendingMap::insert_if_unique` 的插入结果，区分成功插入、重复在途请求与状态拒收（V50-738）。
pub(crate) enum PendingInsert {
    Inserted(String),
    Duplicate,
    Rejected,
}

impl<T> PendingMap<T> {
    /// 持锁二次校验状态后插入，杜绝打断竞态下残留孤儿请求。
    pub(crate) async fn insert_if(&self, allow: impl FnOnce() -> bool, item: T) -> Option<String> {
        let mut map = self.items.lock().await;
        if !allow() {
            return None;
        }
        let id = Uuid::new_v4().to_string();
        map.insert(id.clone(), item);
        Some(id)
    }

    /// 持锁校验活跃状态并对在途请求去重后插入，避免重复 `rpc_id` 产生多张审批/提问卡（V50-738）。
    pub(crate) async fn insert_if_unique(
        &self,
        allow: impl FnOnce() -> bool,
        mut is_duplicate: impl FnMut(&T) -> bool,
        item: T,
    ) -> PendingInsert {
        let mut map = self.items.lock().await;
        if !allow() {
            return PendingInsert::Rejected;
        }
        if map.values().any(&mut is_duplicate) {
            return PendingInsert::Duplicate;
        }
        let id = Uuid::new_v4().to_string();
        map.insert(id.clone(), item);
        PendingInsert::Inserted(id)
    }

    pub(crate) async fn take(&self, id: &str, missing_prefix: &str) -> Result<T, ProviderError> {
        self.items
            .lock()
            .await
            .remove(id)
            .ok_or_else(|| ProviderError::InvalidInput(format!("{missing_prefix}: {id}")))
    }

    /// 只有编码成功才能取走待回答请求，校验失败可在原卡片上重试。
    pub(crate) async fn take_question<R>(
        &self,
        id: &str,
        encode: impl FnOnce(&T) -> Result<R, ProviderError>,
    ) -> Result<(T, R), ProviderError> {
        let mut items = self.items.lock().await;
        let missing = || ProviderError::InvalidInput(format!("未找到待回答的提问: {id}"));
        let reply = encode(items.get(id).ok_or_else(missing)?)?;
        Ok((items.remove(id).ok_or_else(missing)?, reply))
    }

    pub(crate) async fn drain(&self) -> Vec<T> {
        self.items
            .lock()
            .await
            .drain()
            .map(|(_, item)| item)
            .collect()
    }

    /// 仅排空满足谓词的条目（如按连接指针隔离取消，避免误撤新连接上的待决审批与提问）。
    pub(crate) async fn drain_if(&self, mut pred: impl FnMut(&T) -> bool) -> Vec<T> {
        let mut map = self.items.lock().await;
        let keys: Vec<String> = map
            .iter()
            .filter(|&(_, item)| pred(item))
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| map.remove(&k)).collect()
    }

    /// `target` 为 `Some` 时仅排空匹配条目，为 `None` 时全量排空。
    pub(crate) async fn drain_matching<K>(
        &self,
        target: Option<&K>,
        mut matches: impl FnMut(&T, &K) -> bool,
    ) -> Vec<T> {
        match target {
            Some(key) => self.drain_if(|item| matches(item, key)).await,
            None => self.drain().await,
        }
    }

    pub(crate) async fn is_empty(&self) -> bool {
        self.items.lock().await.is_empty()
    }
}

/// 启动后台取消宽限期看门狗：等待 `turn_gen` 在 `grace` 内正常收敛，超时仍滞留同轮次时触发强停兜底回调。
pub(crate) fn spawn_cancel_grace<S, Fut>(
    state: std::sync::Arc<S>,
    flags_of: fn(&S) -> &TurnFlags,
    turn_gen: u64,
    grace: Duration,
    on_timeout: impl FnOnce(std::sync::Arc<S>, u64) -> Fut + Send + 'static,
) where
    S: Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        if tokio::time::timeout(grace, flags_of(&state).wait_finished(turn_gen))
            .await
            .is_err()
            && flags_of(&state).current() == Some(turn_gen)
        {
            on_timeout(state, turn_gen).await;
        }
    });
}

#[cfg(test)]
#[path = "session_kit_tests.rs"]
mod tests;

#[cfg(test)]
mod synergy_tests {
    use super::{PendingInsert, PendingMap};

    #[tokio::test]
    async fn v50_738_insert_if_unique_deduplicates_in_flight() {
        let map: PendingMap<u64> = PendingMap::default();
        assert!(matches!(
            map.insert_if_unique(|| true, |&v| v == 42, 42).await,
            PendingInsert::Inserted(_)
        ));
        assert!(matches!(
            map.insert_if_unique(|| true, |&v| v == 42, 42).await,
            PendingInsert::Duplicate
        ));
        assert!(matches!(
            map.insert_if_unique(|| false, |&v| v == 99, 99).await,
            PendingInsert::Rejected
        ));
    }
}
