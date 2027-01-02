//! Claude Code 正文文本块去重与步级/轮级发射状态管理。

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::claude::stream::ActiveStream;
use crate::traits::DriverEvent;

/// 对齐 `assistant` 文本块的结果：待补发增量文本、本次新增确认的流式字符数与完全替换前需回滚的流式草稿字符数。
#[derive(Default)]
pub(super) struct TextDiffOutcome {
    pub delta: Option<String>,
    pub newly_confirmed_chars: usize,
    pub rollback_chars: usize,
}

#[derive(Clone, Default)]
struct TextBlock {
    block_index: Option<usize>,
    text: String,
    confirmed: usize,
    from_stream: bool,
}

impl TextBlock {
    fn pending_chars(&self) -> usize {
        self.text[self.confirmed..].chars().count()
    }
}

/// 按 `(message_id, block_index)` 追踪已发射文本块：区分步级与轮级发射态，防多步工具轮正文重复或丢失。
#[derive(Default)]
pub(super) struct TextOutput {
    current: Option<String>,
    seen_ids: HashSet<String>,
    /// 经 `begin(None)` 后临时放行的已见 `message_id`；若仅回放空 diff 则不置位 `step_emitted`（V50-080）。
    reopened_seen_id: Option<String>,
    messages: HashMap<String, Vec<TextBlock>>,
    unnamed_blocks: Vec<TextBlock>,
    step_emitted: bool,
    turn_emitted: bool,
    has_prior_committed_step: bool,
    last_committed_text: Option<String>,
}

impl TextOutput {
    fn current_committed_text(&self) -> Option<String> {
        let blocks = match self.current.as_deref() {
            Some(id) => self.messages.get(id).map(Vec::as_slice),
            None => Some(self.unnamed_blocks.as_slice()),
        }?;
        let text: String = blocks.iter().map(|b| &b.text[..b.confirmed]).collect();
        (!text.is_empty()).then_some(text)
    }

    pub(super) fn has_emitted(&self) -> bool {
        self.turn_emitted
    }

    pub(super) fn begin(&mut self, id: Option<&str>) {
        if let Some(committed) = self.current_committed_text() {
            self.last_committed_text = Some(committed);
            self.has_prior_committed_step = true;
        }
        if let Some(id) = id {
            self.seen_ids.insert(id.to_owned());
        }
        self.current = id.map(str::to_owned);
        self.reopened_seen_id = None;
        self.unnamed_blocks.clear();
        self.step_emitted = false;
    }

    /// 有些流缺少 `message_start.id`，允许后续块补全；已被新消息替代的旧消息不可重新占用当前步骤。
    /// `tool_result` 调用 `begin(None)` 后允许同 ID 续写，仅在产生新文本时才推进 `step_emitted`（V50-080）。
    pub(super) fn observe_snapshot(&mut self, id: Option<&str>) -> bool {
        let Some(id) = id else {
            return true;
        };
        if self.current.is_some()
            && self.current.as_deref() != Some(id)
            && self.seen_ids.contains(id)
        {
            return false;
        }
        let was_none_and_seen = self.current.is_none() && self.seen_ids.contains(id);
        self.seen_ids.insert(id.to_owned());
        if self.current.is_none() {
            self.current = Some(id.to_owned());
            self.reopened_seen_id = was_none_and_seen.then(|| id.to_owned());
            if !self.unnamed_blocks.is_empty() {
                let migrated = std::mem::take(&mut self.unnamed_blocks);
                self.messages
                    .entry(id.to_owned())
                    .or_default()
                    .extend(migrated);
            }
        }
        true
    }

    fn blocks_mut(&mut self, id: Option<&str>) -> &mut Vec<TextBlock> {
        if let Some(id) = id {
            self.seen_ids.insert(id.to_owned());
            self.current = Some(id.to_owned());
            self.messages.entry(id.to_owned()).or_default()
        } else if let Some(ref cur) = self.current {
            self.messages.entry(cur.clone()).or_default()
        } else {
            &mut self.unnamed_blocks
        }
    }

    /// 按 `(message_id, block_index)` 记录流式增量文本（热路径零 key 克隆查找）。
    pub(super) fn record_delta(&mut self, block_index: usize, delta: &str) {
        if let Some(cur) = self.current.as_deref() {
            if let Some(blocks) = self.messages.get_mut(cur) {
                push_stream_delta(blocks, block_index, delta);
            } else {
                self.messages.insert(
                    cur.to_owned(),
                    vec![TextBlock {
                        block_index: Some(block_index),
                        text: delta.to_owned(),
                        confirmed: 0,
                        from_stream: true,
                    }],
                );
            }
        } else {
            push_stream_delta(&mut self.unnamed_blocks, block_index, delta);
        }
        self.step_emitted = true;
        self.turn_emitted = true;
    }

    /// 对齐 `assistant` 消息中的文本块集合（兼容累积数组与单块分帧上报），返回需补发的新增增量文本与新增确认的流式字符数。
    pub(super) fn diff_content_blocks(
        &mut self,
        id: Option<&str>,
        content: &[Value],
    ) -> TextDiffOutcome {
        let incoming: Vec<(usize, Option<usize>, &str)> = content
            .iter()
            .enumerate()
            .filter(|(_, b)| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|(pos, b)| {
                let text = b
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let explicit = b.get("index").and_then(Value::as_u64).map(|i| i as usize);
                Some((pos, explicit, text))
            })
            .collect();
        if incoming.is_empty() {
            return TextDiffOutcome::default();
        }
        let is_single_frame = content.len() == 1 && incoming.len() == 1;
        let is_reopened_id = id.is_some() && self.reopened_seen_id.as_deref() == id;
        let blocks = self.blocks_mut(id);
        let mut delta_out = String::new();
        let mut newly_confirmed_chars = 0usize;
        let mut rollback_chars = 0usize;
        let mut used_slots = HashSet::new();

        for (pos, explicit_idx, snap) in incoming {
            let target_idx = explicit_idx.unwrap_or(pos);
            let matched_pos = if let Some(idx) = explicit_idx {
                blocks
                    .iter()
                    .position(|b| b.block_index == Some(idx))
                    .filter(|p| !used_slots.contains(p))
            } else if !is_single_frame {
                // 缺显式 index 时先按文本前缀匹配未占用块，避免前导 thinking 占去 pos=0 导致错位重复（V50-983）。
                find_single_frame_target_unused(blocks, snap, &used_slots).or_else(|| {
                    blocks
                        .iter()
                        .position(|b| b.block_index == Some(pos))
                        .filter(|p| !used_slots.contains(p))
                })
            } else {
                find_single_frame_target_unused(blocks, snap, &used_slots)
                    .or_else(|| find_unconfirmed_stream_unused(blocks, &used_slots))
            };

            if let Some(b_pos) = matched_pos {
                used_slots.insert(b_pos);
                let blk = &mut blocks[b_pos];
                let prev_confirmed = blk.confirmed;
                if snap == blk.text || blk.text.starts_with(snap) {
                    blk.confirmed = blk.confirmed.max(snap.len());
                    if blk.from_stream && blk.confirmed > prev_confirmed {
                        newly_confirmed_chars = newly_confirmed_chars.saturating_add(
                            blk.text[prev_confirmed..blk.confirmed].chars().count(),
                        );
                    }
                } else if let Some(tail) = snap.strip_prefix(&blk.text) {
                    if blk.from_stream && prev_confirmed < blk.text.len() {
                        newly_confirmed_chars = newly_confirmed_chars
                            .saturating_add(blk.text[prev_confirmed..].chars().count());
                    }
                    delta_out.push_str(tail);
                    blk.text.push_str(tail);
                    blk.confirmed = blk.text.len();
                } else if !blk.from_stream && is_single_frame {
                    blocks.push(TextBlock {
                        block_index: None,
                        text: snap.to_owned(),
                        confirmed: snap.len(),
                        from_stream: false,
                    });
                    delta_out.push_str(snap);
                } else {
                    // 已确认部分不可回滚。仅用同一前缀之后的新尾部替换草稿。
                    let Some(tail) = snap.strip_prefix(&blk.text[..prev_confirmed]) else {
                        continue;
                    };
                    if blk.from_stream && prev_confirmed < blk.text.len() {
                        let replaced = blk.text[prev_confirmed..].chars().count();
                        newly_confirmed_chars = newly_confirmed_chars.saturating_add(replaced);
                        // 快照完全替换流式草稿时须先回滚旧草稿，避免正文拼接重复（V50-372）。
                        rollback_chars = rollback_chars.saturating_add(replaced);
                    }
                    delta_out.push_str(tail);
                    blk.text = snap.to_owned();
                    blk.confirmed = blk.text.len();
                }
            } else {
                blocks.push(TextBlock {
                    block_index: if is_single_frame && explicit_idx.is_none() {
                        None
                    } else {
                        Some(target_idx)
                    },
                    text: snap.to_owned(),
                    confirmed: snap.len(),
                    from_stream: false,
                });
                delta_out.push_str(snap);
            }
        }

        if is_reopened_id && delta_out.is_empty() && newly_confirmed_chars == 0 {
            let committed: String = blocks.iter().map(|b| &b.text[..b.confirmed]).collect();
            if !committed.is_empty() {
                self.last_committed_text = Some(committed);
            }
            // `begin(None)` 后收到旧 ID 的纯重复快照：保持步态未发射，避免吞掉 result 兜底正文。
            self.current = None;
            self.reopened_seen_id = None;
            return TextDiffOutcome::default();
        }
        self.reopened_seen_id = None;
        self.step_emitted = true;
        self.turn_emitted = true;
        TextDiffOutcome {
            delta: (!delta_out.is_empty()).then_some(delta_out),
            newly_confirmed_chars,
            rollback_chars,
        }
    }

    /// 按字符顺序推进当前消息中 `from_stream` 文本块的已确认水位。
    pub(super) fn advance_confirmed_chars(&mut self, id: Option<&str>, mut chars: usize) {
        if chars == 0 {
            return;
        }
        let target_id = id.or(self.current.as_deref());
        let blocks = match target_id {
            Some(key) => self.messages.get_mut(key),
            None => Some(&mut self.unnamed_blocks),
        };
        let Some(blocks) = blocks else {
            return;
        };
        for blk in blocks.iter_mut() {
            if chars == 0 {
                break;
            }
            if !blk.from_stream || blk.confirmed >= blk.text.len() {
                continue;
            }
            let pending = &blk.text[blk.confirmed..];
            let pending_count = pending.chars().count();
            if pending_count <= chars {
                blk.confirmed = blk.text.len();
                chars -= pending_count;
            } else if let Some((offset, _)) = pending.char_indices().nth(chars) {
                blk.confirmed += offset;
                chars = 0;
            }
        }
    }

    pub(super) fn confirm_all_current(&mut self) {
        let blocks = if let Some(cur) = self.current.as_deref() {
            self.messages.get_mut(cur)
        } else {
            Some(&mut self.unnamed_blocks)
        };
        if let Some(blocks) = blocks {
            for b in blocks.iter_mut() {
                b.confirmed = b.text.len();
            }
        }
    }

    /// 判定 `result` 兜底正文是否应发射：当前步已发则跳过；多步工具轮仅当与最近已确认步正文不同时补发。
    pub(super) fn should_emit_result_fallback(&self, body: &str) -> bool {
        if self.step_emitted {
            return false;
        }
        if !self.turn_emitted {
            return true;
        }
        let current = self.current_committed_text();
        let last = current.as_deref().or(self.last_committed_text.as_deref());
        last.map(str::trim) != Some(body.trim())
    }

    pub(super) fn pending_text_chars(&self, step_id: Option<&str>) -> usize {
        let target_id = step_id.or(self.current.as_deref());
        match target_id {
            Some(id) => self
                .messages
                .get(id)
                .map(|bs| bs.iter().map(TextBlock::pending_chars).sum())
                .unwrap_or(0),
            None => self
                .unnamed_blocks
                .iter()
                .map(TextBlock::pending_chars)
                .sum(),
        }
    }

    pub(super) fn rollback(&mut self, step: &ActiveStream) -> Vec<DriverEvent> {
        if self.current.is_some() && step.id.is_some() && self.current != step.id {
            return Vec::new();
        }
        let target_id = step.id.clone().or_else(|| self.current.clone());
        if let Some(id) = target_id {
            if let Some(blocks) = self.messages.get_mut(&id) {
                for b in blocks.iter_mut() {
                    b.text.truncate(b.confirmed);
                }
                blocks.retain(|b| !b.text.is_empty());
                if blocks.is_empty() {
                    self.messages.remove(&id);
                    if self.current.as_deref() == Some(id.as_str()) {
                        self.step_emitted = false;
                    }
                }
            }
        } else {
            for b in &mut self.unnamed_blocks {
                b.text.truncate(b.confirmed);
            }
            self.unnamed_blocks.retain(|b| !b.text.is_empty());
            if self.unnamed_blocks.is_empty() {
                self.step_emitted = false;
            }
        }
        self.turn_emitted = self.has_prior_committed_step
            || self.messages.values().any(|bs| !bs.is_empty())
            || !self.unnamed_blocks.is_empty();
        if !self.turn_emitted {
            self.last_committed_text = None;
        }
        step.rollback_events()
    }
}

fn push_stream_delta(blocks: &mut Vec<TextBlock>, block_index: usize, delta: &str) {
    if let Some(existing) = blocks
        .iter_mut()
        .find(|b| b.from_stream && b.block_index == Some(block_index))
    {
        existing.text.push_str(delta);
    } else {
        blocks.push(TextBlock {
            block_index: Some(block_index),
            text: delta.to_owned(),
            confirmed: 0,
            from_stream: true,
        });
    }
}

fn find_single_frame_target_unused(
    blocks: &[TextBlock],
    snap: &str,
    used: &HashSet<usize>,
) -> Option<usize> {
    if let Some(pos) = blocks.iter().enumerate().position(|(i, b)| {
        !used.contains(&i)
            && b.from_stream
            && b.confirmed < b.text.len()
            && (snap.starts_with(&b.text) || b.text.starts_with(snap))
    }) {
        return Some(pos);
    }
    if let Some(pos) = blocks.iter().enumerate().position(|(i, b)| {
        !used.contains(&i)
            && b.from_stream
            && (b.text == snap || (snap.len() <= b.confirmed && b.text.starts_with(snap)))
    }) {
        return Some(pos);
    }
    blocks.len().checked_sub(1).filter(|&last| {
        !used.contains(&last) && !blocks[last].from_stream && blocks[last].text == snap
    })
}

fn find_unconfirmed_stream_unused(blocks: &[TextBlock], used: &HashSet<usize>) -> Option<usize> {
    blocks
        .iter()
        .enumerate()
        .position(|(i, b)| !used.contains(&i) && b.from_stream && b.confirmed < b.text.len())
}
