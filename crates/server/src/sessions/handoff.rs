//! 跨 Agent 切换与单 Agent 原生线程重置的增量交接摘要：
//! 依据 `AgentProfile.last_seq` 与 `ContextUpdated { reset: Switch }` 边界，
//! 仅在新切入或重置后的下一轮提取关键对话与工具结果，以尾部优先、有界 UTF-8 摘要注入驱动输入；
//! 交接游标仅在 `driver.send_turn()` 投递成功后才落盘推进，防止首轮失败或断流永久丢失上下文。

use mesh_protocol::{ContextResetKind, Event, EventEnvelope, ProviderKind};

use crate::sessions::continuity::{
    SUMMARY_EVENT_TYPES, SummaryRenderOptions, render_event_summary,
};
use crate::sessions::engine::Engine;
use crate::storage::AgentProfile;

const SCAN_PAGE_SIZE: u32 = 512;
const MAX_SCAN_PAGES: usize = 16;
const MAX_HANDOFF_BYTES: usize = 24 * 1024;
const MAX_TOOL_INPUT_BYTES: usize = 256;
const MAX_TOOL_OUTPUT_BYTES: usize = 1024;
const RESET_SCAN_PAGE_SIZE: u32 = 64;

enum HandoffMode {
    CrossAgentInitial,
    CrossAgentReturn,
    SingleAgentReset,
}

/// 跨 Agent 或重置交接延迟提交句柄：仅在 `driver.send_turn()` 返回 `Ok(())` 后推进 `last_seq`。
pub(super) struct HandoffCommit {
    session_id: String,
    provider: ProviderKind,
    commit_seq: u64,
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
            self.commit_seq,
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

/// 准备跨 Agent 或单 Agent 原生线程重置的交接摘要段落与待提交游标，绝不在 `send_turn` 成功前推进 `last_seq`。
/// - 存在未提交的跨 Agent 切入边界：扫描 `(after_seq, upper_seq)`（与断流续聊共存时截断至 `switch_seq`）；
/// - 尚未建立原生线程且切换后首轮断流：重新提取切换前摘要以与断流尾部组合交付；
/// - 单 Agent 发生 `SessionReset`（`after_seq` 之后存在未消费的 `ContextUpdated { reset: Switch }`，即便新驱动已随即分配新 `ExternalId`）：按尾部优先补入此前有界历史。
pub(super) async fn prepare_cross_agent_handoff(
    engine: &Engine,
    session_id: &str,
    provider: ProviderKind,
    before_seq: u64,
    has_native_thread: bool,
    switch_boundary: Option<(u64, ProviderKind)>,
    disconnected_start_seq: Option<u64>,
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

    // 只要 `after_seq` 之后存在尚未消费的原生线程重置边界，即便新驱动在 `warm_up()` 阶段已紧接着分配了新 `ExternalId`
    // （`has_native_thread == true`），首次投递也必须执行历史交接，防止丢上下文。
    let reset_seq = latest_session_reset_seq(engine, session_id, after_seq).await;

    let mut mode: Option<HandoffMode> = None;
    let mut commit_seq: Option<u64> = None;
    let mut delta_start = after_seq;
    let mut delta_end = before_seq;

    if before_seq > after_seq.saturating_add(1) {
        let start_seq = after_seq.saturating_add(1);
        let end_seq = before_seq.saturating_sub(1);
        let switches = match engine
            .store
            .list_session_events_range_by_types_desc(
                session_id,
                Some(start_seq),
                Some(end_seq),
                &["agent_switched"],
                1,
            )
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(session_id, "扫描 Agent 切换边界失败，跳过交接摘要: {err}");
                return (None, None);
            }
        };
        if let Some(switch_env) = switches.first().filter(|env| {
            matches!(
                env.event,
                Event::AgentSwitched { to_provider, .. } if to_provider == provider
            )
        }) {
            // 若切入当前 Agent 后又发生了原生线程重置（例如驱动直接替换了旧 `ExternalId`），旧线程历史已失，需从头补全。
            if reset_seq.is_some_and(|rseq| rseq > switch_env.seq) {
                delta_start = 0;
            }
            mode = Some(if delta_start == 0 {
                HandoffMode::CrossAgentInitial
            } else {
                HandoffMode::CrossAgentReturn
            });
            commit_seq = Some(reset_seq.map_or(before_seq, |seq| before_seq.max(seq)));
            if let Some((switch_seq, to_provider)) = switch_boundary
                && to_provider == provider
                && switch_seq < before_seq
            {
                delta_end = switch_seq;
            }
        }
    }

    if mode.is_none()
        && let Some((switch_seq, to_provider)) = switch_boundary
        && !has_native_thread
        && to_provider == provider
        && switch_seq > 1
    {
        mode = Some(HandoffMode::CrossAgentInitial);
        delta_start = 0;
        delta_end = switch_seq;
    }

    if mode.is_none()
        && let Some(rseq) = reset_seq
    {
        mode = Some(HandoffMode::SingleAgentReset);
        delta_start = 0;
        delta_end = disconnected_start_seq.map_or(before_seq, |start| before_seq.min(start));
        commit_seq = Some(before_seq.max(rseq));
    }

    let Some(mode) = mode else {
        return (None, None);
    };
    let commit = commit_seq.map(|seq| HandoffCommit {
        session_id: session_id.to_owned(),
        provider,
        commit_seq: seq,
    });
    if delta_end <= delta_start.saturating_add(1) {
        return (None, commit);
    }

    let mut delta: Vec<EventEnvelope> = Vec::new();
    let min_seq = delta_start.saturating_add(1);
    let mut upper_seq = delta_end.saturating_sub(1);
    let mut approx_bytes = 0usize;
    let mut saw_user = false;
    for _ in 0..MAX_SCAN_PAGES {
        if upper_seq < min_seq {
            break;
        }
        let page = match engine
            .store
            .list_session_events_range_by_types_desc(
                session_id,
                Some(min_seq),
                Some(upper_seq),
                SUMMARY_EVENT_TYPES,
                SCAN_PAGE_SIZE,
            )
            .await
        {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(session_id, "读取交接增量历史失败，跳过交接摘要: {err}");
                return (None, commit);
            }
        };
        if page.is_empty() {
            break;
        }
        let count = page.len();
        let next_upper = page.last().map(|env| env.seq);
        for env in page {
            match &env.event {
                Event::TextDelta { text } => approx_bytes = approx_bytes.saturating_add(text.len()),
                Event::UserMessage { text, images } | Event::UserSteered { text, images, .. } => {
                    saw_user = true;
                    approx_bytes = approx_bytes.saturating_add(text.len() + images.len() * 24 + 16);
                }
                Event::ToolStarted {
                    name,
                    input_summary,
                    ..
                } => {
                    approx_bytes = approx_bytes.saturating_add(
                        name.len() + input_summary.len().min(MAX_TOOL_INPUT_BYTES) + 16,
                    );
                }
                Event::ToolFinished { output_summary, .. } => {
                    approx_bytes = approx_bytes
                        .saturating_add(output_summary.len().min(MAX_TOOL_OUTPUT_BYTES) + 24);
                }
                _ => {}
            }
            delta.push(env);
        }
        // 按字节预算回扫而非固定 512 条事件：确保 512 条短 text_delta 不会挤掉前序关键轮次。
        if count < SCAN_PAGE_SIZE as usize || (saw_user && approx_bytes >= MAX_HANDOFF_BYTES * 2) {
            break;
        }
        match next_upper {
            Some(seq) if seq > min_seq => upper_seq = seq - 1,
            _ => break,
        }
    }
    delta.reverse();
    let refs: Vec<&EventEnvelope> = delta.iter().collect();
    let body = render_handoff_delta(&refs);
    if body.is_empty() {
        return (None, commit);
    }

    let header = match mode {
        HandoffMode::CrossAgentInitial => {
            "[本会话已切换至当前 Agent，以下为此前已完成的关键对话与工具结果摘要；已完成操作请勿重复执行]"
        }
        HandoffMode::CrossAgentReturn => {
            "[本会话已切回当前 Agent，以下为上次离开期间其他 Agent 产生的新增对话与工具结果摘要；已完成操作请勿重复执行]"
        }
        HandoffMode::SingleAgentReset => {
            "[本会话底层原生线程已重置，以下为此前已完成的关键对话与工具结果摘要；已完成操作请勿重复执行]"
        }
    };
    (Some(format!("{header}\n{body}")), commit)
}

/// 分页倒序查询在 `after_seq` 之后由 `SessionReset` 写入的最新 `ContextUpdated { reset: Switch }` 序号，
/// 避免大量常规水位上报把重置边界挤出固定小窗口。
async fn latest_session_reset_seq(
    engine: &Engine,
    session_id: &str,
    after_seq: u64,
) -> Option<u64> {
    let min_seq = after_seq.saturating_add(1);
    let mut upper_seq: Option<u64> = None;
    for _ in 0..MAX_SCAN_PAGES {
        if upper_seq.is_some_and(|u| u < min_seq) {
            break;
        }
        let rows = match engine
            .store
            .list_session_events_range_by_types_desc(
                session_id,
                Some(min_seq),
                upper_seq,
                &["context_updated"],
                RESET_SCAN_PAGE_SIZE,
            )
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(session_id, "扫描原生线程重置边界失败: {err}");
                return None;
            }
        };
        if rows.is_empty() {
            break;
        }
        let count = rows.len();
        let next_upper = rows.last().map(|env| env.seq);
        if let Some(found) = rows.into_iter().find_map(|env| match env.event {
            Event::ContextUpdated {
                reset: Some(ContextResetKind::Switch),
                ..
            } => Some(env.seq),
            _ => None,
        }) {
            return Some(found);
        }
        if count < RESET_SCAN_PAGE_SIZE as usize {
            break;
        }
        match next_upper {
            Some(seq) if seq > min_seq => upper_seq = Some(seq - 1),
            _ => break,
        }
    }
    None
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

/// 将交接增量事件区间渲染为尾部优先的有界 UTF-8 简洁摘要（复用 `continuity::render_event_summary`）。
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
