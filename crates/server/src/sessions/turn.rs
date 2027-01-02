//! 轮次启动：统一的 `TurnSpec` + `launch`（热/冷两种模式）、启动失败回滚与回合收尾。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use mesh_protocol::{
    CollabTurn, ContextResetKind, DecisionActor, ErrorCode, ErrorPayload, ImageAttachment,
    TurnKind, TurnUsage,
};
use mesh_providers::{ProviderError, TurnInput};

use crate::sessions::SessionError;
use crate::sessions::collab::{CollabDispatch, CollabFinish};
use crate::sessions::engine::Engine;
use crate::sessions::live::{FinishedTurn, LiveSession, provider_err};
use crate::sessions::telemetry::context_boundary_with_limit;

mod queue;
mod reserve;

mod delivery;
pub(super) use delivery::confirm_delivery;
use delivery::deliver;
pub(super) use queue::{
    DeferredSteer, SteerOutcome, enqueue, enqueue_preserving_gate, enqueue_with_resume,
    launch_promoted_message, settle_after_turn, try_steer,
};
use reserve::{ReserveSpec, Reserved, reserve_turn};

/// 只有入库前失败才允许将消息放回；已提交的启动失败按是否属于驱动不可用决定搁置停步或续跑下一项。
enum LaunchError {
    BeforeCommit(SessionError),
    Committed(SessionError),
}

impl From<SessionError> for LaunchError {
    fn from(err: SessionError) -> Self {
        Self::BeforeCommit(err)
    }
}

async fn after_launch<T>(
    engine: &Engine,
    live: &Arc<LiveSession>,
    result: Result<T, LaunchError>,
) -> Result<T, SessionError> {
    match result {
        Ok(value) => Ok(value),
        Err(LaunchError::BeforeCommit(err)) => Err(err),
        Err(LaunchError::Committed(err)) => {
            if let Err(next) = settle_after_turn(engine, live).await {
                tracing::warn!("启动失败后续跑队列出错：{next}");
            }
            Err(err)
        }
    }
}

/// 启动一轮的参数：回合种类、送交驱动的文本与附件，以及落盘/协作/暂停标记等策略位。
pub(super) struct TurnSpec {
    queued_id: Option<String>,
    /// 客户端发送键，原样写进 `UserMessage` 供界面精确核销。
    pub(super) send_key: Option<String>,
    pub(super) retry_of: Option<String>,
    kind: TurnKind,
    text: String,
    images: Vec<ImageAttachment>,
    collab: Option<CollabDispatch>,
    /// 是否落盘并广播 `UserMessage`（协作自动继续提示仅送交驱动，不展示为用户消息）。
    record_user_message: bool,
    clear_auto_continue_paused: bool,
    /// 本轮为回答某条指定 `deferred` 异步提问而发起（用于幂等防重与精准闭合）。
    answering_question_id: Option<String>,
    /// 覆盖按派工关系推断的答复来源。
    answered_by: Option<DecisionActor>,
    /// 处理子会话提问的唤醒轮：成功收尾不点红点、不发通知。
    quiet: bool,
    /// 是否由用户主动发送消息触发（为真时推进 `last_user_message_at`，已置顶时同步上浮 `pinned_at`）。
    record_user_message_at: bool,
    bumped_pinned_at: Option<i64>,
}

impl TurnSpec {
    fn new(kind: TurnKind, text: &str) -> Self {
        Self {
            kind,
            retry_of: None,
            send_key: None,
            queued_id: None,
            text: text.to_owned(),
            images: Vec::new(),
            collab: None,
            record_user_message: true,
            clear_auto_continue_paused: false,
            answering_question_id: None,
            answered_by: None,
            quiet: false,
            record_user_message_at: false,
            bumped_pinned_at: None,
        }
    }

    pub(super) fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    pub(super) fn answered_by(mut self, actor: DecisionActor) -> Self {
        self.answered_by = Some(actor);
        self
    }

    pub(super) fn with_answering_question(mut self, question_id: &str) -> Self {
        self.answering_question_id = Some(question_id.to_owned());
        self
    }

    pub(super) fn with_user_message_bump(mut self, bumped_pinned_at: Option<i64>) -> Self {
        self.record_user_message_at = true;
        self.bumped_pinned_at = bumped_pinned_at;
        self
    }

    /// 用户对话轮次；`resume` 为真时在同一事务内解除顶层会话的协作自动继续暂停标记。
    pub(super) fn chat(text: &str, images: Vec<ImageAttachment>, resume: bool) -> Self {
        Self {
            images,
            clear_auto_continue_paused: resume,
            ..Self::new(TurnKind::Chat, text)
        }
    }

    /// Hub 系统唤醒轮次（定时器/后台任务完工），不覆盖未命名会话标题。
    pub(super) fn system(text: &str) -> Self {
        Self::new(TurnKind::System, text)
    }

    /// 协作自动继续轮次：有界内部提示仅送交驱动，绝不落盘或广播 `UserMessage`，保留主 Agent 实际回复。
    pub(super) fn hidden_system(text: &str) -> Self {
        Self {
            record_user_message: false,
            ..Self::system(text)
        }
    }

    /// 父派工协作轮次，启动记录以 `CollabTurn` 一并落盘。
    pub(super) fn collab(kind: TurnKind, text: &str, dispatch: CollabDispatch) -> Self {
        Self {
            collab: Some(dispatch),
            ..Self::new(kind, text)
        }
    }
}

/// 启动模式：`Warm` 驱动已就绪，同步投递；`Cold` 先落盘占位秒回，再转后台预热并投递（任何轮次类型通用）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LaunchMode {
    Warm,
    Cold,
}

/// 启动成功的结果：协作轮次已落盘的 `CollabTurn`。
pub(super) struct Launched {
    pub collab: Option<CollabTurn>,
}

/// 已占位落盘、等待送交驱动的一轮。
struct PendingTurn {
    kind: TurnKind,
    turn_id: String,
    user_msg_seq: Option<u64>,
    turn_started_seq: Option<u64>,
    answering_question_id: Option<String>,
    actor: DecisionActor,
    input: TurnInput,
    collab: Option<CollabTurn>,
}

/// 预检热/冷模式后启动一轮，保留入库前后失败的区分（供队列续跑决定是否放回）。
async fn launch_auto(
    engine: &Engine,
    live: &Arc<LiveSession>,
    spec: TurnSpec,
) -> Result<Launched, LaunchError> {
    let mode = if live.prepare_cold_launch(engine).await? {
        LaunchMode::Cold
    } else {
        LaunchMode::Warm
    };
    launch(engine, live, spec, mode).await
}

/// 启动一轮并在已提交失败时收尾续跑；所有唤醒与发消息入口共用，冷启动绝不在 `action` 锁内同步等待。
pub(super) async fn launch_turn(
    engine: &Engine,
    live: &Arc<LiveSession>,
    spec: TurnSpec,
) -> Result<Launched, SessionError> {
    let mode = if live.prepare_cold_launch(engine).await? {
        LaunchMode::Cold
    } else {
        LaunchMode::Warm
    };
    launch_turn_as(engine, live, spec, mode).await
}

/// 以调用方已判定的热/冷模式启动一轮并收尾（也供测试精确复现冷启动窗口）。
pub(super) async fn launch_turn_as(
    engine: &Engine,
    live: &Arc<LiveSession>,
    spec: TurnSpec,
    mode: LaunchMode,
) -> Result<Launched, SessionError> {
    let result = launch(engine, live, spec, mode).await;
    after_launch(engine, live, result).await
}

async fn launch(
    engine: &Engine,
    live: &Arc<LiveSession>,
    spec: TurnSpec,
    mode: LaunchMode,
) -> Result<Launched, LaunchError> {
    let TurnSpec {
        retry_of,
        send_key,
        queued_id,
        kind,
        text,
        images,
        collab,
        record_user_message,
        clear_auto_continue_paused,
        answering_question_id,
        answered_by,
        quiet,
        record_user_message_at,
        bumped_pinned_at,
    } = spec;
    let actor = answered_by.unwrap_or(if collab.is_some() {
        DecisionActor::ParentSession
    } else {
        DecisionActor::Human
    });
    let collab = match (collab, answering_question_id.as_deref()) {
        (None, Some(qid)) => engine.answer_dispatch(live, qid).await?,
        (dispatch, _) => dispatch,
    };
    let cold = mode == LaunchMode::Cold;
    // Git 仓库先提交用户输入，探测 HEAD 和投递均在回执之后执行。
    let background = if cold {
        true
    } else if collab.is_none() && kind == TurnKind::Chat {
        let cwd = live.inner.lock().await.session.cwd.clone();
        match cwd {
            Some(dir) => tokio::task::spawn_blocking(move || {
                crate::workspace::git::has_git_marker(std::path::Path::new(&dir))
            })
            .await
            .unwrap_or(false),
            None => false,
        }
    } else {
        false
    };
    let user_payload = record_user_message.then(|| (text.as_str(), images.clone(), send_key));
    let Reserved {
        driver,
        turn_id,
        collab: saved,
        user_msg_seq,
        turn_started_seq,
    } = reserve_turn(
        engine,
        live,
        ReserveSpec {
            retry_of,
            queued_id,
            kind,
            user_payload,
            collab,
            clear_auto_continue_paused,
            require_driver: !cold,
            background,
            answering_question_id: answering_question_id.clone(),
            quiet,
            record_user_message_at,
            bumped_pinned_at,
        },
    )
    .await?;
    let pending = PendingTurn {
        kind,
        turn_id,
        user_msg_seq,
        turn_started_seq,
        answering_question_id,
        actor,
        input: TurnInput {
            delivery_id: None,
            text,
            images,
        },
        collab: saved.clone(),
    };
    if background {
        tokio::spawn(complete_cold_turn(
            engine.clone(),
            Arc::clone(live),
            pending,
        ));
    } else {
        let outcome = deliver(engine, live, driver, pending).await;
        finish_launch(engine, live, saved.as_ref(), outcome, true).await?;
    }
    Ok(Launched { collab: saved })
}

/// 自动继续：沿用原轮次编号重新拉起并投递。
pub(super) fn redeliver(
    engine: &Engine,
    live: &Arc<LiveSession>,
    kind: TurnKind,
    turn_id: String,
    input: TurnInput,
    user_msg_seq: Option<u64>,
    collab: Option<CollabTurn>,
) {
    let actor = if collab.is_some() {
        DecisionActor::ParentSession
    } else {
        DecisionActor::Human
    };
    let pending = PendingTurn {
        kind,
        turn_id,
        user_msg_seq,
        turn_started_seq: None,
        answering_question_id: None,
        actor,
        input,
        collab,
    };
    tokio::spawn(complete_cold_turn(
        engine.clone(),
        Arc::clone(live),
        pending,
    ));
}

/// 冷启动后台流程：预热驱动后在 `action` 锁内投递；期间被打断（轮次已变）则放弃投递。
fn complete_cold_turn(
    engine: Engine,
    live: Arc<LiveSession>,
    turn: PendingTurn,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    // 显式装箱切断「启动 → 冷启动 → 收尾续跑 → 启动」的异步类型环，使 `Send` 可判定。
    Box::pin(async move {
        let git_base_sha = live.inner.lock().await.session.cwd.clone();
        let base = async {
            match git_base_sha {
                Some(dir) => crate::workspace::git::read_head_sha(std::path::Path::new(&dir)).await,
                None => None,
            }
        };
        let (git_base_sha, ensure_res) = tokio::join!(
            base,
            live.ensure_driver_for_turn(&engine, Some(&turn.turn_id))
        );
        let _action = live.action.lock().await;
        if *live.draining.borrow() {
            return;
        }
        let driver = {
            let mut state = live.inner.lock().await;
            if state.turn_id() != Some(turn.turn_id.as_str()) {
                return;
            }
            if let Some(active) = state.current_turn.as_mut() {
                active.initializing = None;
                // 自动继续保留本轮最初的提交锚点。
                active.git_base_sha = active.git_base_sha.take().or(git_base_sha);
            }
            state.driver.clone()
        };
        let collab = turn.collab.clone();
        let outcome = match ensure_res {
            Err(err) => Err(ProviderError::Process(err.to_string())),
            Ok(()) => deliver(&engine, &live, driver, turn).await,
        };
        let result = finish_launch(&engine, &live, collab.as_ref(), outcome, false).await;
        if let Err(err) = after_launch(&engine, &live, result).await {
            tracing::warn!("启动后投递失败：{err}");
        }
    })
}
/// 驱动自己开跑了一段：登记成系统轮次，正文、审批和停止都走正常流程。
/// 已有轮次占着时只记下来，等驱动报告并入或结束。
pub(super) async fn adopt_self_turn(
    engine: &Engine,
    live: &LiveSession,
) -> Result<(), SessionError> {
    {
        let mut state = live.inner.lock().await;
        let generation = state.driver_gen;
        if let Some(turn) = state.current_turn.as_mut() {
            turn.self_segment = Some(generation);
            return Ok(());
        }
    }
    let spec = ReserveSpec {
        retry_of: None,
        queued_id: None,
        kind: TurnKind::System,
        user_payload: None,
        collab: None,
        clear_auto_continue_paused: false,
        require_driver: true,
        background: false,
        answering_question_id: None,
        quiet: false,
        record_user_message_at: false,
        bumped_pinned_at: None,
    };
    match reserve_turn(engine, live, spec).await {
        Ok(_) => Ok(()),
        // 已归档或正在停机，驱动随后会被停掉。
        Err(LaunchError::BeforeCommit(SessionError::Archived | SessionError::Busy)) => Ok(()),
        Err(LaunchError::BeforeCommit(err) | LaunchError::Committed(err)) => Err(err),
    }
}

/// 启动一轮上下文压缩，与普通轮次共享状态流转和失败回滚机制。
pub(super) async fn begin_compact(
    engine: &Engine,
    live: &Arc<LiveSession>,
) -> Result<(), SessionError> {
    let spec = ReserveSpec {
        retry_of: None,
        queued_id: None,
        kind: TurnKind::Compact,
        user_payload: None,
        collab: None,
        clear_auto_continue_paused: false,
        require_driver: true,
        background: false,
        answering_question_id: None,
        quiet: false,
        record_user_message_at: false,
        bumped_pinned_at: None,
    };
    let result = reserve_turn(engine, live, spec).await;
    let Reserved { driver, .. } = after_launch(engine, live, result).await?;
    let outcome = match driver {
        Some(driver) => driver.compact().await,
        None => Err(ProviderError::Process("会话驱动未就绪".into())),
    };
    let result = finish_launch(engine, live, None, outcome, true).await;
    after_launch(engine, live, result).await
}

fn is_driver_unavailable_code(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::ProviderUnavailable | ErrorCode::AgentExited | ErrorCode::AgentConnection
    )
}

async fn finish_launch(
    engine: &Engine,
    live: &LiveSession,
    collab: Option<&CollabTurn>,
    outcome: Result<(), ProviderError>,
    force_handled: bool,
) -> Result<(), LaunchError> {
    let Err(err) = outcome else {
        return Ok(());
    };
    let code = match &err {
        ProviderError::InvalidInput(_) => ErrorCode::InvalidInput,
        ProviderError::Unsupported(_) => ErrorCode::Unsupported,
        ProviderError::Unavailable(_) | ProviderError::Process(_) => ErrorCode::ProviderUnavailable,
    };
    let error = ErrorPayload::new(code, err.to_string());
    fail_committed_launch(engine, live, collab, error, force_handled).await;
    Err(LaunchError::Committed(provider_err(err)))
}

/// 回合终态参数（`TurnFinished` 事件载荷）。
pub(super) struct TurnOutcome {
    pub ok: bool,
    pub interrupted: bool,
    pub error: Option<ErrorPayload>,
    pub usage: Option<TurnUsage>,
    pub git_base_sha: Option<String>,
    pub git_head_sha: Option<String>,
}

/// 回合收尾公共序列：探测本轮提交锚点、落盘会话快照（压缩轮按需补边界）并广播 `TurnFinished`。
/// 落盘与广播各自尝试、互不阻断，返回首个错误；调用方负责后续排队续跑。
pub(super) async fn settle_turn(
    engine: &Engine,
    live: &LiveSession,
    finished: &FinishedTurn,
    mut outcome: TurnOutcome,
    collab: Option<CollabFinish<'_>>,
) -> Result<(), SessionError> {
    if let Some(dir) = finished
        .session
        .cwd
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        && let Some(head) = crate::workspace::git::read_head_sha(std::path::Path::new(dir)).await
        && finished.git_base_sha.as_deref() != Some(head.as_str())
    {
        outcome.git_base_sha = finished.git_base_sha.clone();
        outcome.git_head_sha = Some(head);
    }
    let boundary = finished.emit_compact_boundary.then(|| {
        context_boundary_with_limit(ContextResetKind::Compact, finished.session.context_limit)
    });
    let boundary = boundary.or_else(|| {
        finished
            .released_answer
            .as_ref()
            .map(|qid| mesh_protocol::Event::AnswerPending {
                question_id: qid.clone(),
                pending: false,
            })
    });
    crate::sessions::collab::settle_turn_atomic(engine, live, finished, boundary, outcome, collab)
        .await
}

async fn fail_committed_launch(
    engine: &Engine,
    live: &LiveSession,
    collab: Option<&CollabTurn>,
    error: ErrorPayload,
    force_handled: bool,
) {
    let driver_unavailable = is_driver_unavailable_code(error.code);
    let (finished, taken, broadcast_held) = {
        let mut state = live.inner.lock().await;
        // 驱动不可用或进程异常时，即使子进程尚未退出也须同步分离并由后台回收，避免后续轮次复用卡死驱动。
        let taken = if driver_unavailable && state.driver.is_some() {
            state.take_driver()
        } else {
            (None, None)
        };
        let (finished, broadcast_held) =
            match state.finish_with_queue(false, false, Some(error.code)) {
                Some((finished, held)) => (Some(finished), held),
                None => (None, false),
            };
        (finished, taken, broadcast_held)
    };
    let Some(finished) = finished else {
        if taken.0.is_some() || taken.1.is_some() {
            live.retire_and_persist(engine, taken, false).await;
        }
        if broadcast_held {
            live.broadcast_queue_state(engine, "启动失败时").await;
        }
        return;
    };
    if let Some(driver) = taken.0 {
        crate::sessions::live::spawn_stop_driver(driver);
    }
    if broadcast_held {
        live.broadcast_queue_state(engine, "启动失败时").await;
    }
    let collab_meta = collab.map(|c| CollabFinish {
        parent_id: c.parent_id.as_str(),
        force_handled,
    });
    let outcome = TurnOutcome {
        ok: false,
        interrupted: false,
        error: Some(error),
        usage: None,
        git_base_sha: None,
        git_head_sha: None,
    };
    if let Err(err) = settle_turn(engine, live, &finished, outcome, collab_meta).await {
        tracing::warn!("启动失败后收尾回合出错：{err}");
    }
}
