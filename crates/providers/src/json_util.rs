//! 各厂商 JSON 帧共用的薄取值函数；空白是否有语义由各协议的调用点决定。
use serde_json::Value;

pub(crate) fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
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
