//! 跨 Agent 切换增量交接摘要：
//! 依据 `AgentProfile.last_seq`，仅在新切入 Agent 发起下一轮时提取该 Agent 上次离开后
//! 产生的关键对话与工具结果，以有界 UTF-8 摘要注入驱动输入，绝不修改落盘的用户原文；
//! 注入后立即推进该 Agent 的 `last_seq`，杜绝后续轮次重复注入。

use mesh_protocol::{Event, EventEnvelope, ProviderKind, StreamChannel, TurnKind};

use crate::sessions::continuity::{latest_label, truncate_to_chars, truncate_utf8};
use crate::sessions::engine::Engine;
use crate::storage::AgentProfile;

const MAX_SWITCH_SCAN: u32 = 64;
const MAX_SCAN_EVENTS: u32 = 512;
const MAX_HANDOFF_BYTES: usize = 24 * 1024;
const MAX_TOOL_INPUT_BYTES: usize = 256;
const MAX_TOOL_OUTPUT_BYTES: usize = 1024;

fn push_bounded(buf: &mut String, line: &str) {
    let remaining = MAX_HANDOFF_BYTES.saturating_sub(buf.len());
    if remaining == 0 {
        return;
    }
    if !buf.is_empty() && remaining > 1 {
        buf.push('\n');
    }
    let remaining = MAX_HANDOFF_BYTES.saturating_sub(buf.len());
    if remaining > 0 {
        buf.push_str(truncate_utf8(line, remaining));
    }
}

/// 在本轮 `before_seq` 前若存在针对当前 `provider` 的跨 Agent 切换且尚未交接，
/// 拼装 `(last_seq, before_seq)` 增量摘要注入给驱动并推进 `last_seq`。
pub(super) async fn inject_cross_agent_handoff(
    engine: &Engine,
    session_id: &str,
    provider: ProviderKind,
    before_seq: u64,
    kind: TurnKind,
    latest_text: &str,
) -> String {
    let mut profiles = match engine.store.get_agent_profiles(session_id).await {
        Ok(profiles) => profiles,
        Err(err) => {
            tracing::warn!(session_id, "读取 Agent 档案失败，跳过交接摘要: {err}");
            return latest_text.to_owned();
        }
    };
    let after_seq = profiles
        .iter()
        .find(|p| p.provider == provider)
        .map_or(0, |p| p.last_seq);
    if before_seq <= after_seq.saturating_add(1) {
        return latest_text.to_owned();
    }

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
            return latest_text.to_owned();
        }
    };
    let switched_to_me = switches.iter().rev().any(|env| {
        matches!(
            env.event,
            Event::AgentSwitched { to_provider, .. } if to_provider == provider
        )
    });
    if !switched_to_me {
        return latest_text.to_owned();
    }

    let recent = match engine
        .store
        .list_session_events_before(session_id, Some(before_seq), MAX_SCAN_EVENTS)
        .await
    {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!(session_id, "读取跨 Agent 增量历史失败，跳过交接摘要: {err}");
            return latest_text.to_owned();
        }
    };
    let delta: Vec<&EventEnvelope> = recent
        .iter()
        .filter(|env| env.seq > after_seq && env.seq < before_seq)
        .collect();
    let body = render_handoff_delta(&delta);

    // 无论增量是否为空都推进当前 Agent 的 last_seq，避免后续轮次重复扫描或重复注入。
    if let Err(err) =
        advance_profile_last_seq(engine, session_id, provider, &mut profiles, before_seq).await
    {
        tracing::warn!(session_id, "更新 Agent 交接游标失败: {err}");
    }
    if body.is_empty() {
        return latest_text.to_owned();
    }

    let header = if after_seq == 0 {
        "[本会话已切换至当前 Agent，以下为此前已完成的关键对话与工具结果摘要；已完成操作请勿重复执行]"
    } else {
        "[本会话已切回当前 Agent，以下为上次离开期间其他 Agent 产生的新增对话与工具结果摘要；已完成操作请勿重复执行]"
    };
    format!("{header}\n{body}\n\n{}\n{latest_text}", latest_label(kind))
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

/// 将跨 Agent 增量事件区间渲染为有界 UTF-8 简洁摘要（正确处理 `StreamRollback` 草稿撤回）。
pub(super) fn render_handoff_delta(events: &[&EventEnvelope]) -> String {
    let mut body = String::new();
    let mut reply = String::new();
    let mut reply_chars = 0usize;
    let flush_reply = |body: &mut String, reply: &mut String, reply_chars: &mut usize| {
        let trimmed = reply.trim();
        if !trimmed.is_empty() {
            push_bounded(body, &format!("[助手回复]\n{trimmed}"));
        }
        reply.clear();
        *reply_chars = 0;
    };

    for env in events {
        match &env.event {
            Event::TextDelta { text } => {
                reply_chars = reply_chars.saturating_add(text.chars().count());
                if reply.len() < MAX_HANDOFF_BYTES / 2 {
                    let room = (MAX_HANDOFF_BYTES / 2).saturating_sub(reply.len());
                    reply.push_str(truncate_utf8(text, room));
                }
            }
            Event::StreamRollback {
                channel: StreamChannel::Text,
                chars,
            } => {
                let drop_chars = usize::try_from(*chars).unwrap_or(usize::MAX);
                reply_chars = reply_chars.saturating_sub(drop_chars);
                truncate_to_chars(&mut reply, reply_chars);
            }
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                flush_reply(&mut body, &mut reply, &mut reply_chars);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    push_bounded(&mut body, &format!("[用户消息]\n{trimmed}"));
                }
            }
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_reply(&mut body, &mut reply, &mut reply_chars);
                push_bounded(
                    &mut body,
                    &format!(
                        "[调用工具] {name}: {}",
                        truncate_utf8(input_summary.trim(), MAX_TOOL_INPUT_BYTES)
                    ),
                );
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_reply(&mut body, &mut reply, &mut reply_chars);
                let status = if *ok { "成功" } else { "失败" };
                let out = truncate_utf8(output_summary.trim(), MAX_TOOL_OUTPUT_BYTES);
                if !out.is_empty() {
                    push_bounded(&mut body, &format!("[工具结果({status})]\n{out}"));
                }
            }
            _ => {}
        }
    }
    flush_reply(&mut body, &mut reply, &mut reply_chars);
    body
}
