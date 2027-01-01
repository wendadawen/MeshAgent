//! 协作续跑、子提问权威查询与受限唤醒原语：校验授权/暂停/真人优先，严格按实际可见轮次确认回执。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurn, CollabTurnStatus, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::collab::{PendingCollabTurn, live};
use crate::sessions::engine;
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};
use crate::util::{now_ms, truncate_chars};

const MAX_COLLAB_CONTINUE_PROMPT_CHARS: usize = 16_000;

/// 直属未归档子会话中等待父会话处理的待决提问快照（直接查询内存活跃态 `lives`，无影子状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCollabQuestion {
    pub parent_id: String,
    pub child_id: String,
    pub child_title: String,
    pub request_id: String,
    pub prompt: String,
    pub deferred: bool,
    pub created_at: i64,
}

/// 父会话唤醒门禁结论。
enum WakeGate {
    Ready,
    Busy,
    Reject(SessionError),
}

impl SessionManager {
    /// 分批合并续跑原语：调用方显式返回 `(提示词, 本批交付 turn_id 列表)`，
    /// 仅在空闲、未暂停、有协作授权、无真人排队且无待审批/提问时起单次系统续跑；
    /// 仅确认属于当前未处理集合且在最终送交驱动的提示词中完整可见的轮次。
    pub async fn try_collab_continue_batch<F>(
        &self,
        parent_id: &str,
        format_batch: F,
    ) -> Result<Vec<CollabTurn>, SessionError>
    where
        F: FnOnce(&[PendingCollabTurn]) -> (String, Vec<String>),
    {
        if self.engine.shutting_down.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let live = self.live_for(parent_id).await?;
        let _action = live.action.lock().await;
        if !matches!(
            self.parent_wake_gate(&live, parent_id).await?,
            WakeGate::Ready
        ) {
            return Ok(Vec::new());
        }
        let pending = self.collect_valid_unhandled_turns(parent_id).await?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let (raw_prompt, explicit_ids) = format_batch(&pending);
        let trimmed = raw_prompt.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let bounded_prompt = truncate_chars(trimmed, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        let mut confirmed_ids =
            resolve_confirmed_turn_ids(&pending, &explicit_ids, &bounded_prompt);
        if confirmed_ids.is_empty() {
            return Ok(Vec::new());
        }
        live.touch().await;
        // 同步预热须在 `live.action` 锁外执行，返回后复核门禁并与当前有效未处理轮次求交集再续跑。
        drop(_action);
        let _action = live.ensure_driver_and_lock(&self.engine).await?;
        if !matches!(
            self.parent_wake_gate(&live, parent_id).await?,
            WakeGate::Ready
        ) {
            return Ok(Vec::new());
        }
        let fresh_ids: HashSet<String> = self
            .collect_valid_unhandled_turns(parent_id)
            .await?
            .into_iter()
            .map(|p| p.turn.turn_id)
            .collect();
        confirmed_ids.retain(|id| fresh_ids.contains(id));
        if confirmed_ids.is_empty() {
            return Ok(Vec::new());
        }
        launch_turn_as(
            &self.engine,
            &live,
            TurnSpec::hidden_system(&bounded_prompt),
            LaunchMode::Warm,
        )
        .await?;
        live::mark_and_publish_handled(&self.engine, parent_id, &confirmed_ids, now_ms()).await
    }

    /// 受限协作提问唤醒原语：绝不写 `UserMessage`、绝不写入 `system_queue`。
    /// - `Ok(true)`: 已在父会话空闲、未暂停、具授权且无真人排队/阻塞时发起单次系统续跑；
    /// - `Ok(false)`: 子会话已归档或该提问已结束/已上报，无需唤醒也无需再上报；
    /// - `Err(SessionError::Busy)`: 父会话有活跃运行/待审批回合，可暂留待主动答复、回合结束重试或超时上报；
    /// - `Err(other)`: 父会话已暂停/归档/出错/空闲却挂有人工待处理事项/无协作授权或启动失败，调用方立即上报给人。
    pub async fn try_collab_wake_for_question(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
        prompt: &str,
    ) -> Result<bool, SessionError> {
        if self.engine.shutting_down.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let bounded_prompt = truncate_chars(prompt, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        if bounded_prompt.is_empty() {
            return Ok(false);
        }
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        let live = self.live_for(parent_id).await?;
        let _action = live.action.lock().await;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        match self.parent_wake_gate(&live, parent_id).await? {
            WakeGate::Ready => {}
            WakeGate::Busy => return Err(SessionError::Busy),
            WakeGate::Reject(err) => return Err(err),
        }
        live.touch().await;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        drop(_action);
        let _action = live.ensure_driver_and_lock(&self.engine).await?;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        match self.parent_wake_gate(&live, parent_id).await? {
            WakeGate::Ready => {}
            WakeGate::Busy => return Err(SessionError::Busy),
            WakeGate::Reject(err) => return Err(err),
        }
        launch_turn_as(
            &self.engine,
            &live,
            TurnSpec::hidden_system(&bounded_prompt),
            LaunchMode::Warm,
        )
        .await?;
        Ok(true)
    }

    /// 快速判断指定主会话是否派发过子会话（O(1) 索引探测，供普通无子会话主会话直接短路跳过协作续跑）。
    pub async fn has_child_sessions(&self, parent_id: &str) -> bool {
        self.engine
            .store
            .has_child_sessions(parent_id)
            .await
            .unwrap_or(true)
    }

    /// 按单个已知 `child_id` 精确查询其未归档待父处理提问，避免回扫全表或其他兄弟子会话。
    pub async fn list_collab_pending_questions_for_child(
        &self,
        child_id: &str,
    ) -> Vec<PendingCollabQuestion> {
        if let Some(live) = self.lives.lock().await.get(child_id).cloned() {
            let state = live.inner.lock().await;
            if state.session.archived || state.pending_questions.is_empty() {
                return Vec::new();
            }
            let Some(ref pid) = state.session.parent_id else {
                return Vec::new();
            };
            let mut items: Vec<PendingCollabQuestion> = state
                .pending_questions
                .iter()
                .filter(|q| q.awaiting_parent)
                .map(|q| PendingCollabQuestion {
                    parent_id: pid.clone(),
                    child_id: state.session.id.clone(),
                    child_title: state.session.title.clone(),
                    request_id: q.id.clone(),
                    prompt: parent_question_prompt(q),
                    deferred: q.deferred,
                    created_at: q.created_at,
                })
                .collect();
            sort_pending_questions(&mut items);
            return items;
        }
        let Ok(session) = self.stored_session(child_id).await else {
            return Vec::new();
        };
        if session.archived {
            return Vec::new();
        }
        let Some(ref pid) = session.parent_id else {
            return Vec::new();
        };
        let deferred =
            crate::sessions::records::load_pending_deferred_questions(&self.engine, child_id).await;
        let mut items: Vec<PendingCollabQuestion> = deferred
            .into_iter()
            .filter(|q| q.awaiting_parent)
            .map(|q| PendingCollabQuestion {
                parent_id: pid.clone(),
                child_id: session.id.clone(),
                child_title: session.title.clone(),
                request_id: q.id.clone(),
                prompt: parent_question_prompt(&q),
                deferred: q.deferred,
                created_at: q.created_at,
            })
            .collect();
        sort_pending_questions(&mut items);
        items
    }

    /// 权威只读查询待父会话处理的子会话提问列表（先查内存活跃态 `lives`，再仅补扫含提问事件的冷子会话）：
    /// - `parent_id = Some(pid)`：仅查该父会话下含提问事件的未归档直属子会话；
    /// - `parent_id = None`：仅查存在提问事件的未归档子会话，消除 N+1 全表 `UNION ALL`。
    ///
    /// 按 `(created_at, child_id, request_id)` 升序排列。
    pub async fn list_collab_pending_questions(
        &self,
        parent_id: Option<&str>,
    ) -> Vec<PendingCollabQuestion> {
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut items = Vec::new();
        let mut seen_ids = HashSet::with_capacity(snapshot.len());
        for live in snapshot {
            let state = live.inner.lock().await;
            seen_ids.insert(state.session.id.clone());
            if state.session.archived || state.pending_questions.is_empty() {
                continue;
            }
            let Some(ref pid) = state.session.parent_id else {
                continue;
            };
            if parent_id.is_some_and(|expected| expected != pid.as_str()) {
                continue;
            }
            for q in state.pending_questions.iter().filter(|q| q.awaiting_parent) {
                items.push(PendingCollabQuestion {
                    parent_id: pid.clone(),
                    child_id: state.session.id.clone(),
                    child_title: state.session.title.clone(),
                    request_id: q.id.clone(),
                    prompt: parent_question_prompt(q),
                    deferred: q.deferred,
                    created_at: q.created_at,
                });
            }
        }
        match self
            .engine
            .store
            .list_child_sessions_with_questions(parent_id)
            .await
        {
            Ok(sessions) => {
                for session in sessions {
                    if session.archived || seen_ids.contains(&session.id) {
                        continue;
                    }
                    let Some(ref pid) = session.parent_id else {
                        continue;
                    };
                    let deferred = crate::sessions::records::load_pending_deferred_questions(
                        &self.engine,
                        &session.id,
                    )
                    .await;
                    for q in deferred.into_iter().filter(|q| q.awaiting_parent) {
                        items.push(PendingCollabQuestion {
                            parent_id: pid.clone(),
                            child_id: session.id.clone(),
                            child_title: session.title.clone(),
                            request_id: q.id.clone(),
                            prompt: parent_question_prompt(&q),
                            deferred: q.deferred,
                            created_at: q.created_at,
                        });
                    }
                }
            }
            Err(err) => {
                tracing::warn!("list_collab_pending_questions 扫描冷子会话失败: {err}");
            }
        }
        sort_pending_questions(&mut items);
        items
    }

    /// 父会话唤醒统一门禁（调用方持父 `action` 锁）：顶层/归档/错误态/暂停/授权依次判定，
    /// 全部通过后：空闲且无待决项为 `Ready`；空闲却挂有待真人处理的 `pending_questions` 或搁置 `queue`
    /// 因不会自然产出 `TurnFinished`，返回 `Reject` 使子提问立即转人工且不消费协作回执；仅有活跃回合时返回 `Busy`。
    async fn parent_wake_gate(
        &self,
        live: &LiveSession,
        parent_id: &str,
    ) -> Result<WakeGate, SessionError> {
        let (status, ready) = {
            let state = live.inner.lock().await;
            if state.session.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "仅顶层主会话支持协作唤醒".into(),
                ));
            }
            if state.session.archived {
                return Ok(WakeGate::Reject(SessionError::Archived));
            }
            if state.session.status == SessionStatus::Error {
                return Ok(WakeGate::Reject(SessionError::InvalidInput(
                    "父会话处于错误状态，子提问直接转人工".into(),
                )));
            }
            let ready = state.session.status == SessionStatus::Idle
                && state.gate != QueueGate::Held
                && state.queue.is_empty()
                && state.system_queue.is_empty()
                && state.pending.is_empty()
                && state.pending_questions.is_empty();
            (state.session.status, ready)
        };
        if self.collab_auto_continue_paused(parent_id).await? {
            return Ok(WakeGate::Reject(SessionError::InvalidInput(
                "父会话已暂停自动继续，子提问直接转人工".into(),
            )));
        }
        // 仅静态读取已配置授权（不做 CLI 探测，且处于父 `action` 锁内，严禁阻塞在探测上）；
        // 撤销全部授权后父会话不再挂载 mesh_team，已无读取子成果工具，不得唤醒或吞掉成果。
        if !self.has_configured_delegated_models().await? {
            return Ok(WakeGate::Reject(SessionError::InvalidInput(
                "全局协作授权已撤销，子提问直接转人工".into(),
            )));
        }
        if ready {
            Ok(WakeGate::Ready)
        } else if status == SessionStatus::Idle {
            Ok(WakeGate::Reject(SessionError::InvalidInput(
                "父会话空闲但挂有人工待处理事项，子提问直接转人工".into(),
            )))
        } else {
            Ok(WakeGate::Busy)
        }
    }

    /// 查询指定顶层会话是否处于协作自动继续暂停态（读取失败时记录告警并保守返回 `false`）。
    pub async fn is_auto_continue_paused(&self, session_id: &str) -> bool {
        match self.collab_auto_continue_paused(session_id).await {
            Ok(paused) => paused,
            Err(err) => {
                tracing::warn!(session_id, "查询协作自动继续暂停状态失败: {err}");
                false
            }
        }
    }

    /// 恢复协作只认用户的实际暂停状态，不能从近期对话反推。
    async fn collab_auto_continue_paused(&self, parent_id: &str) -> Result<bool, SessionError> {
        self.engine
            .store
            .is_auto_continue_paused(parent_id)
            .await
            .map_err(engine::map_store)
    }

    async fn is_child_question_awaiting_parent(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
    ) -> bool {
        if let Some(child_live) = self.lives.lock().await.get(child_id).cloned() {
            return child_live_has_awaiting_question(&child_live, parent_id, request_id).await;
        }
        // Hub 重启或空闲驱逐后的冷子会话可能仍留有持久化 `deferred + awaiting_parent` 提问，
        // 须回读存储真源以免唤醒路径误返 `Ok(false)` 将其静默吞掉。
        let Ok(stored) = self.stored_session(child_id).await else {
            return false;
        };
        if stored.archived || stored.parent_id.as_deref() != Some(parent_id) {
            return false;
        }
        let deferred =
            crate::sessions::records::load_pending_deferred_questions(&self.engine, child_id).await;
        if let Some(child_live) = self.lives.lock().await.get(child_id).cloned() {
            return child_live_has_awaiting_question(&child_live, parent_id, request_id).await;
        }
        deferred
            .iter()
            .any(|q| q.id == request_id && q.deferred && q.awaiting_parent)
    }

    async fn collect_valid_unhandled_turns(
        &self,
        parent_id: &str,
    ) -> Result<Vec<PendingCollabTurn>, SessionError> {
        let unhandled = self
            .engine
            .store
            .list_collab_turns(parent_id, None, true)
            .await
            .map_err(engine::map_store)?;
        if unhandled.is_empty() {
            return Ok(Vec::new());
        }
        let mut attached = self
            .engine
            .store
            .list_child_sessions(parent_id, false)
            .await
            .map_err(engine::map_store)?;
        self.overlay_live_sessions(&mut attached).await;
        let valid_children: HashMap<String, String> = attached
            .into_iter()
            .filter(|child| !child.archived)
            .map(|child| (child.id, child.title))
            .collect();
        let mut pending = Vec::new();
        for turn in unhandled {
            if turn.handled_at.is_some()
                || !matches!(
                    turn.status,
                    CollabTurnStatus::Done | CollabTurnStatus::Error
                )
            {
                continue;
            }
            if let Some(title) = valid_children.get(&turn.child_id) {
                pending.push(PendingCollabTurn {
                    child_title: title.clone(),
                    turn,
                });
            }
        }
        Ok(pending)
    }
}

fn sort_pending_questions(items: &mut [PendingCollabQuestion]) {
    items.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.child_id.cmp(&b.child_id))
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
}

/// 校验已驻留内存的子会话是否仍未归档、归属指定父会话且挂有对应 `awaiting_parent` 提问。
async fn child_live_has_awaiting_question(
    child_live: &LiveSession,
    parent_id: &str,
    request_id: &str,
) -> bool {
    let state = child_live.inner.lock().await;
    !state.session.archived
        && state.session.parent_id.as_deref() == Some(parent_id)
        && state
            .pending_questions
            .iter()
            .any(|q| q.id == request_id && q.awaiting_parent)
}

/// 仅确认属于当前未处理集合、且在最终提示词中完整可见的轮次；
/// 显式 ID 数超过待处理总数（重复或越界注入）即 fail-closed 返回空，绝不扩大确认范围。
fn resolve_confirmed_turn_ids(
    pending: &[PendingCollabTurn],
    explicit_ids: &[String],
    bounded_prompt: &str,
) -> Vec<String> {
    if explicit_ids.len() > pending.len() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::with_capacity(explicit_ids.len());
    for id in explicit_ids {
        let known = pending.iter().any(|p| p.turn.turn_id == *id);
        if known && contains_turn_id(bounded_prompt, id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// 边界安全的 `turn_id` 完整可见性校验：排除前缀误命中与截断省略号处的半截 ID。
fn contains_turn_id(text: &str, turn_id: &str) -> bool {
    if turn_id.is_empty() {
        return false;
    }
    let is_ident = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_';
    let mut offset = 0;
    while let Some(pos) = text[offset..].find(turn_id) {
        let start = offset + pos;
        let end = start + turn_id.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident(c));
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident(c) && c != '…');
        if before_ok && after_ok {
            return true;
        }
        let step = text[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

fn parent_question_prompt(q: &mesh_protocol::QuestionRequest) -> String {
    if q.items.len() == 1 && q.items[0].options.is_empty() {
        return q.summary();
    }
    serde_json::to_string(&q.items).unwrap_or_else(|_| q.summary())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(id: &str) -> PendingCollabTurn {
        PendingCollabTurn {
            child_title: "子会话".into(),
            turn: CollabTurn {
                turn_id: id.into(),
                parent_id: "p".into(),
                child_id: "c".into(),
                round: 1,
                status: CollabTurnStatus::Done,
                start_seq: None,
                end_seq: None,
                summary: None,
                error: None,
                handled_at: None,
                created_at: 0,
                finished_at: None,
            },
        }
    }

    #[test]
    fn confirmed_ids_are_subset_of_pending_and_visible_in_prompt() {
        let items = [pending("turn-1"), pending("turn-2")];
        let ids = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let prompt = "已完成 turn-1，turn-22 与 turn-2…";
        // 仅确认完整可见的已知轮次：前缀误命中、截断半截 ID 与未知 ID 都不算。
        assert_eq!(
            resolve_confirmed_turn_ids(&items, &ids(&["turn-1", "turn-2"]), prompt),
            ids(&["turn-1"])
        );
        assert_eq!(
            resolve_confirmed_turn_ids(&items, &ids(&["turn-9"]), "turn-9"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn oversized_explicit_id_list_fails_closed() {
        let items = [pending("turn-1")];
        let flood: Vec<String> = ["turn-1", "turn-1", "turn-x"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        // 显式 ID 数超过待处理总数（重复或越界注入）一律不确认，绝不扩大确认范围。
        assert!(resolve_confirmed_turn_ids(&items, &flood, "turn-1 turn-x").is_empty());
    }
}
