//! 协作轮次只读查询与有界正文提取（绝不扫描全库文本、绝不消费 `handled_at`）。

use std::collections::{HashMap, VecDeque};

use mesh_protocol::{
    CollabChild, CollabTurn, CollabTurnStatus, Event, EventEnvelope, Session, StreamChannel,
};

use crate::sessions::SessionError;
use crate::sessions::collab::live::strip_collab_turn_payload;
use crate::sessions::collab::{MAX_COLLAB_ERROR_CHARS, truncate_chars};
use crate::sessions::engine;
use crate::sessions::manager::SessionManager;

const DEFAULT_COLLAB_READ_MAX_CHARS: usize = 16_000;
const MAX_COLLAB_READ_CHARS: usize = 64_000;
const COLLAB_EVENT_PAGE_LIMIT: u32 = 256;
const COLLAB_MAX_EVENT_PAGES: usize = 32;
const MAX_COLLAB_TURN_EVENTS_LIMIT: u32 = 500;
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
        let attached = self
            .engine
            .store
            .list_child_sessions(parent_id, true)
            .await
            .map_err(engine::map_store)?;
        if attached.is_empty() {
            return Ok(Vec::new());
        }
        let turns = self
            .engine
            .store
            .list_collab_turns(parent_id, None, false)
            .await
            .map_err(engine::map_store)?;
        let mut by_child: HashMap<String, Vec<CollabTurn>> = HashMap::new();
        let mut order = Vec::with_capacity(attached.len());
        let mut attached_map: HashMap<String, Session> = HashMap::with_capacity(attached.len());
        let live_refs: Vec<_> = {
            let lives = self.lives.lock().await;
            attached.iter().map(|c| lives.get(&c.id).cloned()).collect()
        };
        for (mut child, live) in attached.into_iter().zip(live_refs) {
            if let Some(live) = live {
                child = live.inner.lock().await.session.clone();
            }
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
        let mut result = Vec::with_capacity(order.len());
        for child_id in order {
            let Some(session) = attached_map.remove(&child_id) else {
                continue;
            };
            let child_turns = by_child.remove(&child_id).unwrap_or_default();
            result.push(CollabChild {
                child_id,
                title: session.title,
                provider: session.provider,
                model: session.model,
                status: session.status,
                archived: session.archived,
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
    ) -> Result<Vec<EventEnvelope>, SessionError> {
        let turn = self
            .resolve_owned_turn(parent_id, child_id, Some(turn_id))
            .await?;
        let Some(start) = readable_start(&turn) else {
            return Ok(Vec::new());
        };
        let effective_start = start.max(after_seq.unwrap_or(0).saturating_add(1));
        if turn.end_seq.is_some_and(|end| effective_start > end) {
            return Ok(Vec::new());
        }
        let page_limit = limit.clamp(1, MAX_COLLAB_TURN_EVENTS_LIMIT);
        let raw = self
            .engine
            .store
            .list_session_events_range(child_id, Some(effective_start), turn.end_seq, page_limit)
            .await
            .map_err(engine::map_store)?;
        if turn.end_seq.is_some() {
            return Ok(raw);
        }
        let mut bounded = Vec::with_capacity(raw.len());
        for env in raw {
            match classify_turn_event(&env.event, &turn.turn_id) {
                TurnBoundary::NextTurn => break,
                TurnBoundary::Finished => {
                    bounded.push(env);
                    break;
                }
                TurnBoundary::Continue => bounded.push(env),
            }
        }
        Ok(bounded)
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

    async fn extract_bounded_turn_text(
        &self,
        turn: &CollabTurn,
        char_limit: usize,
    ) -> Result<(String, bool, Option<String>), SessionError> {
        let Some(start_seq) = readable_start(turn) else {
            return Ok((String::new(), false, None));
        };
        let mut cursor = Some(start_seq);
        let mut buf = TailTextBuf::new(char_limit);
        let mut stream_error: Option<String> = None;
        let mut hit_page_cap = false;
        let mut finished = false;
        for page_idx in 0..COLLAB_MAX_EVENT_PAGES {
            if let (Some(start), Some(end)) = (cursor, turn.end_seq)
                && start > end
            {
                break;
            }
            let page = self
                .engine
                .store
                .list_session_events_range_by_types(
                    &turn.child_id,
                    cursor,
                    turn.end_seq,
                    COLLAB_TEXT_EVENT_TYPES,
                    COLLAB_EVENT_PAGE_LIMIT,
                )
                .await
                .map_err(engine::map_store)?;
            let page_len = page.len();
            let last_seq = page.last().map(|e| e.seq);
            for env in page {
                match classify_turn_event(&env.event, &turn.turn_id) {
                    TurnBoundary::NextTurn => {
                        finished = true;
                        break;
                    }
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
                        finished = true;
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
            if finished || page_len < COLLAB_EVENT_PAGE_LIMIT as usize {
                break;
            }
            let Some(last) = last_seq else {
                break;
            };
            if turn.end_seq.is_some_and(|end| last >= end) {
                break;
            }
            if page_idx + 1 == COLLAB_MAX_EVENT_PAGES {
                hit_page_cap = true;
                break;
            }
            cursor = Some(last.saturating_add(1));
        }
        let (text, text_truncated) = buf.into_string();
        Ok((text, text_truncated || hit_page_cap, stream_error))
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
