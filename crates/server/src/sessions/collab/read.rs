//! 协作轮次只读查询与有界正文提取（绝不扫描全库文本、绝不消费 `handled_at`、绝不泄露脱离后新内容）。

use std::collections::{HashMap, VecDeque};

use mesh_protocol::{
    CollabChild, CollabTurn, CollabTurnStatus, Event, EventEnvelope, ProviderKind, Session,
    SessionStatus,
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
    /// 该子会话是否已脱离当前父会话（脱离后旧父仅可只读脱离前已定格的轮次）。
    pub detached: bool,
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

    /// 只读构建主会话协作视图（合并直属子会话与 `collab_turns`，含已脱离与旧版已归档记录，绝不消费 `handled_at`）。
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
        let turns = self
            .engine
            .store
            .list_collab_turns(parent_id, None, false)
            .await
            .map_err(engine::map_store)?;
        let mut by_child: HashMap<String, Vec<CollabTurn>> = HashMap::new();
        let mut order = Vec::new();
        let mut attached_map: HashMap<String, Session> = HashMap::new();
        for mut child in attached {
            if let Some(live) = self.lives.lock().await.get(&child.id).cloned() {
                child = live.inner.lock().await.session.clone();
            }
            order.push(child.id.clone());
            attached_map.insert(child.id.clone(), child);
        }
        for turn in turns {
            let clean = strip_collab_turn_payload(turn);
            if !attached_map.contains_key(&clean.child_id)
                && !by_child.contains_key(&clean.child_id)
            {
                order.push(clean.child_id.clone());
            }
            by_child
                .entry(clean.child_id.clone())
                .or_default()
                .push(clean);
        }
        let mut result = Vec::with_capacity(order.len());
        for child_id in order {
            let child_turns = by_child.remove(&child_id).unwrap_or_default();
            let session = match attached_map.remove(&child_id) {
                Some(s) => s,
                None => match self.get_session(&child_id).await {
                    Ok(s) => s,
                    Err(SessionError::NotFound(_)) => continue,
                    Err(err) => return Err(err),
                },
            };
            let detached = session.parent_id.as_deref() != Some(parent_id);
            let (title, provider, model, status, archived) = if detached {
                let cutoff = child_turns.iter().filter_map(|t| t.end_seq).max();
                let (title, provider, model, archived) = self
                    .resolve_detached_snapshot(parent_id, &child_id, cutoff, session.provider)
                    .await?;
                let status = match child_turns.last().map(|t| t.status) {
                    Some(CollabTurnStatus::Error) => SessionStatus::Error,
                    _ => SessionStatus::Idle,
                };
                (title, provider, model, status, archived)
            } else {
                (
                    session.title,
                    session.provider,
                    session.model,
                    session.status,
                    session.archived,
                )
            };
            result.push(CollabChild {
                child_id,
                title,
                provider,
                model,
                status,
                detached,
                archived,
                turns: child_turns,
            });
        }
        Ok(result)
    }

    /// 只读获取某轮（或该子会话最新协作轮）的有界正文快照；严格限定 `[start_seq, end_seq]`，
    /// 拒绝无真实派工起点的旧历史快照，不读直聊与脱离后新内容，绝不消费 `handled_at`。
    pub async fn read_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
        max_chars: Option<usize>,
    ) -> Result<CollabTurnOutput, SessionError> {
        let (turn, detached) = self
            .resolve_owned_turn(parent_id, child_id, turn_id)
            .await?;
        if turn.start_seq.is_none_or(|seq| seq == 0) {
            if is_unstarted_running_turn(&turn, detached) {
                return Ok(CollabTurnOutput {
                    turn: strip_collab_turn_payload(turn),
                    text: String::new(),
                    truncated: false,
                    error: None,
                    detached,
                });
            }
            return Err(SessionError::InvalidInput(
                "旧协作历史快照缺少派工起点，仅供用户查看，不可由 Agent 读取".into(),
            ));
        }
        let char_limit = max_chars
            .unwrap_or(DEFAULT_COLLAB_READ_MAX_CHARS)
            .clamp(1, MAX_COLLAB_READ_CHARS);
        let (text, truncated, stream_error) = self
            .extract_bounded_turn_text(&turn, detached, char_limit)
            .await?;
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
            detached,
        })
    }

    /// 只读分页读取某协作轮次的原始事件区间（供真人 Link 展开查看过程与旧历史截止前回看；
    /// 严格截断至 `[start_seq, end_seq]`，绝不消费 `handled_at`）。
    pub async fn list_collab_turn_events(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: &str,
        after_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, SessionError> {
        let (turn, detached) = self
            .resolve_owned_turn(parent_id, child_id, Some(turn_id))
            .await?;
        if !can_read_turn_events(&turn, detached) {
            return Ok(Vec::new());
        }
        let effective_start = match (turn.start_seq, after_seq) {
            (Some(start), Some(after)) => Some(start.max(after.saturating_add(1))),
            (Some(start), None) => Some(start),
            (None, Some(after)) => Some(after.saturating_add(1)),
            (None, None) => None,
        };
        if let (Some(start), Some(end)) = (effective_start, turn.end_seq)
            && start > end
        {
            return Ok(Vec::new());
        }
        let page_limit = limit.clamp(1, MAX_COLLAB_TURN_EVENTS_LIMIT);
        let raw = self
            .engine
            .store
            .list_session_events_range(child_id, effective_start, turn.end_seq, page_limit)
            .await
            .map_err(engine::map_store)?;
        if turn.end_seq.is_some() {
            return Ok(raw);
        }
        let mut bounded = Vec::with_capacity(raw.len());
        for env in raw {
            match &env.event {
                Event::TurnStarted { turn_id: tid, .. } if tid != &turn.turn_id => break,
                Event::TurnFinished { turn_id: tid, .. } if tid == &turn.turn_id => {
                    bounded.push(env);
                    break;
                }
                _ => bounded.push(env),
            }
        }
        Ok(bounded)
    }

    async fn resolve_owned_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Option<&str>,
    ) -> Result<(CollabTurn, bool), SessionError> {
        self.ensure_top_level_parent(parent_id).await?;
        let turns = self
            .engine
            .store
            .list_collab_turns(parent_id, Some(child_id), false)
            .await
            .map_err(engine::map_store)?;
        let turn = match turn_id {
            Some(tid) => turns
                .into_iter()
                .find(|t| t.turn_id == tid)
                .ok_or_else(|| SessionError::NotFound(format!("协作轮次不存在: {tid}")))?,
            None => turns
                .into_iter()
                .last()
                .ok_or_else(|| SessionError::NotFound(format!("子会话无协作轮次: {child_id}")))?,
        };
        let child = self.get_session(child_id).await?;
        let detached = child.parent_id.as_deref() != Some(parent_id);
        Ok((turn, detached))
    }

    async fn extract_bounded_turn_text(
        &self,
        turn: &CollabTurn,
        detached: bool,
        char_limit: usize,
    ) -> Result<(String, bool, Option<String>), SessionError> {
        let Some(start_seq) = turn.start_seq.filter(|&seq| seq > 0) else {
            return Ok((String::new(), false, None));
        };
        if !can_read_turn_events(turn, detached) {
            return Ok((String::new(), false, None));
        }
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
                .list_session_events_range(
                    &turn.child_id,
                    cursor,
                    turn.end_seq,
                    COLLAB_EVENT_PAGE_LIMIT,
                )
                .await
                .map_err(engine::map_store)?;
            let page_len = page.len();
            let last_seq = page.last().map(|e| e.seq);
            for env in page {
                match env.event {
                    Event::TurnStarted { turn_id: tid, .. } if tid != turn.turn_id => {
                        finished = true;
                        break;
                    }
                    Event::TextDelta { text } => buf.push_str(&text),
                    Event::TurnFinished {
                        turn_id: tid,
                        error,
                        ..
                    } if tid == turn.turn_id => {
                        if let Some(err) = error {
                            let detail = truncate_chars(&err.detail, MAX_COLLAB_ERROR_CHARS);
                            if !detail.is_empty() {
                                stream_error = Some(detail);
                            }
                        }
                        finished = true;
                        break;
                    }
                    _ => {}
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

    /// 重建已脱离原父会话的子会话在截断点之前的元数据快照，绝不泄露脱离后的新标题、模型、厂商或归档状态。
    async fn resolve_detached_snapshot(
        &self,
        parent_id: &str,
        child_id: &str,
        cutoff: Option<u64>,
        fallback_provider: ProviderKind,
    ) -> Result<(String, ProviderKind, String, bool), SessionError> {
        let Some(max_seq) = cutoff.filter(|&seq| seq > 0) else {
            return Ok((String::new(), fallback_provider, String::new(), false));
        };
        let mut cursor = Some(max_seq.saturating_add(1));
        let mut turn_meta: Option<(ProviderKind, String)> = None;
        for _ in 0..COLLAB_MAX_EVENT_PAGES {
            let page = self
                .engine
                .store
                .list_session_events_before(child_id, cursor, COLLAB_EVENT_PAGE_LIMIT)
                .await
                .map_err(engine::map_store)?;
            for env in page.iter().rev() {
                if env.seq > max_seq {
                    continue;
                }
                match &env.event {
                    Event::SessionUpdated { session }
                        if session.parent_id.as_deref() == Some(parent_id) =>
                    {
                        return Ok((
                            session.title.clone(),
                            session.provider,
                            session.model.clone(),
                            session.archived,
                        ));
                    }
                    Event::TurnFinished {
                        provider: Some(provider),
                        model: Some(model),
                        ..
                    } if turn_meta.is_none() => {
                        turn_meta = Some((*provider, model.clone()));
                    }
                    _ => {}
                }
            }
            if page.len() < COLLAB_EVENT_PAGE_LIMIT as usize {
                let (provider, model) = turn_meta.unwrap_or((fallback_provider, String::new()));
                return Ok((String::new(), provider, model, false));
            }
            let Some(oldest) = page.first().map(|e| e.seq) else {
                break;
            };
            if oldest <= 1 {
                break;
            }
            cursor = Some(oldest);
        }
        // 超长轮次导致倒扫触达页上限时，回退读最早一页（创建子会话必落盘归属原父的 SessionUpdated）。
        let head = self
            .engine
            .store
            .list_session_events_range(child_id, None, Some(max_seq), 32)
            .await
            .map_err(engine::map_store)?;
        if let Some(session) = head.iter().rev().find_map(|env| match &env.event {
            Event::SessionUpdated { session }
                if session.parent_id.as_deref() == Some(parent_id) =>
            {
                Some(session)
            }
            _ => None,
        }) {
            return Ok((
                session.title.clone(),
                session.provider,
                session.model.clone(),
                session.archived,
            ));
        }
        let (provider, model) = turn_meta.unwrap_or((fallback_provider, String::new()));
        Ok((String::new(), provider, model, false))
    }
}

fn is_unstarted_running_turn(turn: &CollabTurn, detached: bool) -> bool {
    !detached
        && turn.status == CollabTurnStatus::Running
        && turn.start_seq.is_none()
        && turn.end_seq.is_none()
}

fn can_read_turn_events(turn: &CollabTurn, detached: bool) -> bool {
    if turn.end_seq == Some(0) {
        return false;
    }
    if detached {
        return turn.end_seq.is_some();
    }
    if turn.status == CollabTurnStatus::Running {
        turn.start_seq.is_some_and(|seq| seq > 0)
    } else {
        turn.end_seq.is_some()
    }
}
