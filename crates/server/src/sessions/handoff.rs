//! 跨 Agent 切换增量交接摘要：
//! 依据 `AgentProfile.last_seq`，仅在新切入 Agent 发起下一轮时提取该 Agent 上次离开后
//! 产生的关键对话与工具结果，以有界 UTF-8 摘要注入驱动输入，绝不修改落盘的用户原文；
//! 交接游标仅在 `driver.send_turn()` 投递成功后才落盘推进，防止首轮失败或断流永久丢失上下文。

use mesh_protocol::{Event, EventEnvelope, ProviderKind};

use crate::sessions::continuity::{SummaryRenderOptions, render_event_summary};
use crate::sessions::engine::Engine;
use crate::storage::AgentProfile;

const MAX_SWITCH_SCAN: u32 = 64;
const MAX_SCAN_EVENTS: u32 = 512;
const MAX_HANDOFF_BYTES: usize = 24 * 1024;
const MAX_TOOL_INPUT_BYTES: usize = 256;
const MAX_TOOL_OUTPUT_BYTES: usize = 1024;

/// 跨 Agent 交接延迟提交句柄：仅在 `driver.send_turn()` 返回 `Ok(())` 后推进 `last_seq`。
pub(super) struct HandoffCommit {
    session_id: String,
    provider: ProviderKind,
    before_seq: u64,
}

impl HandoffCommit {
    pub(super) async fn commit(self, engine: &Engine) {
        let mut profiles = match engine.store.get_agent_profiles(&self.session_id).await {
            Ok(profiles) => profiles,
            Err(err) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    "读取 Agent 档案失败，未能推进交接游标: {err}"
                );
                return;
            }
        };
        if let Err(err) = advance_profile_last_seq(
            engine,
            &self.session_id,
            self.provider,
            &mut profiles,
            self.before_seq,
        )
        .await
        {
            tracing::warn!(
                session_id = %self.session_id,
                "更新 Agent 交接游标失败: {err}"
            );
        }
    }
}

/// 准备跨 Agent 交接摘要段落与待提交游标，绝不在 `send_turn` 成功前提前推进 `last_seq`。
/// - 若存在未提交的切入边界：扫描 `(after_seq, upper_seq)`（与断流续聊共存时截断至 `switch_seq`，避免重复）并返回提交句柄；
/// - 若尚未建立原生线程（`!has_native_thread`）且切换后首轮断流（`switch_boundary` 指向当前 `provider`），
///   即便此前 `send_turn` 已推进过 `last_seq`，仍重新提取切换前摘要以与断流尾部组合交付。
pub(super) async fn prepare_cross_agent_handoff(
    engine: &Engine,
    session_id: &str,
    provider: ProviderKind,
    before_seq: u64,
    has_native_thread: bool,
    switch_boundary: Option<(u64, ProviderKind)>,
) -> (Option<String>, Option<HandoffCommit>) {
    let profiles = match engine.store.get_agent_profiles(session_id).await {
        Ok(profiles) => profiles,
        Err(err) => {
            tracing::warn!(session_id, "读取 Agent 档案失败，跳过交接摘要: {err}");
            return (None, None);
        }
    };
    let after_seq = profiles
        .iter()
        .find(|p| p.provider == provider)
        .map_or(0, |p| p.last_seq);

    let mut pending_commit = false;
    let mut delta_start = after_seq;
    let mut delta_end = before_seq;

    if before_seq > after_seq.saturating_add(1) {
        let start_seq = after_seq.saturating_add(1);
        let end_seq = before_seq.saturating_sub(1);
        let switches = match engine
            .store
            .list_session_events_range_by_types(
                session_id,
                Some(start_seq),
                Some(end_seq),
                &["agent_switched"],
                MAX_SWITCH_SCAN,
            )
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(session_id, "扫描 Agent 切换边界失败，跳过交接摘要: {err}");
                return (None, None);
            }
        };
        let switched_to_me = switches.iter().rev().any(|env| {
            matches!(
                env.event,
                Event::AgentSwitched { to_provider, .. } if to_provider == provider
            )
        });
        if switched_to_me {
            pending_commit = true;
            if let Some((switch_seq, to_provider)) = switch_boundary
                && to_provider == provider
                && switch_seq < before_seq
            {
                delta_end = switch_seq;
            }
        }
    }

    if !pending_commit {
        let Some((switch_seq, to_provider)) = switch_boundary else {
            return (None, None);
        };
        if has_native_thread || to_provider != provider || switch_seq <= 1 {
            return (None, None);
        }
        delta_start = 0;
        delta_end = switch_seq;
    }

    let commit = pending_commit.then(|| HandoffCommit {
        session_id: session_id.to_owned(),
        provider,
        before_seq,
    });
    if delta_end <= delta_start.saturating_add(1) {
        return (None, commit);
    }

    let recent = match engine
        .store
        .list_session_events_before(session_id, Some(delta_end), MAX_SCAN_EVENTS)
        .await
    {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!(session_id, "读取跨 Agent 增量历史失败，跳过交接摘要: {err}");
            return (None, commit);
        }
    };
    let delta: Vec<&EventEnvelope> = recent
        .iter()
        .filter(|env| env.seq > delta_start && env.seq < delta_end)
        .collect();
    let body = render_handoff_delta(&delta);
    if body.is_empty() {
        return (None, commit);
    }

    let header = if delta_start == 0 {
        "[本会话已切换至当前 Agent，以下为此前已完成的关键对话与工具结果摘要；已完成操作请勿重复执行]"
    } else {
        "[本会话已切回当前 Agent，以下为上次离开期间其他 Agent 产生的新增对话与工具结果摘要；已完成操作请勿重复执行]"
    };
    (Some(format!("{header}\n{body}")), commit)
}

async fn advance_profile_last_seq(
    engine: &Engine,
    session_id: &str,
    provider: ProviderKind,
    profiles: &mut Vec<AgentProfile>,
    last_seq: u64,
) -> Result<(), crate::storage::StoreError> {
    if let Some(existing) = profiles.iter_mut().find(|p| p.provider == provider) {
        existing.last_seq = existing.last_seq.max(last_seq);
    } else if let Some(session) = engine.store.get_session(session_id).await? {
        profiles.push(AgentProfile {
            provider,
            model: session.model,
            effort: session.effort,
            fast: session.fast,
            thinking: session.thinking,
            context_tier: session.context_tier,
            external_id: session.external_id,
            last_seq,
        });
    } else {
        return Ok(());
    }
    engine.store.save_agent_profiles(session_id, profiles).await
}

/// 将跨 Agent 增量事件区间渲染为有界 UTF-8 简洁摘要（复用 `continuity::render_event_summary`）。
pub(super) fn render_handoff_delta(events: &[&EventEnvelope]) -> String {
    render_event_summary(
        events.iter().copied(),
        SummaryRenderOptions {
            max_bytes: MAX_HANDOFF_BYTES,
            max_tool_input_bytes: MAX_TOOL_INPUT_BYTES,
            max_tool_output_bytes: MAX_TOOL_OUTPUT_BYTES,
            reply_label: "[助手回复]",
            user_label: "[用户消息]",
            tool_call_label: "[调用工具]",
            tool_result_label: "[工具结果",
            trim_user_text: true,
        },
    )
}
