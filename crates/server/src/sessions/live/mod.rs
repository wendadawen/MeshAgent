//! 活跃会话内存态：驱动句柄、排队消息、待审批/提问列表与回合计时。

mod driver;
mod persist;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalRequest, ProviderKind, QuestionRequest, QueuedMessage, Session, SessionStatus, TurnKind,
};
use mesh_providers::{DriverSession, ProviderError};
use tokio::sync::Mutex;

use crate::sessions::SessionError;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::telemetry::ActiveTurn;
use crate::util::now_ms;
pub(in crate::sessions) use driver::MAX_LAUNCH_RETRIES;
pub(in crate::sessions) use persist::{
    STOP_DRIVER_TIMEOUT, spawn_stop_driver, stop_driver_bounded,
};

/// 单轮收尾结算结果（供正常结束、启动失败与驱动异常退出三条路径共享，避免状态遗漏）。
pub(in crate::sessions) struct FinishedTurn {
    pub released_answer: Option<String>,
    pub session: Session,
    pub turn_id: String,
    pub model_label: String,
    pub provider: ProviderKind,
    pub duration_ms: u64,
    pub wait_ms: u64,
    pub rev: u64,
    pub emit_compact_boundary: bool,
    pub git_base_sha: Option<String>,
    pub receipts: Vec<String>,
    pub unseen_steers: Vec<String>,
    pub quiet: bool,
}

pub(in crate::sessions) type SessionSnapshot = (u64, Session);
/// 已从 `LiveState` 摘除、待回收的旧驱动，以及需要对外广播的 `process_alive=false` 快照。
pub(in crate::sessions) type TakenDriver =
    (Option<Arc<dyn DriverSession>>, Option<SessionSnapshot>);

/// 进程内正在托管的会话。
pub(in crate::sessions) struct LiveSession {
    /// 会话不可变标识，热路径发布事件无需锁 `inner` 读取。
    pub id: String,
    pub inner: Mutex<LiveState>,
    /// 最近已提交的快照版本；先取此锁再取全局发布锁，禁止持有 inner 时等待此锁。
    pub persist_gate: Mutex<u64>,
    /// 串行化发消息、打断、参数变更与轮次收尾，避免队列和状态交错。
    pub action: Mutex<()>,
    /// 串行化底层 CLI 驱动拉起与预热，不占 `action` 锁，确保冷启动期间打断与排队立即响应。
    pub driver_init: Mutex<()>,
    pub draining: tokio::sync::watch::Sender<bool>,
}

pub(in crate::sessions) struct LiveState {
    pub session: Session,
    session_rev: u64,
    pub driver: Option<Arc<dyn DriverSession>>,
    pub queue: VecDeque<QueuedMessage>,
    pub pending: Vec<ApprovalRequest>,
    pub pending_questions: Vec<QuestionRequest>,
    /// 当前回合的全部运行期状态；结束或回滚时整体 `take()` / 置空，不会残留零散字段。
    pub current_turn: Option<ActiveTurn>,
    /// 用户队列闸门：手动打断后搁置，忙时提升后优先启动队首。
    pub gate: QueueGate,
    pub(in crate::sessions) driver_gen: u64,
    /// 最近一次活跃时间（用于空闲超时休眠热进程）。
    pub last_activity: Instant,
    /// 最近一次活跃的 Unix 毫秒时间戳（供前端展示闲置时长）。
    pub last_active_at: i64,
    /// 最近一次产生未读结果时的会话版本。看过该版本即已读，改名等后续改动不算新结果。
    pub unread_at: i64,
    /// 当前常驻子进程的启动时间戳（Unix 毫秒）。
    pub driver_started_at: Option<i64>,
    /// 外部 MCP 或总控 MCP 挂载状态发生变化，空闲态下轮启动前自动无感重建热进程。
    pub mcp_dirty: bool,
    /// 当前存活驱动启动时实际传入的自动压缩参数，用于窗口确认或切模型后重建驱动。
    pub applied_auto_compact: Option<String>,
    /// 当前存活驱动启动时实际传入的 Claude Prompt Cache TTL 参数。
    pub applied_claude_cache_ttl: Option<mesh_protocol::ClaudeCacheTtlConfig>,
    /// 连续失败次数（含自动继续的每一次）：成功或用户重新发起时清零。
    /// 决定下次自动继续的等待时间；进程退出或执行失败到第 2 次起搁置排队。
    pub consecutive_failures: u32,
    /// 正在冷启动/执行或已排队等待投递的异步提问回答（`question_id -> turn_id 或 queue_id`），防重复提交双重发射。
    pub in_flight_deferred_answers: HashMap<String, String>,
}

impl LiveState {
    pub(in crate::sessions) fn clear_deferred_answer_owner(&mut self, owner: &str) -> bool {
        let before = self.in_flight_deferred_answers.len();
        self.in_flight_deferred_answers.retain(|_, v| v != owner);
        self.in_flight_deferred_answers.len() != before
    }

    pub(in crate::sessions) fn advance_rev(&mut self) -> u64 {
        self.session_rev = self.session_rev.saturating_add(1);
        self.session_rev
    }

    /// 在修改会话的同一把 inner 锁内分配版本，不能按异步落盘的先后分配。
    pub(in crate::sessions) fn snapshot(&mut self) -> SessionSnapshot {
        (self.advance_rev(), self.session.clone())
    }

    pub(in crate::sessions) fn turn_id(&self) -> Option<&str> {
        self.current_turn.as_ref().map(|turn| turn.id.as_str())
    }

    pub(in crate::sessions) fn turn_kind(&self) -> Option<TurnKind> {
        self.current_turn.as_ref().map(|turn| turn.kind)
    }

    pub(in crate::sessions) fn dispatched(&self) -> bool {
        self.current_turn.as_ref().is_some_and(|t| t.dispatched)
    }

    pub(in crate::sessions) fn cold_launching(&self) -> bool {
        self.current_turn
            .as_ref()
            .is_some_and(|t| t.initializing.is_some())
    }

    pub(in crate::sessions) fn interrupting(&self) -> bool {
        self.current_turn.as_ref().is_some_and(|t| t.interrupting)
    }

    pub(in crate::sessions) fn interrupt_unconfirmed(&self) -> bool {
        self.current_turn
            .as_ref()
            .is_some_and(|t| t.interrupt_unconfirmed)
    }

    pub(in crate::sessions) fn mark_wait_start(&mut self) {
        if let Some(turn) = self.current_turn.as_mut() {
            turn.mark_wait_start();
            // 这一轮找过用户了，收尾照常提醒。
            turn.quiet = false;
        }
    }

    pub(in crate::sessions) fn has_blocking_questions(&self) -> bool {
        self.pending_questions.iter().any(|q| !q.deferred)
    }

    /// 是否有阻塞提问在等用户（等父会话回答的不算）。
    pub(in crate::sessions) fn has_user_blocking_questions(&self) -> bool {
        self.pending_questions
            .iter()
            .any(|q| !q.deferred && !q.awaiting_parent)
    }

    pub(in crate::sessions) fn flush_wait_if_clear(&mut self) {
        if self.pending.is_empty()
            && !self.has_blocking_questions()
            && let Some(turn) = self.current_turn.as_mut()
        {
            turn.flush_wait();
        }
    }

    /// 只在取走当前轮次时决定续跑，终态后再收到 EOF 不重复计数。
    pub(in crate::sessions) fn finish_with_queue(
        &mut self,
        ok: bool,
        interrupted: bool,
        code: Option<mesh_protocol::ErrorCode>,
    ) -> Option<(FinishedTurn, bool)> {
        use mesh_protocol::ErrorCode;
        let turn = self.current_turn.as_ref()?;
        let hold = if interrupted {
            self.gate == QueueGate::Open && !turn.queue_resumed_during_interrupt
        } else if ok {
            false
        } else {
            let stopping = turn.interrupting && self.gate != QueueGate::Promoting;
            match code {
                Some(ErrorCode::AgentExited | ErrorCode::TurnFailed) => {
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    stopping || self.consecutive_failures >= 2
                }
                Some(ErrorCode::InvalidInput | ErrorCode::Unsupported) => stopping,
                _ => true,
            }
        };
        let changed = hold && self.hold_if_nonempty();
        self.finish_turn_state(ok, interrupted)
            .map(|turn| (turn, changed))
    }

    /// 统一收尾本轮状态：整体取走 `current_turn`，清空审批/提问并切换会话状态。
    pub(in crate::sessions) fn finish_turn_state(
        &mut self,
        ok: bool,
        interrupted: bool,
    ) -> Option<FinishedTurn> {
        let turn = self.current_turn.take()?;
        let done = ok && !interrupted;
        let released_answer = self
            .clear_deferred_answer_owner(&turn.id)
            .then_some(turn.answering_question_id.clone())
            .flatten();
        self.pending.clear();
        if done {
            self.consecutive_failures = 0;
        }
        // 异步轮次型提问（如 Codex `request_user_input_async`、Agy `ask_question`）不属于单轮阻塞 RPC，
        // 仅在消息真实投递或归档时关闭，非关联轮次失败/打断或冷启动提前打断均不得静默清空。
        self.pending_questions.retain(|q| q.deferred);
        if turn.reset_context_on_finish {
            self.session.context_used = None;
            self.session.context_limit = 0;
        }
        // 压缩未测得压缩后水位时旧高水位已失真：已知压缩前水位且成功收尾，或边界已落下，均须清空。
        // 若压缩前水位未知且未发边界事件（如直接上报压缩后水位的驱动），保留本轮观测值。
        let emit_compact_boundary = turn.compact.is_some_and(|compact| {
            let should_clear = !compact.measured_post
                && (compact.boundary_emitted || (done && compact.pre_used.is_some()));
            if should_clear {
                self.session.context_used = None;
            }
            done && !compact.boundary_emitted
        });
        let (model_label, provider, turn_id, git_base_sha) = (
            turn.model_label.clone(),
            turn.provider,
            turn.id.clone(),
            turn.git_base_sha.clone(),
        );
        let (duration_ms, wait_ms) = turn.timing();
        self.session.status = if ok || interrupted {
            SessionStatus::Idle
        } else {
            SessionStatus::Error
        };
        // 非打断、未归档的顶层会话无论成功或出错均标为未读；附着子会话与被打断回合保持已读。
        // 静默轮里若又向用户提了问，照常提醒。
        let quiet = turn.quiet && done && self.pending_questions.iter().all(|q| q.awaiting_parent);
        if !quiet {
            self.session.unread =
                !interrupted && !self.session.archived && self.session.parent_id.is_none();
        }
        crate::sessions::pump::sync_pending_summary(self);
        let now = now_ms();
        self.session.updated_at = now.max(self.session.updated_at.saturating_add(1));
        self.unread_at = self.session.updated_at;
        self.mark_active(now);
        let (rev, session) = self.snapshot();
        Some(FinishedTurn {
            released_answer,
            receipts: turn.receipts,
            unseen_steers: turn.unseen_steers,
            quiet,
            session,
            turn_id,
            model_label,
            provider,
            duration_ms,
            wait_ms,
            rev,
            emit_compact_boundary,
            git_base_sha,
        })
    }

    /// 测试辅助：不经落盘直接装入一个普通对话回合。
    #[cfg(test)]
    pub(in crate::sessions) fn begin_test_turn(&mut self, id: &str) {
        let turn = ActiveTurn::new(id.into(), TurnKind::Chat, &self.session, false, false);
        self.current_turn = Some(turn);
    }

    /// 驱动当前是否处于可安全休眠卸载的空闲态（无运行中回合、无待处理审批/阻塞提问、无活跃排队）。
    pub(in crate::sessions) fn can_detach_driver(&self) -> bool {
        !is_busy(self.session.status)
            && self.current_turn.is_none()
            && (self.session.archived || !self.has_pending_work())
            && self.pending.is_empty()
            && !self.has_blocking_questions()
    }

    /// 活跃会话是否完全空闲且无任何挂起状态，可安全从内存 `lives` 索引驱逐。
    pub(in crate::sessions) fn is_evictable(&self) -> bool {
        self.driver.is_none()
            && !is_busy(self.session.status)
            && self.current_turn.is_none()
            && self.queue.is_empty()
            && self.pending.is_empty()
            && self.pending_questions.is_empty()
            && self.in_flight_deferred_answers.is_empty()
    }

    pub(super) fn driver_matches_config(
        &self,
        auto_compact: &Option<String>,
        claude_cache_ttl: &Option<mesh_protocol::ClaudeCacheTtlConfig>,
    ) -> bool {
        self.driver.is_some()
            && !self.mcp_dirty
            && &self.applied_auto_compact == auto_compact
            && &self.applied_claude_cache_ttl == claude_cache_ttl
    }

    /// 递增驱动代际并清理进程存活字段，返回被分离的驱动与需要对外广播的会话快照。
    pub(in crate::sessions) fn take_driver(&mut self) -> TakenDriver {
        self.driver_gen = self.driver_gen.saturating_add(1);
        let was_alive = self.session.process_alive;
        self.session.process_alive = false;
        self.driver_started_at = None;
        self.mcp_dirty = false;
        self.applied_auto_compact = None;
        self.applied_claude_cache_ttl = None;
        (self.driver.take(), was_alive.then(|| self.snapshot()))
    }

    /// `live_for` 入表后复核最新落盘快照：无条件刷新字段并推进 `last_active_at`，
    /// 同时保留入表期间不持 `action` 锁的 `mark_session_read` 已读状态。
    pub(in crate::sessions) fn refresh_from_stored(&mut self, mut latest: Session) {
        if self.session_rev > 0 && !self.session.unread {
            latest.unread = false;
        }
        self.last_active_at = self.last_active_at.max(latest.updated_at);
        self.session = latest;
    }

    /// 统一刷新活跃时间戳：单调时钟与墙钟同步推进，杜绝两套时钟分叉。
    pub(in crate::sessions) fn mark_active(&mut self, now: i64) {
        self.last_activity = Instant::now();
        self.last_active_at = now;
    }

    /// 计算当前已闲置时长：取单调时钟与墙钟差值的较大者，兼容 macOS 休眠期间单调时钟暂停。
    pub(in crate::sessions) fn idle_elapsed(&self, now: i64) -> Duration {
        let mono = self.last_activity.elapsed();
        let wall_ms = now.saturating_sub(self.last_active_at).max(0) as u64;
        mono.max(Duration::from_millis(wall_ms))
    }
}

pub(in crate::sessions) fn is_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

impl LiveSession {
    pub(in crate::sessions) fn new(session: Session) -> Self {
        let id = session.id.clone();
        let last_active_at = session.updated_at;
        Self {
            id,
            inner: Mutex::new(LiveState {
                unread_at: session.updated_at,
                session,
                session_rev: 0,
                driver: None,
                queue: VecDeque::new(),
                pending: Vec::new(),
                pending_questions: Vec::new(),
                current_turn: None,
                gate: QueueGate::Open,
                driver_gen: 0,
                last_activity: Instant::now(),
                last_active_at,
                driver_started_at: None,
                mcp_dirty: false,
                applied_auto_compact: None,
                applied_claude_cache_ttl: None,
                consecutive_failures: 0,
                in_flight_deferred_answers: HashMap::new(),
            }),
            persist_gate: Mutex::new(0),
            action: Mutex::new(()),
            driver_init: Mutex::new(()),
            draining: tokio::sync::watch::Sender::new(false),
        }
    }

    pub(in crate::sessions) async fn touch(&self) {
        let mut state = self.inner.lock().await;
        state.mark_active(now_ms());
    }
}

pub(in crate::sessions) fn provider_err(err: ProviderError) -> SessionError {
    SessionError::Provider(err.to_string())
}

#[cfg(test)]
#[path = "../live_tests.rs"]
mod tests;
