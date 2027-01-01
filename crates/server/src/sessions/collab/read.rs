//! 协作轮次只读查询与有界正文提取（绝不扫描全库文本、绝不消费 `handled_at`）。

use std::collections::{HashMap, VecDeque};

use mesh_protocol::{
    CollabChild, CollabTurn, CollabTurnStatus, Event, EventEnvelope, Session, StreamChannel,
};

use crate::sessions::SessionError;
use crate::sessions::collab::MAX_COLLAB_ERROR_CHARS;
use crate::sessions::collab::live::strip_collab_turn_payload;
use crate::sessions::engine;
use crate::sessions::manager::SessionManager;
use crate::util::truncate_chars;

const DEFAULT_COLLAB_READ_MAX_CHARS: usize = 16_000;
const MAX_COLLAB_READ_CHARS: usize = 64_000;
const COLLAB_EVENT_PAGE_LIMIT: u32 = 256;
const COLLAB_MAX_EVENT_PAGES: usize = 32;
const MAX_COLLAB_TURN_EVENTS_LIMIT: u32 = 500;
/// 协作轮次事件分页单次 JSON 字节预算（至少返回首条确保游标推进，S2-110 #3）。
const MAX_COLLAB_TURN_EVENTS_BYTES: usize = 8 * 1024 * 1024;
/// 提取协作正文仅需的 4 类事件，在 SQLite 层过滤掉高频思考/工具事件，避免长轮次触及页上限截丢末尾答案。
const COLLAB_TEXT_EVENT_TYPES: &[&str] = &[
    "text_delta",
    "stream_rollback",
    "turn_started",
    "turn_finished",
];

/// 单轮协作结果的只读快照（严格限定在 `[start_seq, end_seq]` 区间内，绝不消费 `handled_at`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollabTurnOutput {
    pub turn: CollabTurn,
    /// 该轮次内子会话产生的有界助手正文（超限时保留末尾并置 `truncated = true`）。
    pub text: String,
    /// 正文是否因字符上限或事件扫描上限被截断。
    pub truncated: bool,
    /// 失败轮次的短错误说明；成功或打断轮次为 `None`。
    pub error: Option<String>,
}

enum TurnBoundary {
    Continue,
    Finished,
    NextTurn,
}

struct TailTextBuf {
    limit: usize,
    chars: VecDeque<char>,
    truncated: bool,
}

impl TailTextBuf {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            chars: VecDeque::new(),
            truncated: false,
        }
    }

    fn push_str(&mut self, text: &str) {
        for ch in text.chars() {
            if self.chars.len() == self.limit {
                self.chars.pop_front();
                self.truncated = true;
            }
            self.chars.push_back(ch);
        }
    }

    fn rollback_chars(&mut self, count: usize) {
        let drop_n = count.min(self.chars.len());
        self.chars.truncate(self.chars.len().saturating_sub(drop_n));
    }

    fn into_string(self) -> (String, bool) {
        (self.chars.into_iter().collect(), self.truncated)
    }
}

impl SessionManager {
    /// 只读查询父会话的协作轮次列表（按索引查询，剥离摘要与原始错误，绝不扫描全库，绝不消费 `handled_at`）。
    pub async fn list_collab_turns(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
        unhandled_only: bool,
    ) -> Result<Vec<CollabTurn>, SessionError> {
        self.ensure_top_level_parent(parent_id).await?;
        let turns = self
            .engine
            .store
            .list_collab_turns(parent_id, child_id, unhandled_only)
            .await
            .map_err(engine::map_store)?;
        Ok(turns.into_iter().map(strip_collab_turn_payload).collect())
    }

    /// 只读构建主会话协作视图（合并直属子会话与 `collab_turns`，绝不消费 `handled_at`）。
    pub async fn list_collab_children(
        &self,
        parent_id: &str,
    ) -> Result<Vec<CollabChild>, SessionError> {
        self.ensure_top_level_parent(parent_id).await?;
        let mut attached = self
            .engine
            .store
            .list_child_sessions(parent_id, true)
            .await
            .map_err(engine::map_store)?;
        if attached.is_empty() {
            return Ok(Vec::new());
        }
        self.overlay_live_sessions(&mut attached).await;
        let turns = self
            .engine
            .store
            .list_collab_turns(parent_id, None, false)
            .await
            .map_err(engine::map_store)?;
        let mut by_child: HashMap<String, Vec<CollabTurn>> = HashMap::new();
        let mut order = Vec::with_capacity(attached.len());
        let mut attached_map: HashMap<String, Session> = HashMap::with_capacity(attached.len());
        for child in attached {
            order.push(child.id.clone());
            attached_map.insert(child.id.clone(), child);
        }
        for turn in turns {
            let clean = strip_collab_turn_payload(turn);
            if attached_map.contains_key(&clean.child_id) {
                by_child
                    .entry(clean.child_id.clone())
                    .or_default()
                    .push(clean);
            }
        }
        let counts = match self
            .engine
            .background
            .get()
            .and_then(std::sync::Weak::upgrade)
        {
            Some(tasks) => tasks.active_task_counts_for_sessions(&order).await,
            None => HashMap::new(),
        };
        let mut result = Vec::with_capacity(order.len());
        for child_id in order {
            let Some(session) = attached_map.remove(&child_id) else {
                continue;
            };
            let child_turns = by_child.remove(&child_id).unwrap_or_default();
            let active_bg_tasks = if session.archived {
                0
            } else {
                counts.get(&child_id).copied().unwrap_or_default()
            };
            result.push(CollabChild {
                child_id,
                title: session.title,
                provider: session.provider,
                model: session.model,
                status: session.status,
                archived: session.archived,
                active_bg_tasks,
                turns: child_turns,
            });
        }
        Ok(result)
    }

    /// 只读获取某轮（或该子会话最新协作轮）的有界正文快照；严格限定 `[start_seq, end_seq]`，
    /// 拒绝无真实派工起点的记录，不读直聊，绝不消费 `handled_at`。
    pub async fn read_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
        max_chars: Option<usize>,
    ) -> Result<CollabTurnOutput, SessionError> {
        let turn = self
            .resolve_owned_turn(parent_id, child_id, turn_id)
            .await?;
        if turn.start_seq.is_none_or(|seq| seq == 0) {
            return Err(SessionError::InvalidInput(
                "协作轮次缺少派工起点，无法读取正文".into(),
            ));
        }
        let char_limit = max_chars
            .unwrap_or(DEFAULT_COLLAB_READ_MAX_CHARS)
            .clamp(1, MAX_COLLAB_READ_CHARS);
        let (text, truncated, stream_error) =
            self.extract_bounded_turn_text(&turn, char_limit).await?;
        let error = if turn.status == CollabTurnStatus::Error {
            turn.error.clone().or(stream_error)
        } else {
            None
        };
        Ok(CollabTurnOutput {
            turn,
            text,
            truncated,
            error,
        })
    }

    /// 只读分页读取某协作轮次的原始事件区间（供 Link 按轮回看；
    /// 严格截断至 `[start_seq, end_seq]`，绝不消费 `handled_at`）。
    pub async fn list_collab_turn_events(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: &str,
        after_seq: Option<u64>,
        limit: u32,
    ) -> Result<(Vec<EventEnvelope>, bool), SessionError> {
        let turn = self
            .resolve_owned_turn(parent_id, child_id, Some(turn_id))
            .await?;
        let Some(start) = readable_start(&turn) else {
            return Ok((Vec::new(), false));
        };
        if after_seq.is_some_and(|seq| seq >= i64::MAX as u64) {
            return Ok((Vec::new(), false));
        }
        let end_seq = self.resolve_running_end_seq(&turn, start).await?;
        let effective_start = start.max(after_seq.unwrap_or(0).saturating_add(1));
        if effective_start > i64::MAX as u64 || end_seq.is_some_and(|end| effective_start > end) {
            return Ok((Vec::new(), false));
        }
        let page_limit = limit.clamp(1, MAX_COLLAB_TURN_EVENTS_LIMIT);
        let raw = self
            .engine
            .store
            .list_session_events_range(child_id, Some(effective_start), end_seq, page_limit + 1)
            .await
            .map_err(engine::map_store)?;
        let mut bounded = Vec::with_capacity(raw.len());
        let mut total_bytes = 0usize;
        for env in raw {
            let boundary = classify_turn_event(&env.event, &turn.turn_id);
            if matches!(boundary, TurnBoundary::NextTurn) {
                break;
            }
            if bounded.len() >= page_limit as usize {
                return Ok((bounded, true));
            }
            let bytes = serde_json::to_vec(&env)
                .map_err(|e| SessionError::Storage(e.to_string()))?
                .len();
            if !bounded.is_empty()
                && total_bytes.saturating_add(bytes) > MAX_COLLAB_TURN_EVENTS_BYTES
            {
                return Ok((bounded, true));
            }
            total_bytes = total_bytes.saturating_add(bytes);
            bounded.push(env);
            if matches!(boundary, TurnBoundary::Finished) {
                break;
            }
        }
        Ok((bounded, false))
    }

    /// 当协作轮次尚未落盘 `end_seq`（如 `Running` 竞态）时，扫描边界事件确定真实截断上界，
    /// 防止分页 `after_seq` 跳过终态或下一轮起点后越界读取后续直聊/新轮次事件。
    async fn resolve_running_end_seq(
        &self,
        turn: &CollabTurn,
        start: u64,
    ) -> Result<Option<u64>, SessionError> {
        if turn.end_seq.is_some() {
            return Ok(turn.end_seq);
        }
        self.find_turn_end_in_range(turn, start.saturating_add(1), None)
            .await
    }

    async fn find_turn_end_in_range(
        &self,
        turn: &CollabTurn,
        range_start: u64,
        range_end: Option<u64>,
    ) -> Result<Option<u64>, SessionError> {
        let mut cursor = range_start;
        loop {
            if range_end.is_some_and(|end| cursor > end) {
                return Ok(None);
            }
            let boundaries = self
                .engine
                .store
                .list_session_events_range_by_types(
                    &turn.child_id,
                    Some(cursor),
                    range_end,
                    &["turn_started", "turn_finished"],
                    32,
                )
                .await
                .map_err(engine::map_store)?;
            let count = boundaries.len();
            let last_seq = boundaries.last().map(|e| e.seq);
            for env in boundaries {
                match classify_turn_event(&env.event, &turn.turn_id) {
                    TurnBoundary::NextTurn => return Ok(Some(env.seq.saturating_sub(1))),
                    TurnBoundary::Finished => return Ok(Some(env.seq)),
                    TurnBoundary::Continue => {}
                }
            }
            if count < 32 {
                return Ok(None);
            }
            let Some(last) = last_seq else {
                return Ok(None);
            };
            cursor = last.saturating_add(1);
        }
    }

    async fn resolve_owned_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
    ) -> Result<CollabTurn, SessionError> {
        self.ensure_top_level_parent(parent_id).await?;
        let found = self
            .engine
            .store
            .get_collab_turn(parent_id, child_id, turn_id)
            .await
            .map_err(engine::map_store)?;
        found.ok_or_else(|| match turn_id {
            Some(tid) => SessionError::NotFound(format!("协作轮次不存在: {tid}")),
            None => SessionError::NotFound(format!("子会话无协作轮次: {child_id}")),
        })
    }

    /// 倒序从轮次末尾向前提取有界正文事件，确保超长轮次保留最终结论而非截丢尾部。
    async fn extract_bounded_turn_text(
        &self,
        turn: &CollabTurn,
        char_limit: usize,
    ) -> Result<(String, bool, Option<String>), SessionError> {
        let Some(start_seq) = readable_start(turn) else {
            return Ok((String::new(), false, None));
        };
        let end_seq = self.resolve_running_end_seq(turn, start_seq).await?;
        self.collect_bounded_turn_text(turn, start_seq, end_seq, char_limit)
            .await
    }

    pub(super) async fn collect_bounded_turn_text(
        &self,
        turn: &CollabTurn,
        start_seq: u64,
        mut end_seq: Option<u64>,
        char_limit: usize,
    ) -> Result<(String, bool, Option<String>), SessionError> {
        if end_seq.is_some_and(|end| end < start_seq) {
            return Ok((String::new(), false, None));
        }
        let mut upper = end_seq;
        let mut collected: Vec<EventEnvelope> = Vec::new();
        let mut kept_chars = 0usize;
        let mut pending_rollback = 0usize;
        let mut hit_scan_cap = false;
        let mut pages_scanned = 0usize;
        while pages_scanned < COLLAB_MAX_EVENT_PAGES {
            if upper.is_some_and(|end| end < start_seq) {
                break;
            }
            let page = self
                .engine
                .store
                .list_session_events_range_by_types_desc(
                    &turn.child_id,
                    Some(start_seq),
                    upper,
                    COLLAB_TEXT_EVENT_TYPES,
                    COLLAB_EVENT_PAGE_LIMIT,
                )
                .await
                .map_err(engine::map_store)?;
            pages_scanned += 1;
            let page_len = page.len();
            let oldest_seq = page.last().map(|e| e.seq);
            for env in page {
                match classify_turn_event(&env.event, &turn.turn_id) {
                    TurnBoundary::NextTurn => {
                        // 并发开启的新轮次位于更后序号，清空已收集的新轮次碎片并继续向本轮收拢。
                        collected.clear();
                        kept_chars = 0;
                        pending_rollback = 0;
                        hit_scan_cap = false;
                        continue;
                    }
                    TurnBoundary::Finished => {
                        // 本轮终态之后的事件不属于本轮，清理可能混入的尾部并保留终态本身。
                        collected.clear();
                        kept_chars = 0;
                        pending_rollback = 0;
                        hit_scan_cap = false;
                        collected.push(env);
                        continue;
                    }
                    TurnBoundary::Continue => {}
                }
                match &env.event {
                    Event::StreamRollback {
                        channel: StreamChannel::Text,
                        chars,
                    } => {
                        pending_rollback = pending_rollback
                            .saturating_add(usize::try_from(*chars).unwrap_or(usize::MAX));
                        continue;
                    }
                    Event::TextDelta { text } => {
                        let len = text.chars().count();
                        if pending_rollback >= len {
                            pending_rollback -= len;
                            continue;
                        }
                        if pending_rollback > 0 {
                            let keep = len - pending_rollback;
                            pending_rollback = 0;
                            let cut = text
                                .char_indices()
                                .nth(keep)
                                .map_or(text.len(), |(idx, _)| idx);
                            let kept = text[..cut].to_owned();
                            kept_chars = kept_chars.saturating_add(keep);
                            collected.push(EventEnvelope {
                                event: Event::TextDelta { text: kept },
                                ..env
                            });
                            continue;
                        }
                        kept_chars = kept_chars.saturating_add(len);
                    }
                    _ => {}
                }
                collected.push(env);
            }
            if page_len < COLLAB_EVENT_PAGE_LIMIT as usize {
                break;
            }
            let Some(oldest) = oldest_seq else {
                break;
            };
            if oldest <= start_seq {
                break;
            }
            let wants_break = (kept_chars > char_limit && pending_rollback == 0)
                || pages_scanned == COLLAB_MAX_EVENT_PAGES;
            if wants_break {
                // `end_seq` 未知时提前终止可能只扫到了并发新轮次的末尾，先核对 `(start_seq, oldest)` 无其他轮次边界。
                if end_seq.is_none()
                    && oldest > start_seq.saturating_add(1)
                    && let Some(real_end) = self
                        .find_turn_end_in_range(
                            turn,
                            start_seq.saturating_add(1),
                            Some(oldest.saturating_sub(1)),
                        )
                        .await?
                {
                    end_seq = Some(real_end);
                    upper = Some(real_end);
                    collected.clear();
                    kept_chars = 0;
                    pending_rollback = 0;
                    hit_scan_cap = false;
                    pages_scanned = 0;
                    continue;
                }
                hit_scan_cap = true;
                break;
            }
            upper = Some(oldest.saturating_sub(1));
        }
        collected.reverse();
        let mut buf = TailTextBuf::new(char_limit);
        let mut stream_error: Option<String> = None;
        for env in collected {
            match classify_turn_event(&env.event, &turn.turn_id) {
                TurnBoundary::NextTurn => break,
                TurnBoundary::Finished => {
                    if let Event::TurnFinished {
                        error: Some(err), ..
                    } = env.event
                    {
                        let detail = truncate_chars(&err.detail, MAX_COLLAB_ERROR_CHARS);
                        if !detail.is_empty() {
                            stream_error = Some(detail);
                        }
                    }
                    break;
                }
                TurnBoundary::Continue => match env.event {
                    Event::TextDelta { text } => buf.push_str(&text),
                    Event::StreamRollback {
                        channel: StreamChannel::Text,
                        chars,
                    } => buf.rollback_chars(usize::try_from(chars).unwrap_or(usize::MAX)),
                    _ => {}
                },
            }
        }
        let (text, text_truncated) = buf.into_string();
        Ok((text, text_truncated || hit_scan_cap, stream_error))
    }
}

fn classify_turn_event(event: &Event, turn_id: &str) -> TurnBoundary {
    match event {
        Event::TurnStarted { turn_id: tid, .. } if tid != turn_id => TurnBoundary::NextTurn,
        Event::TurnFinished { turn_id: tid, .. } if tid == turn_id => TurnBoundary::Finished,
        _ => TurnBoundary::Continue,
    }
}

/// 已结束轮次必须有明确截止；不能用第一条直聊替代缺失的起点。
fn readable_start(turn: &CollabTurn) -> Option<u64> {
    let start = turn.start_seq.filter(|&seq| seq > 0)?;
    match turn.end_seq {
        Some(end) if end >= start => Some(start),
        None if turn.status == CollabTurnStatus::Running => Some(start),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_text_buf_rolls_back_aborted_draft_preserving_committed_prefix() {
        let mut buf = TailTextBuf::new(64);
        buf.push_str("已提交前缀。");
        buf.push_str("烂尾草稿⭐🚀");
        buf.rollback_chars(6);
        buf.push_str("正式结果");
        let (text, truncated) = buf.into_string();
        assert_eq!(text, "已提交前缀。正式结果");
        assert!(!truncated);
    }
}
