//! 会话全量统计与上下文变化曲线聚合（以 Hub SQLite 为唯一真值源，确保桌面端、移动端与网页端完全一致）。

use std::collections::VecDeque;
use std::time::Instant;

use mesh_protocol::{
    ContextResetKind, ContextSample, Event, EventEnvelope, ProviderKind, Session, SessionStats,
    TurnKind, TurnUsage,
};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::LiveSession;
use crate::util::now_ms;

const MAX_CONTEXT_SAMPLES: usize = 200;

/// 单个回合的运行期状态：回合开始时整体创建，收尾或回滚时整体丢弃。
pub(super) struct ActiveTurn {
    pub id: String,
    pub kind: TurnKind,
    /// 仅本轮由父会话派发。子会话本身不代表本轮消息的来源。
    pub dispatched: bool,
    /// 本轮是否正处于冷启动后台预热阶段（尚未发往底层驱动），用于区分正常冷启动打断与驱动异常丢失。
    pub initializing: Option<tokio::sync::watch::Sender<()>>,
    /// 本轮是否已发出第一段优雅打断信号；再次触发停止时直接升级为 Force Stop 强停解锁。
    pub interrupting: bool,
    /// 本轮打断调用已失败或超时（底层未确认）；此时若驱动异常 EOF，须按崩溃上报而非静默视为正常打断。
    pub interrupt_unconfirmed: bool,
    /// 打断收尾期间用户是否已显式入队新消息或点击恢复队列；为真时收尾不再将闸门翻回 `Held`。
    pub queue_resumed_during_interrupt: bool,
    /// 本轮启动时冻结的模型标签与厂商，避免运行中热切模型污染当前回合记账。
    pub model_label: String,
    pub provider: ProviderKind,
    /// 本轮执行中发生切模型/切档位，收尾时清零 `context_limit`，防旧模型尾包污染新模型。
    pub reset_context_on_finish: bool,
    /// 手动压缩轮次追踪状态（仅 `TurnKind::Compact` 期间为 `Some`）。
    pub compact: Option<CompactTurnState>,
    /// 本轮为回答某条指定 `deferred` 异步提问而启动（仅在 `deliver()` 成功后精确闭合该提问）。
    pub answering_question_id: Option<String>,
    pub answer: Option<(String, mesh_protocol::DecisionActor)>,
    pub handoff: Option<super::handoff::HandoffCommit>,
    /// 本轮启动时记录的工作区 Git `HEAD` 提交哈希（供收尾检测本轮是否产生新提交）。
    pub git_base_sha: Option<String>,
    started_at: Instant,
    wait_started_at: Option<Instant>,
    wait_accumulated_ms: u64,
}

impl ActiveTurn {
    pub(super) fn new(
        id: String,
        kind: TurnKind,
        session: &Session,
        dispatched: bool,
        cold_launching: bool,
    ) -> Self {
        Self {
            id,
            kind,
            dispatched,
            initializing: cold_launching.then(|| tokio::sync::watch::Sender::new(())),
            interrupting: false,
            interrupt_unconfirmed: false,
            queue_resumed_during_interrupt: false,
            model_label: engine::format_model_label(session),
            provider: session.provider,
            reset_context_on_finish: false,
            compact: (kind == TurnKind::Compact).then(|| CompactTurnState {
                pre_used: session.context_used,
                ..CompactTurnState::default()
            }),
            answering_question_id: None,
            answer: None,
            handoff: None,
            git_base_sha: None,
            started_at: Instant::now(),
            wait_started_at: None,
            wait_accumulated_ms: 0,
        }
    }

    pub(super) fn mark_wait_start(&mut self) {
        self.wait_started_at.get_or_insert_with(Instant::now);
    }

    pub(super) fn flush_wait(&mut self) {
        if let Some(started) = self.wait_started_at.take() {
            self.wait_accumulated_ms = self
                .wait_accumulated_ms
                .saturating_add(started.elapsed().as_millis() as u64);
        }
    }

    /// 结算本轮的 `(执行用时ms, 等待人工耗时ms)`，等待耗时不计入执行用时。
    pub(super) fn timing(&self) -> (u64, u64) {
        let extra_wait = self
            .wait_started_at
            .map_or(0, |started| started.elapsed().as_millis() as u64);
        let wait_ms = self.wait_accumulated_ms.saturating_add(extra_wait);
        let total_ms = self.started_at.elapsed().as_millis() as u64;
        (total_ms.saturating_sub(wait_ms), wait_ms)
    }
}

/// 手动/自动压缩轮次追踪：过滤仅反映「旧上下文 + 摘要输出」的膨胀上报，并在缺省边界时收尾补记。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CompactTurnState {
    pub pre_used: Option<u64>,
    pub pre_boundary_used: Option<u64>,
    pub measured_post: bool,
    pub boundary_emitted: bool,
}

impl CompactTurnState {
    /// 校验压缩轮次内的上下文更新：过滤掉 ≥ 压缩前水位的摘要调用膨胀值；
    /// 若压缩前水位未知，边界到达前的上报记录到 `pre_boundary_used` 而不置 `measured_post = true`，
    /// 既防止摘要膨胀值固化，又兼容未发边界事件直接上报压缩后水位的驱动。
    pub(super) fn observe(
        &mut self,
        used: Option<u64>,
        reset: Option<ContextResetKind>,
    ) -> Option<u64> {
        if reset == Some(ContextResetKind::Compact) {
            if self.pre_used.is_none() {
                self.pre_used = self.pre_boundary_used;
            }
            self.boundary_emitted = true;
        }
        let u = used?;
        if !self.measured_post && self.pre_used.is_some_and(|pre| pre > 0 && u >= pre) {
            return None;
        }
        if !self.boundary_emitted && self.pre_used.is_none() {
            self.pre_boundary_used = Some(u);
            return Some(u);
        }
        self.measured_post = true;
        Some(u)
    }
}

pub(super) fn context_boundary(reset: ContextResetKind) -> Event {
    context_boundary_with_limit(reset, 0)
}

pub(super) fn context_boundary_with_limit(reset: ContextResetKind, limit: u64) -> Event {
    Event::ContextUpdated {
        used: 0,
        limit: limit.min(i64::MAX as u64),
        measured: Some(false),
        reset: Some(reset),
    }
}

/// 为下发给前端的会话快照填充权威推算的 `auto_compact_threshold`（纯运行态，不落盘）。
pub(super) fn apply_auto_compact_threshold(
    session: &mut Session,
    policies: &std::collections::BTreeMap<ProviderKind, String>,
) {
    let policy = policies.get(&session.provider).map(String::as_str);
    session.auto_compact_threshold =
        mesh_providers::auto_compact_threshold(session.provider, policy, session.context_limit);
}

/// 窗口规格、水位测量与边界各自独立；缺失水位时不产生数值采样。
pub(super) async fn on_context(
    engine: &Engine,
    live: &LiveSession,
    used: Option<u64>,
    limit: Option<u64>,
    reset: Option<ContextResetKind>,
) -> Result<(), SessionError> {
    // SQLite 仅支持有符号 i64；提前钳制外部上报值，防止触发编码错误并经 abort_pump 误杀健康驱动。
    let used = used.map(|u| u.min(i64::MAX as u64));
    let limit = limit.map(|l| l.min(i64::MAX as u64));
    let ((rev, session), effective_used) = {
        let mut state = live.inner.lock().await;
        // 普通回合发生自动压缩（含同长回合第二次及以上自动压缩）时重建高水位守卫，阻断旧高水位回弹。
        if reset == Some(ContextResetKind::Compact)
            && state
                .current_turn
                .as_ref()
                .is_some_and(|turn| turn.compact.as_ref().is_none_or(|c| c.measured_post))
        {
            let pre_used = state.session.context_used;
            if let Some(turn) = state.current_turn.as_mut() {
                turn.compact = Some(CompactTurnState {
                    pre_used,
                    pre_boundary_used: None,
                    measured_post: false,
                    boundary_emitted: true,
                });
            }
        }
        let manual_measured_post = state
            .current_turn
            .as_ref()
            .and_then(|turn| turn.compact.as_ref())
            .is_some_and(|c| c.measured_post);
        let effective_used = if let Some(compact) = state
            .current_turn
            .as_mut()
            .and_then(|turn| turn.compact.as_mut())
        {
            compact.observe(used, reset)
        } else {
            used
        };
        // 自动压缩事件无新水位采样时清零旧高水位，避免永久停留在压缩前超阈值数值；
        // 手动压缩已收到压缩后测量时保留该测量值。
        let next_used = if effective_used.is_some() {
            effective_used
        } else if reset == Some(ContextResetKind::Compact) && !manual_measured_post {
            None
        } else {
            state.session.context_used
        };
        let next_limit = limit
            .filter(|&n| n > 0)
            .unwrap_or(state.session.context_limit);
        if reset.is_none()
            && state.session.context_used == next_used
            && state.session.context_limit == next_limit
        {
            return Ok(());
        }
        state.session.context_used = next_used;
        state.session.context_limit = next_limit;
        state.session.updated_at = now_ms();
        (state.snapshot(), effective_used)
    };
    let event = (effective_used.is_some() || reset.is_some()).then_some(Event::ContextUpdated {
        used: effective_used.unwrap_or_default(),
        limit: session.context_limit,
        measured: Some(effective_used.is_some()),
        reset,
    });
    live.persist_snapshot(engine, rev, &session, event).await
}

/// 累计实际观测与明确的边界事件。重叠的首页、回放和重复调用均按严格递增的序号去重。
pub(super) fn extend_session_stats(stats: &mut SessionStats, events: &[EventEnvelope]) {
    let mut peak = stats.context_peak.unwrap_or_default();
    let mut compactions = stats.context_compactions.unwrap_or_default();
    let mut history = VecDeque::from(std::mem::take(&mut stats.context_history));
    for env in events {
        if env.seq <= stats.as_of_seq {
            continue;
        }
        stats.as_of_seq = env.seq;
        let (used, limit, measured, reset) = match &env.event {
            Event::TurnFinished { usage, .. } => {
                stats.turn_count = stats.turn_count.saturating_add(1);
                if let Some(usage) = usage {
                    stats.has_usage = true;
                    add_usage(&mut stats.total_usage, usage);
                }
                continue;
            }
            Event::AgentSwitched { .. } => (0, 0, Some(false), Some(ContextResetKind::Switch)),
            Event::ContextUpdated {
                used,
                limit,
                measured,
                reset,
            } if *measured != Some(false) || reset.is_some() => (*used, *limit, *measured, *reset),
            _ => continue,
        };
        if measured != Some(false) {
            peak = peak.max(used);
        }
        if reset == Some(ContextResetKind::Compact) {
            compactions = compactions.saturating_add(1);
        }
        push_sample(
            &mut history,
            ContextSample {
                seq: env.seq,
                ts: env.ts,
                used,
                limit,
                reset,
                measured,
            },
            peak,
        );
    }

    stats.context_history = history.into();
    stats.context_peak = Some(peak);
    stats.context_compactions = Some(compactions);
}

#[cfg(test)]
fn build_session_stats(events: &[EventEnvelope], page_last_seq: u64) -> SessionStats {
    let mut stats = SessionStats::default();
    extend_session_stats(&mut stats, events);
    stats.as_of_seq = stats.as_of_seq.max(page_last_seq);
    stats
}

fn add_usage(total: &mut TurnUsage, usage: &TurnUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    // 驱动上报矛盾统计（如 total_tokens < input_tokens）时按 input+output 下界校正，避免污染累计总数。
    let normalized_total = usage
        .total_tokens
        .max(usage.input_tokens.saturating_add(usage.output_tokens));
    total.total_tokens = total.total_tokens.saturating_add(normalized_total);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(usage.cache_read_tokens);
    total.cache_creation_tokens = total
        .cache_creation_tokens
        .saturating_add(usage.cache_creation_tokens);
}

/// 达到上限时优先淘汰最旧的普通采样点，保留压缩边界（`Compact`）与历史峰值点。
fn push_sample(history: &mut VecDeque<ContextSample>, point: ContextSample, peak: u64) {
    if let Some(prev) = history.back()
        && prev.reset.is_none()
        && point.reset.is_none()
        && prev.used == point.used
        && prev.limit == point.limit
    {
        return;
    }
    history.push_back(point);
    if history.len() > MAX_CONTEXT_SAMPLES {
        let drop_idx = history
            .iter()
            .position(|p| {
                p.reset != Some(ContextResetKind::Compact)
                    && !(p.measured != Some(false) && peak > 0 && p.used == peak)
            })
            .unwrap_or(0);
        let _ = history.remove(drop_idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::live::LiveState;

    fn compact_turn(id: &str, session: &Session) -> ActiveTurn {
        ActiveTurn::new(id.into(), TurnKind::Compact, session, false, false)
    }

    fn compact_state(state: &mut LiveState) -> &mut CompactTurnState {
        state
            .current_turn
            .as_mut()
            .and_then(|turn| turn.compact.as_mut())
            .expect("压缩追踪状态")
    }

    fn env(seq: u64, event: Event) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: 1_700_000_000_000 + (seq as i64) * 1000,
            session_id: Some("s1".into()),
            event,
        }
    }

    fn turn_done(seq: u64, input: u64, output: u64) -> EventEnvelope {
        env(
            seq,
            Event::TurnFinished {
                turn_id: format!("t{seq}"),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 100,
                wait_ms: 0,
                model: Some("gemini-2.5-pro".into()),
                provider: None,
                usage: Some(TurnUsage {
                    input_tokens: input,
                    output_tokens: output,
                    total_tokens: input + output,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    ..Default::default()
                }),
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
            },
        )
    }

    #[test]
    fn aggregates_full_turns_usage_and_compaction_cliffs() {
        let events = vec![
            env(
                2,
                Event::AgentSwitched {
                    to_provider: mesh_protocol::ProviderKind::Agy,
                    to_model: "gemini-2.5-pro".into(),
                    resumed: Some(false),
                },
            ),
            env(
                3,
                Event::ContextUpdated {
                    used: 120_000,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: None,
                },
            ),
            turn_done(4, 100_000, 2_000),
            env(
                5,
                Event::ContextUpdated {
                    used: 520_000,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: None,
                },
            ),
            env(
                6,
                Event::ContextUpdated {
                    used: 28_000,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: Some(ContextResetKind::Compact),
                },
            ),
            turn_done(7, 40_000, 3_000),
        ];

        let stats = build_session_stats(&events, 9);
        assert_eq!(stats.as_of_seq, 9);
        assert_eq!(stats.turn_count, 2);
        assert!(stats.has_usage);
        assert_eq!(stats.total_usage.input_tokens, 140_000);
        assert_eq!(stats.total_usage.output_tokens, 5_000);
        assert_eq!(stats.context_history.len(), 4);
        assert_eq!(
            stats.context_history[0].reset,
            Some(ContextResetKind::Switch)
        );
        assert_eq!(
            stats.context_history[3].reset,
            Some(ContextResetKind::Compact)
        );
        assert_eq!(stats.context_peak, Some(520_000));
        assert_eq!(stats.context_compactions, Some(1));
    }

    #[test]
    fn large_drops_without_confirmation_and_unmeasured_events_do_not_inflate_statistics() {
        let measured = |used| Event::ContextUpdated {
            used,
            limit: 1_000_000,
            measured: Some(true),
            reset: None,
        };
        let stats = build_session_stats(
            &[
                env(1, measured(70_000)),
                env(
                    2,
                    Event::ContextUpdated {
                        used: 663_046,
                        limit: 1_000_000,
                        measured: Some(false),
                        reset: None,
                    },
                ),
                env(3, context_boundary(ContextResetKind::Switch)),
                env(4, measured(40_000)),
                env(5, measured(10_000)),
            ],
            5,
        );
        assert_eq!(stats.context_peak, Some(70_000));
        assert_eq!(stats.context_compactions, Some(0));
        assert_eq!(
            stats
                .context_history
                .iter()
                .map(|p| p.seq)
                .collect::<Vec<_>>(),
            vec![1, 3, 4, 5]
        );
    }

    #[test]
    fn downsampling_always_preserves_compaction_peak_and_drop() {
        let mut events = Vec::new();
        for seq in 1..=260u64 {
            let used = if seq == 150 {
                520_000
            } else if seq == 151 {
                28_000
            } else {
                seq * 1_000
            };
            events.push(env(
                seq,
                Event::ContextUpdated {
                    used,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: (seq == 151).then_some(ContextResetKind::Compact),
                },
            ));
        }
        let stats = build_session_stats(&events, 260);
        assert!(stats.context_history.len() <= MAX_CONTEXT_SAMPLES);
        assert!(stats.context_history.iter().any(|p| p.used == 520_000));
        assert!(
            stats
                .context_history
                .iter()
                .any(|p| p.used == 28_000 && p.reset == Some(ContextResetKind::Compact))
        );
    }

    #[tokio::test]
    async fn compact_turn_state_filters_inflated_summary_usage_and_emits_fallback_boundary() {
        let make_live = |pre_used: Option<u64>| {
            LiveSession::new(mesh_protocol::Session {
                id: "s-compact".into(),
                title: "压缩测试".into(),
                provider: mesh_protocol::ProviderKind::Agy,
                model: "gemini-2.5-pro".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                agent_models: std::collections::BTreeMap::new(),
                cwd: Some("/tmp".into()),
                permission: mesh_protocol::PermissionMode::Auto,
                status: mesh_protocol::SessionStatus::Running,
                external_id: None,
                context_used: pre_used,
                context_limit: 1_048_576,
                auto_compact_threshold: None,
                parent_id: None,
                created_at: 1,
                updated_at: 1,
                last_user_message_at: 1,
                archived: false,
                pinned_at: None,
                unread: false,
                process_alive: true,
                pending_summary: None,
            })
        };

        // 1) 摘要调用消耗 516_730 >= 510_849 被过滤，收尾清零水位并补发压缩边界。
        let live1 = make_live(Some(510_849));
        let mut st1 = live1.inner.lock().await;
        st1.current_turn = Some(compact_turn("t1", &st1.session));
        assert_eq!(compact_state(&mut st1).observe(Some(516_730), None), None);
        let fin1 = st1.finish_turn_state(true, false).expect("压缩收尾");
        assert_eq!(fin1.session.context_used, None);
        assert!(fin1.emit_compact_boundary);
        drop(st1);

        // 2) 真正下降的压缩后水位（18_500 < 510_849）与显式压缩边界原样保留；
        //    后续同一长回合内水位继续增长超过压缩前高水位时不得被误冻丢弃。
        let live2 = make_live(Some(510_849));
        let mut st2 = live2.inner.lock().await;
        st2.current_turn = Some(compact_turn("t2", &st2.session));
        let post = compact_state(&mut st2).observe(Some(18_500), Some(ContextResetKind::Compact));
        assert_eq!(post, Some(18_500));
        let grown = compact_state(&mut st2).observe(Some(520_000), None);
        assert_eq!(grown, Some(520_000));
        st2.session.context_used = grown;
        let fin2 = st2.finish_turn_state(true, false).expect("压缩收尾");
        assert_eq!(fin2.session.context_used, Some(520_000));
        assert!(!fin2.emit_compact_boundary);
    }
}
