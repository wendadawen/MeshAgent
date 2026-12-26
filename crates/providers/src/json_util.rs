//! 各厂商 JSON 帧共用的薄取值函数；空白是否有语义由各协议的调用点决定。
use serde_json::Value;

pub(crate) fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

/// 将工具调用 ID 归一为非碰撞字符串（区分字符串、数值与布尔；缺失/空白返回 `None`，V50-369）。
pub(crate) fn normalize_tool_id(raw: Option<&Value>) -> Option<String> {
    match raw {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Value::Number(n)) => Some(format!("num:{n}")),
        Some(Value::Bool(b)) => Some(format!("bool:{b}")),
        _ => None,
    }
}

/// 工具结果兼容纯字符串和带 text 的内容块。
pub(crate) fn text_part(item: &Value) -> Option<&str> {
    str_field(item, "text")
        .or_else(|| item.as_str())
        .map(str::trim)
}

pub(crate) fn join_content_text<'a>(parts: impl Iterator<Item = &'a str>) -> Option<String> {
    let parts: Vec<_> = parts.filter(|text| !text.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// 在混杂非 JSON 前缀/噪音的文本中按 `O(N)` 单遍括号匹配提取首个满足谓词的 JSON 对象。
///
/// 通过栈匹配成对 `{...}`（识别字符串与转义）并在已成功解析的对象区间上直接跳过，
/// 彻底杜绝恶意重复未闭合 `{` 触发 `O(N²)` 反序列化 CPU DoS。
pub(crate) fn find_json_object(
    text: &str,
    mut accept: impl FnMut(&Value) -> bool,
) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && val.is_object()
        && accept(&val)
    {
        return Some(val);
    }
    let bytes = trimmed.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut close_for: Vec<(usize, usize)> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => stack.push(idx),
            b'}' => {
                if let Some(open) = stack.pop() {
                    close_for.push((open, idx));
                }
            }
            _ => {}
        }
    }
    // 优先按左端点升序尝试最外层成对区间；成功解析则整段跳过，且累计解析字节数有严格上界。
    close_for.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let max_budget = trimmed.len().saturating_mul(2).max(64 * 1024);
    let mut used_budget = 0usize;
    let mut skip_until = 0usize;
    for (open, close) in close_for {
        if open < skip_until {
            continue;
        }
        let Some(slice) = trimmed.get(open..=close) else {
            continue;
        };
        if used_budget.saturating_add(slice.len()) > max_budget {
            break;
        }
        used_budget = used_budget.saturating_add(slice.len());
        if let Ok(val) = serde_json::from_str::<Value>(slice)
            && val.is_object()
        {
            skip_until = close.saturating_add(1);
            if accept(&val) {
                return Some(val);
            }
        }
    }
    None
}

/// 严格校验工具退出码（`exitCode` / `exit_code`）：仅缺失、`null` 或整数 `0` 视作成功；
/// 浮点、字符串非零、溢出、布尔、对象等畸形值一律判败。
pub(crate) fn parse_exit_code_ok(obj: Option<&Value>) -> bool {
    let Some(obj) = obj else {
        return true;
    };
    for key in ["exitCode", "exit_code"] {
        let Some(val) = obj.get(key) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        return match val {
            Value::Number(n) => n.as_i64() == Some(0) || n.as_u64() == Some(0),
            Value::String(s) => s.trim().parse::<i128>().ok() == Some(0),
            _ => false,
        };
    }
    true
}

/// 严格校验 MCP 错误标志（`isError` / `is_error`）：除缺失、`null`、`false`、`0`、`""` 外一律判错。
pub(crate) fn parse_is_error_flag(val: Option<&Value>) -> bool {
    let Some(val) = val else {
        return false;
    };
    if val.is_null() {
        return false;
    }
    match val {
        Value::Bool(b) => *b,
        Value::String(s) => !matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "0" | ""),
        Value::Number(n) => n.as_i64() != Some(0) && n.as_u64() != Some(0),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn skips_empty_tool_parts_but_preserves_message_whitespace() {
        let items = [
            json!(" A "),
            json!({"text":"  "}),
            json!(null),
            json!({"text":"B"}),
        ];
        assert_eq!(
            join_content_text(items.iter().filter_map(text_part)).as_deref(),
            Some("A\nB")
        );
        assert_eq!(
            join_content_text(["  ", "x "].into_iter()).as_deref(),
            Some("  \nx ")
        );
        assert!(join_content_text([""].into_iter()).is_none());
    }
}
