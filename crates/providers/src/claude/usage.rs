//! Claude Code 官方 `get_usage` 控制回包解析（`utilization` 为 0–100 百分比，零钥匙串）。

use std::collections::{HashMap, HashSet, VecDeque};

use mesh_protocol::{QuotaBucket, TurnUsage};
use serde_json::Value;

use crate::claude::dynamic::unwrap_control_payload;
use crate::diff_util::{
    ClaudeToolResultDiff, extract_claude_edit_input_diff, extract_claude_edit_target_path,
    extract_claude_tool_result_diff, is_claude_edit_tool_name, looks_like_unified_diff,
};
use crate::json_util::{join_content_text, normalize_tool_id, str_field, text_part};
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
pub(super) use crate::quota::parse_reset_timestamp;
use crate::quota::{FIVE_HOUR_MINS, SEVEN_DAY_MINS, quota_bucket, slugify, used_to_remaining_opt};
use crate::traits::DriverEvent;

/// Claude 官方限额窗口元信息单一真源（供 `usage.rs` 与 `quota.rs` 共用）。
pub(super) const CLAUDE_WINDOW_META: &[(&str, &str, u64, &str)] = &[
    ("five_hour", "global", FIVE_HOUR_MINS, "5 小时"),
    ("seven_day", "global", SEVEN_DAY_MINS, "7 天"),
    (
        "seven_day_sonnet",
        "sonnet",
        SEVEN_DAY_MINS,
        "7 天 (Sonnet)",
    ),
    ("seven_day_opus", "opus", SEVEN_DAY_MINS, "7 天 (Opus)"),
];

/// 解析合法非负有限利用率数值，过滤 `NaN` / `±inf` / 负数。
pub(super) fn parse_valid_utilization(val: Option<&Value>) -> Option<f64> {
    val.and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// 构造模型专属 7 天窗口的统一 `(id, scope)` 标识；非 ASCII 名称使用稳定 FNV-1a 哈希防碰撞（V50-653）。
pub(super) fn scoped_seven_day_bucket_meta(name: &str) -> (String, String) {
    let slug = slugify(name);
    if slug.is_empty() {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in name.trim().as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let scoped = format!("scoped_{hash:016x}");
        (format!("seven_day_{scoped}"), scoped)
    } else {
        (format!("seven_day_{slug}"), slug)
    }
}

/// 判断 `get_usage` 控制回包是否明确声明账号无限额窗口（`rate_limits_available: false`）。
pub(super) fn is_rate_limits_unavailable(resp: &Value) -> bool {
    unwrap_control_payload(resp)
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        == Some(false)
}

fn percent_from_ratio(used: f64, limit: f64) -> Option<f64> {
    if !used.is_finite() || !limit.is_finite() || used < 0.0 || limit <= 0.0 {
        return None;
    }
    let pct = (used / limit) * 100.0;
    pct.is_finite().then(|| pct.clamp(0.0, 100.0))
}

fn parse_spend_bucket(rate_limits: &Value) -> Option<QuotaBucket> {
    let spend_pct = rate_limits.get("spend").and_then(|spend| {
        if spend.get("enabled").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let used = spend.get("used")?;
        let limit = spend.get("limit")?;
        let used_cur = str_field(used, "currency")?.trim();
        let limit_cur = str_field(limit, "currency")?.trim();
        let used_exp = used.get("exponent").and_then(Value::as_u64)?;
        let limit_exp = limit.get("exponent").and_then(Value::as_u64)?;
        if used_cur.is_empty() || used_cur != limit_cur || used_exp != limit_exp {
            return None;
        }
        let used_minor = used.get("amount_minor").and_then(Value::as_f64)?;
        let limit_minor = limit.get("amount_minor").and_then(Value::as_f64)?;
        percent_from_ratio(used_minor, limit_minor)
    });
    let extra = rate_limits.get("extra_usage");
    let extra_enabled = extra
        .and_then(|e| e.get("is_enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let zero_spend_cap = extra_enabled
        && extra
            .and_then(|e| e.get("monthly_limit"))
            .and_then(Value::as_f64)
            .is_some_and(|v| v == 0.0);
    let used_pct = spend_pct.or_else(|| {
        let e = extra.filter(|_| extra_enabled)?;
        let by_ratio = e
            .get("used_credits")
            .and_then(Value::as_f64)
            .zip(e.get("monthly_limit").and_then(Value::as_f64))
            .and_then(|(u, l)| percent_from_ratio(u, l));
        by_ratio
            .or_else(|| parse_valid_utilization(e.get("utilization")).map(|v| v.clamp(0.0, 100.0)))
    });
    if zero_spend_cap && spend_pct.is_none() {
        return Some(quota_bucket(
            "monthly_spend",
            "global",
            None,
            "月度额外消费",
            Some(0),
            None,
            Some("已达零消费上限".into()),
        ));
    }
    used_pct.and_then(|pct| {
        let remaining = used_to_remaining_opt(pct)?;
        // 已命中有效 spend 比例时不得叠加 extra_usage 零上限提示，避免文案自相矛盾（V50-079）。
        let note = (zero_spend_cap && spend_pct.is_none()).then(|| "已达零消费上限".into());
        Some(quota_bucket(
            "monthly_spend",
            "global",
            None,
            "月度额外消费",
            Some(remaining),
            None,
            note,
        ))
    })
}

/// 解析官方 `get_usage` 控制回包（`utilization` 为 0–100 百分比，不同于流式事件的 0–1）。
/// 返回 `(buckets, overage_included_display_name)`。
pub(super) fn parse_get_usage_response(resp: &Value) -> (Vec<QuotaBucket>, Option<String>) {
    let payload = unwrap_control_payload(resp);
    if payload
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return (Vec::new(), None);
    }
    let Some(rl) = payload.get("rate_limits").filter(|v| v.is_object()) else {
        return (Vec::new(), None);
    };
    let mut buckets = Vec::new();
    for &(id, scope, mins, label) in CLAUDE_WINDOW_META {
        let Some(win) = rl.get(id).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(util) = parse_valid_utilization(win.get("utilization")) else {
            continue;
        };
        let Some(remaining) = used_to_remaining_opt(util) else {
            continue;
        };
        let resets_at = parse_reset_timestamp(win.get("resets_at").or_else(|| win.get("resetsAt")));
        buckets.push(quota_bucket(
            id,
            scope,
            Some(mins),
            label,
            Some(remaining),
            resets_at,
            None,
        ));
    }
    let mut overage_name = None;
    if let Some(scoped) = rl.get("model_scoped").and_then(Value::as_array) {
        for entry in scoped {
            let Some(name) = str_field(entry, "display_name")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(util) = parse_valid_utilization(entry.get("utilization")) else {
                continue;
            };
            let Some(remaining) = used_to_remaining_opt(util) else {
                continue;
            };
            let (id, scope) = scoped_seven_day_bucket_meta(name);
            let resets_at =
                parse_reset_timestamp(entry.get("resets_at").or_else(|| entry.get("resetsAt")));
            buckets.push(quota_bucket(
                id,
                scope,
                Some(SEVEN_DAY_MINS),
                name,
                Some(remaining),
                resets_at,
                None,
            ));
            if overage_name.is_none() {
                overage_name = Some(name.to_owned());
            }
        }
    }
    if let Some(spend) = parse_spend_bucket(rl) {
        buckets.push(spend);
    }
    (buckets, overage_name)
}

pub(super) struct PendingEditTool {
    pub target_path: Option<String>,
    pub fallback_diff: Option<String>,
}

impl PendingEditTool {
    pub(super) fn from_tool_block(name: &str, block: &Value) -> Option<Self> {
        if !is_claude_edit_tool_name(name) {
            return None;
        }
        let input = block.get("input")?;
        Some(Self {
            target_path: extract_claude_edit_target_path(input),
            fallback_diff: extract_claude_edit_input_diff(name, input),
        })
    }
}

/// 单轮追踪编辑工具补丁映射上限（避免超 64 并发编辑静默丢补丁，V50-991）。
const MAX_PENDING_EDITS: usize = 512;

/// 跟踪单轮已启动工具及编辑工具补丁映射，供 `ClaudeTurnParser` 映射 `tool_use` 与 `tool_result`。
#[derive(Default)]
pub(super) struct ClaudeToolTracker {
    started_tools: HashSet<String>,
    finished_tools: HashSet<String>,
    pending_edits: HashMap<String, PendingEditTool>,
    next_anon_id: u64,
    anon_started: VecDeque<String>,
}

impl ClaudeToolTracker {
    pub(super) fn clear(&mut self) {
        self.started_tools.clear();
        self.finished_tools.clear();
        self.pending_edits.clear();
        self.next_anon_id = 0;
        self.anon_started.clear();
    }

    fn normalize_result_id(&mut self, raw: Option<&Value>) -> Option<String> {
        normalize_tool_id(raw).or_else(|| self.anon_started.pop_front())
    }

    #[cfg(test)]
    pub(super) fn anon_started_len(&self) -> usize {
        self.anon_started.len()
    }

    pub(super) fn record_started(&mut self, block: &Value) -> Option<DriverEvent> {
        let (call_id, is_anon) = match normalize_tool_id(block.get("id")) {
            Some(id) => {
                if !self.started_tools.contains(&id)
                    && self.started_tools.len() >= MAX_PENDING_EDITS
                {
                    return None;
                }
                (id, false)
            }
            None => {
                if self.started_tools.len() >= MAX_PENDING_EDITS {
                    return None;
                }
                let max_probes = MAX_PENDING_EDITS * 2 + 8;
                let id = (0..max_probes).find_map(|_| {
                    self.next_anon_id = self.next_anon_id.saturating_add(1);
                    let cand = format!("claude-tool-{}", self.next_anon_id);
                    (!self.started_tools.contains(&cand) && !self.finished_tools.contains(&cand))
                        .then_some(cand)
                })?;
                (id, true)
            }
        };
        let name = str_field(block, "name").unwrap_or("tool").to_string();
        let is_new = self.started_tools.insert(call_id.clone());
        if is_anon && is_new {
            self.anon_started.push_back(call_id.clone());
        }
        // content_block_start 可能仅带部分 input，后续完整 assistant 帧到来时须补齐 Edit 兜底 diff。
        let can_track = self.pending_edits.contains_key(&call_id)
            || self.pending_edits.len() < MAX_PENDING_EDITS;
        if can_track && let Some(edit) = PendingEditTool::from_tool_block(&name, block) {
            match self.pending_edits.entry(call_id.clone()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(edit);
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    if slot.get().target_path.is_none() {
                        slot.get_mut().target_path = edit.target_path;
                    }
                    if slot.get().fallback_diff.is_none() {
                        slot.get_mut().fallback_diff = edit.fallback_diff;
                    }
                }
            }
        }
        if !is_new {
            return None;
        }
        let input_summary = block.get("input").map(summarize_input).unwrap_or_default();
        Some(DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary,
        })
    }

    pub(super) fn collect_user_results(
        &mut self,
        msg: &Value,
        stream_stopped: bool,
        on_boundary: impl FnOnce(),
    ) -> Vec<DriverEvent> {
        let Some(content) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let result_blocks: Vec<&Value> = content
            .iter()
            .filter(|b| str_field(b, "type") == Some("tool_result"))
            .collect();
        if result_blocks.is_empty() {
            return Vec::new();
        }
        // 同帧多个并行 tool_result 时，仅当顶层 toolUseResult 携带 toolUseId 才允许共享匹配（V50-987）。
        let raw_top_result = msg.get("toolUseResult");
        let shared_top_result = if result_blocks.len() == 1 {
            raw_top_result
        } else {
            raw_top_result.filter(|r| {
                r.get("toolUseId")
                    .or_else(|| r.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            })
        };
        let mut top_result_consumed = false;
        let mut out = Vec::with_capacity(result_blocks.len());
        for block in result_blocks {
            let Some(call_id) = self.normalize_result_id(block.get("tool_use_id")) else {
                continue;
            };
            // 忽略孤立未启动的 tool_result 与重复终态帧，防毒化 seen_ids 或覆盖 Edit diff。
            if !self.started_tools.contains(&call_id)
                || !self.finished_tools.insert(call_id.clone())
            {
                continue;
            }
            self.anon_started.retain(|x| x != &call_id);
            let ok = !crate::claude::result_class::value_is_truthy(block.get("is_error"));
            let pending_edit = self.pending_edits.remove(&call_id);
            let output = resolve_tool_result_output(
                block,
                &call_id,
                ok,
                pending_edit,
                false,
                shared_top_result,
                &mut top_result_consumed,
            );
            out.push(DriverEvent::ToolFinished {
                call_id,
                ok,
                output_summary: output,
                input_summary: None,
            });
        }
        // 流已收尾（如 message_stop 后）或命中有效工具结果时推进步边界。
        if !out.is_empty() || stream_stopped {
            on_boundary();
        }
        out
    }
}

const CLAUDE_INPUT_KEYS: &[&str] = &[
    "command",
    "file_path",
    "filePath",
    "notebook_path",
    "notebookPath",
    "path",
    "pattern",
    "query",
    "description",
];

pub(crate) fn summarize_input(input: &Value) -> String {
    let brief = crate::session_kit::brief_json_value(input, CLAUDE_INPUT_KEYS);
    if brief.is_empty() {
        brief
    } else {
        truncate_chars(&brief, TOOL_PAYLOAD_GUARD_CHARS)
    }
}

pub(super) fn resolve_tool_result_output(
    block: &Value,
    call_id: &str,
    ok: bool,
    pending_edit: Option<PendingEditTool>,
    synthetic_untracked: bool,
    shared_top_result: Option<&Value>,
    top_result_consumed: &mut bool,
) -> String {
    let plain = extract_tool_result_text(block.get("content"), ok).unwrap_or_default();
    let preferred = if ok
        && !looks_like_unified_diff(&plain)
        && (pending_edit.is_some() || synthetic_untracked)
    {
        let expected_path = pending_edit.as_ref().and_then(|e| e.target_path.as_deref());
        let block_res = block.get("toolUseResult");
        let candidate = block_res.or_else(|| {
            (!*top_result_consumed)
                .then_some(shared_top_result)
                .flatten()
        });
        match extract_claude_tool_result_diff(candidate, Some(call_id), expected_path) {
            ClaudeToolResultDiff::Patch(patch) => {
                if block_res.is_none() {
                    *top_result_consumed = true;
                }
                Some(patch)
            }
            ClaudeToolResultDiff::NoChange => {
                if block_res.is_none() {
                    *top_result_consumed = true;
                }
                None
            }
            ClaudeToolResultDiff::Absent => pending_edit.and_then(|e| e.fallback_diff),
        }
    } else {
        None
    };
    truncate_chars(
        preferred.as_deref().unwrap_or(&plain),
        TOOL_PAYLOAD_GUARD_CHARS,
    )
}

fn extract_tool_result_text(content: Option<&Value>, ok: bool) -> Option<String> {
    let val = content?;
    match val {
        Value::Null => None,
        Value::String(text) => (!text.trim().is_empty()).then(|| text.trim().to_string()),
        Value::Array(items) => join_content_text(items.iter().filter_map(text_part))
            .or_else(|| (!ok && !items.is_empty()).then(|| val.to_string())),
        Value::Object(map) => (!ok && !map.is_empty()).then(|| {
            str_field(val, "message")
                .or_else(|| str_field(val, "error"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| val.to_string())
        }),
        other => (!ok).then(|| other.to_string()),
    }
}

pub(super) fn extract_model(message: &Value) -> Option<&str> {
    str_field(message, "model").filter(|m| !m.is_empty() && *m != "<synthetic>")
}

pub(super) fn parse_usage(usage: &Value) -> Option<TurnUsage> {
    let raw_input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input = raw_input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = input.saturating_add(output);
    (total > 0).then_some(TurnUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        inferences: None,
    })
}

fn strip_model_bracket_suffix(id: &str) -> &str {
    match id.rsplit_once('[') {
        Some((base, rest)) if rest.ends_with(']') && !base.is_empty() => base,
        _ => id,
    }
}

pub(super) fn parse_context_window(msg: &Value, model: Option<&str>) -> Option<u64> {
    let models = msg.get("modelUsage")?.as_object()?;
    let usage = model
        .and_then(|id| {
            models
                .get(id)
                .or_else(|| {
                    // 先做保留 `[1m]`/`[1M]` 后缀的大小写不敏感精确匹配，防止回退误命中 200K 项（V50-078）。
                    models
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(id))
                        .map(|(_, v)| v)
                })
                .or_else(|| {
                    let target = strip_model_bracket_suffix(id);
                    if target != id {
                        return None;
                    }
                    models
                        .iter()
                        .find(|(k, _)| strip_model_bracket_suffix(k).eq_ignore_ascii_case(target))
                        .map(|(_, v)| v)
                })
        })
        .or_else(|| {
            (models.len() == 1)
                .then(|| models.values().next())
                .flatten()
        })?;
    usage
        .get("contextWindow")
        .or_else(|| usage.get("context_window"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
}
