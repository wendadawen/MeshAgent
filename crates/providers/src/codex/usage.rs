//! Codex 线程累计用量与单轮增量跟踪：通过 `tokenUsage.total` 前后做差汇总多步工具调用的整轮真实用量。

use mesh_protocol::TurnUsage;
use serde_json::Value;

/// 跟踪 Codex 线程累计用量与当前回合增量，避免只取 `last` 漏算前序工具步骤。
#[derive(Default)]
pub(crate) struct CodexUsageTracker {
    thread_total: Option<TurnUsage>,
    turn_start_total: Option<TurnUsage>,
    turn_end_total: Option<TurnUsage>,
    /// 上一次累计通知之后，仅由 last 报告的增量。
    unreported: Option<TurnUsage>,
}

impl CodexUsageTracker {
    pub(crate) fn reset_thread(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn begin_turn(&mut self) {
        self.turn_start_total = self.thread_total.clone();
        self.turn_end_total = None;
        self.unreported = None;
    }

    /// 进程空闲或 `thread/resume` 阶段提前捕获累计基线，保证下一轮首步即可精确做差。
    pub(crate) fn observe_idle(&mut self, params: &Value) {
        if let Some(total) = params
            .get("tokenUsage")
            .and_then(|u| u.get("total"))
            .and_then(parse_usage_obj)
        {
            self.thread_total = Some(total);
        }
    }

    pub(crate) fn observe_turn(&mut self, params: &Value) {
        let Some(usage) = params.get("tokenUsage") else {
            return;
        };
        let total = usage.get("total").and_then(parse_usage_obj);
        let last = usage
            .get("last")
            .and_then(parse_usage_obj)
            .or_else(|| total.is_none().then(|| parse_usage_obj(usage)).flatten());
        if total.is_none()
            && let Some(l) = last.as_ref()
        {
            self.unreported = Some(match self.unreported.take() {
                Some(sum) => add_usage(&sum, l),
                None => l.clone(),
            });
        }
        if let Some(t) = total {
            let regressed_vs_start = self.turn_start_total.as_ref().is_some_and(|base| {
                t.input_tokens < base.input_tokens || t.output_tokens < base.output_tokens
            });
            let regressed_vs_end = self.turn_end_total.as_ref().is_some_and(|prev_end| {
                t.total_tokens < prev_end.total_tokens
                    || t.input_tokens < prev_end.input_tokens
                    || t.output_tokens < prev_end.output_tokens
            });
            // 同轮内若已观测到更高 total，微回退保留高水位，仅无旧水位或相对 start 倒退才重锚基线。
            if regressed_vs_end && !regressed_vs_start {
                return;
            }
            if self.turn_start_total.is_none() || regressed_vs_start {
                let accounted = match (&last, &self.unreported) {
                    (Some(l), Some(prior)) => Some(add_usage(prior, l)),
                    (Some(l), None) => Some(l.clone()),
                    (None, Some(prior)) => Some(prior.clone()),
                    (None, None) => None,
                };
                self.turn_start_total = Some(match accounted {
                    Some(a) => sub_usage(&t, &a),
                    None => TurnUsage::default(),
                });
            }
            self.unreported = None;
            self.turn_end_total = Some(t);
        }
    }

    pub(crate) fn finish_turn(&mut self) -> Option<TurnUsage> {
        let extra = self.unreported.take();
        // 未知历史累计时只结算本轮，等首次 total 到达后再锚定。
        let base = match self.turn_start_total.take() {
            Some(base) => base,
            None => return extra,
        };
        let mut end = self.turn_end_total.take().unwrap_or_else(|| base.clone());
        if let Some(extra) = extra {
            end = add_usage(&end, &extra);
        }
        let diff = sub_usage(&end, &base);
        self.thread_total = Some(end);
        (diff.total_tokens > 0).then_some(diff)
    }
}

fn add_usage(a: &TurnUsage, b: &TurnUsage) -> TurnUsage {
    let input_tokens = a.input_tokens.saturating_add(b.input_tokens);
    let output_tokens = a.output_tokens.saturating_add(b.output_tokens);
    let cache_read_tokens = a.cache_read_tokens.saturating_add(b.cache_read_tokens);
    let total_tokens = a
        .total_tokens
        .saturating_add(b.total_tokens)
        .max(input_tokens.saturating_add(output_tokens));
    TurnUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens: 0,
        ..TurnUsage::default()
    }
}

fn parse_usage_obj(obj: &Value) -> Option<TurnUsage> {
    let cache_read_tokens = obj
        .get("cachedInputTokens")
        .or_else(|| obj.get("cached_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input_tokens = obj
        .get("inputTokens")
        .or_else(|| obj.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .max(cache_read_tokens);
    let output_tokens = obj
        .get("outputTokens")
        .or_else(|| obj.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let computed = input_tokens.saturating_add(output_tokens);
    // totalTokens 缺失、为 0 或小于 input+output（如缓存读大于 input）时统一抬升至 input+output。
    let total_tokens = obj
        .get("totalTokens")
        .or_else(|| obj.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(computed)
        .max(computed);
    (total_tokens > 0).then_some(TurnUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens: 0,
        ..TurnUsage::default()
    })
}

fn sub_usage(end: &TurnUsage, start: &TurnUsage) -> TurnUsage {
    let cache_read_tokens = end
        .cache_read_tokens
        .saturating_sub(start.cache_read_tokens);
    let input_tokens = end
        .input_tokens
        .saturating_sub(start.input_tokens)
        .max(cache_read_tokens);
    let output_tokens = end.output_tokens.saturating_sub(start.output_tokens);
    let total_tokens = end
        .total_tokens
        .saturating_sub(start.total_tokens)
        .max(input_tokens.saturating_add(output_tokens));
    TurnUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens: 0,
        ..TurnUsage::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sums_multi_step_turn_and_anchors_resumed_thread() {
        let mut tracker = CodexUsageTracker::default();
        // 模拟续聊首轮（内存尚无历史基线）：首步通过 total - last 自动锚定历史基线，两步合并做差不重不漏。
        tracker.begin_turn();
        let step1 = json!({
            "tokenUsage": {
                "total": { "inputTokens": 52000, "cachedInputTokens": 40000, "outputTokens": 8300, "totalTokens": 60300 },
                "last": { "inputTokens": 2000, "cachedInputTokens": 1000, "outputTokens": 300, "totalTokens": 2300 }
            }
        });
        let step2 = json!({
            "tokenUsage": {
                "total": { "inputTokens": 55000, "cachedInputTokens": 42500, "outputTokens": 8900, "totalTokens": 63900 },
                "last": { "inputTokens": 3000, "cachedInputTokens": 2500, "outputTokens": 600, "totalTokens": 3600 }
            }
        });
        tracker.observe_turn(&step1);
        tracker.observe_turn(&step2);
        // 重复通知同一 total 不会重复累加。
        tracker.observe_turn(&step2);
        assert_eq!(
            tracker.finish_turn(),
            Some(TurnUsage {
                input_tokens: 5000,
                output_tokens: 900,
                total_tokens: 5900,
                cache_read_tokens: 3500,
                cache_creation_tokens: 0,
                ..TurnUsage::default()
            })
        );

        // 下一轮直接以上一轮末的 thread_total 为基线。
        tracker.begin_turn();
        tracker.observe_turn(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 59000, "cachedInputTokens": 45500, "outputTokens": 9400, "totalTokens": 68400 },
                "last": { "inputTokens": 4000, "cachedInputTokens": 3000, "outputTokens": 500, "totalTokens": 4500 }
            }
        }));
        assert_eq!(tracker.finish_turn().map(|u| u.output_tokens), Some(500));
    }

    #[test]
    fn falls_back_to_last_when_total_absent() {
        let mut tracker = CodexUsageTracker::default();
        tracker.begin_turn();
        tracker.observe_turn(&json!({
            "tokenUsage": {
                "last": { "inputTokens": 12000, "cachedInputTokens": 9600, "outputTokens": 400, "totalTokens": 12400 }
            }
        }));
        assert_eq!(
            tracker.finish_turn(),
            Some(TurnUsage {
                input_tokens: 12000,
                output_tokens: 400,
                total_tokens: 12400,
                cache_read_tokens: 9600,
                cache_creation_tokens: 0,
                ..TurnUsage::default()
            })
        );
    }

    #[test]
    fn mixed_last_and_total_advance_the_billed_baseline() {
        let mut tracker = CodexUsageTracker::default();
        let notice = |last, total: Option<u64>| {
            let counts =
                |n: u64| json!({"inputTokens":10*n,"outputTokens":n,"cachedInputTokens":n});
            json!({"tokenUsage":{"last":counts(last),"total":total.map(counts)}})
        };
        for (steps, expected) in [
            (vec![notice(10, Some(10))], 10),
            (vec![notice(20, None)], 20),
            (vec![notice(30, Some(60)), notice(5, None)], 35),
            (vec![notice(7, Some(72)), notice(7, Some(72))], 7),
            (vec![notice(4, Some(4))], 4),
        ] {
            tracker.begin_turn();
            for step in steps {
                tracker.observe_turn(&step);
            }
            let u = tracker.finish_turn().expect("本轮用量");
            assert_eq!(
                (u.output_tokens, u.cache_read_tokens, u.total_tokens),
                (expected, expected, expected * 11)
            );
        }
    }

    #[test]
    fn zero_token_turn_with_unchanged_total_does_not_recount_previous_last() {
        let mut tracker = CodexUsageTracker::default();
        tracker.observe_idle(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 10000, "cachedInputTokens": 8000, "outputTokens": 500, "totalTokens": 10500 }
            }
        }));
        tracker.begin_turn();
        // 本轮未新增消耗，仅收到重复的旧 total 与上轮 last。
        tracker.observe_turn(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 10000, "cachedInputTokens": 8000, "outputTokens": 500, "totalTokens": 10500 },
                "last": { "inputTokens": 2000, "cachedInputTokens": 1500, "outputTokens": 200, "totalTokens": 2200 }
            }
        }));
        assert_eq!(tracker.finish_turn(), None);
    }
}
