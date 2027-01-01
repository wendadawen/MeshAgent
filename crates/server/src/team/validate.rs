//! 协作工具入参严格校验、敏感目录拦截与 JSON 转义后字节预算裁剪。

use std::path::Path;
use std::sync::Arc;

use mesh_protocol::ModelInfo;
use serde_json::Value;

use crate::sessions::{MAX_SESSION_TITLE_CHARS, reject_system_dir as shared_reject_system_dir};
use crate::team::TeamCoordinator;

/// 单次派工任务/子会话消息/回答的最大 UTF-8 字节数（与网关单条消息上限保持一致）。
pub(super) const MAX_TASK_BYTES: usize = 512 * 1024;
/// 显式子会话标题最大字符数（复用 `sessions` 单一真源）。
const MAX_TITLE_CHARS: usize = MAX_SESSION_TITLE_CHARS;

/// 拒绝 ASCII/C1 控制符、零宽格式符与双向文本覆写符。
pub(super) fn has_forbidden_text_char(text: &str) -> bool {
    text.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '\u{00AD}'
                    | '\u{061C}'
                    | '\u{115F}'
                    | '\u{1160}'
                    | '\u{17B4}'
                    | '\u{17B5}'
                    | '\u{180E}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{3164}'
                    | '\u{FEFF}'
                    | '\u{FFA0}'
            )
    })
}

/// 剥离控制符/BiDi/零宽字符，用于由任务摘要自动生成的默认子会话标题。
pub(super) fn strip_forbidden_text_chars(text: &str) -> String {
    text.chars()
        .filter(|&ch| !has_forbidden_text_char_single(ch))
        .collect()
}

fn has_forbidden_text_char_single(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{17B4}'
                | '\u{17B5}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{3164}'
                | '\u{FEFF}'
                | '\u{FFA0}'
        )
}

pub(super) fn validate_explicit_title(title: &str) -> Result<String, String> {
    if has_forbidden_text_char(title) {
        return Err("子会话标题不能包含控制字符、零宽字符或双向文本控制符".into());
    }
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err("子会话标题不能为空".into());
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("子会话标题长度不能超过 {MAX_TITLE_CHARS} 个字符"));
    }
    Ok(trimmed.to_owned())
}

pub(super) fn validate_text_len(label: &str, text: &str) -> Result<(), String> {
    if text.len() > MAX_TASK_BYTES {
        return Err(format!("{label}长度超过 {MAX_TASK_BYTES} 字节上限"));
    }
    Ok(())
}

/// 严格读取可选字符串参数：非字符串或空白字符串均显式报错，绝不静默降级为 `None`。
pub(super) fn optional_strict_str<'a>(
    args: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        return Err(format!("参数 {key} 必须为字符串"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("参数 {key} 不能为空白字符串"));
    }
    Ok(Some(trimmed))
}

pub(super) fn required_strict_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    optional_strict_str(args, key)?.ok_or_else(|| format!("缺少必填字符串参数: {key}"))
}

/// 严格读取可选布尔参数：非布尔值显式报错，绝不静默转为 `false` 或默认值。
pub(super) fn optional_strict_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    val.as_bool()
        .map(Some)
        .ok_or_else(|| format!("参数 {key} 必须为布尔值"))
}

/// 校验显式传入的 `effort` 与 `context_tier` 是否被目标模型支持。
pub(super) fn validate_model_option_choices(
    model_info: &ModelInfo,
    effort: Option<&str>,
    context_tier: Option<&str>,
) -> Result<(), String> {
    if let Some(req_effort) = effort {
        if model_info.efforts.is_empty() {
            return Err(format!(
                "模型 {} 不支持自定义 effort 参数: {req_effort}",
                model_info.id
            ));
        }
        if !model_info
            .efforts
            .iter()
            .any(|item| item.eq_ignore_ascii_case(req_effort))
        {
            return Err(format!(
                "模型 {} 不支持的 effort: {req_effort}（可选: {}）",
                model_info.id,
                model_info.efforts.join(", ")
            ));
        }
    }
    if let Some(req_tier) = context_tier {
        if model_info.context_tiers.is_empty() {
            return Err(format!(
                "模型 {} 不支持自定义 context_tier 参数: {req_tier}",
                model_info.id
            ));
        }
        if !model_info
            .context_tiers
            .iter()
            .any(|item| item.eq_ignore_ascii_case(req_tier))
        {
            return Err(format!(
                "模型 {} 不支持的 context_tier: {req_tier}（可选: {}）",
                model_info.id,
                model_info.context_tiers.join(", ")
            ));
        }
    }
    Ok(())
}

/// 拒绝将已规范化后的系统敏感目录（含其子目录或根目录）作为子会话工作目录。
pub(super) fn reject_system_dir(canonical: &Path) -> Result<(), String> {
    shared_reject_system_dir(canonical)
}

/// 计算单个字符在 JSON 字符串内容（不含外层双引号）中的转义字节长度。
fn json_escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// 按 JSON 转义后的字节数保留字符串尾部，确保 `\x1b` 等控制符不会因 6× 膨胀绕过 `max_bytes`。
pub(super) fn truncate_json_escaped_tail(text: &str, max_bytes: usize) -> (&str, bool) {
    let mut total = 0usize;
    for (idx, ch) in text.char_indices().rev() {
        let width = json_escaped_char_len(ch);
        if total.saturating_add(width) > max_bytes {
            let start = idx + ch.len_utf8();
            return (&text[start..], true);
        }
        total += width;
    }
    (text, false)
}

pub(super) async fn archive_failed_child(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
) {
    let archived = match coord
        .sessions
        .archive_unstarted_child(parent_id, child_id)
        .await
    {
        Ok(archived) => archived,
        Err(archive_err) => {
            tracing::warn!(child_id, "归档派发失败的孤儿子会话失败: {archive_err}");
            // 仅在底层确已落盘为 archived=true 时才吊销附属资源，避免写库失败误杀存活子会话。
            coord
                .sessions
                .get_stored_session(child_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|s| s.archived)
        }
    };
    if archived {
        coord.cleanup_archived_child(child_id).await;
    }
}

/// 首轮派发超时/取消兜底守卫：Future 被 drop 时后台归档尚未完成首轮派发的孤儿子会话。
pub(super) struct ChildOrphanGuard {
    target: Option<(Arc<TeamCoordinator>, String, String)>,
}

impl ChildOrphanGuard {
    pub(super) fn new(coord: Arc<TeamCoordinator>, parent_id: String, child_id: String) -> Self {
        Self {
            target: Some((coord, parent_id, child_id)),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.target = None;
    }
}

impl Drop for ChildOrphanGuard {
    fn drop(&mut self) {
        let Some((coord, parent_id, child_id)) = self.target.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                archive_failed_child(&coord, &parent_id, &child_id).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_arg_parsers_reject_wrong_types_and_blank_strings() {
        let args = json!({
            "num": 123,
            "blank": "   ",
            "yes": "yes",
            "ok_str": " hi ",
            "ok_bool": true,
        });
        assert!(optional_strict_str(&args, "num").is_err());
        assert!(optional_strict_str(&args, "blank").is_err());
        assert_eq!(optional_strict_str(&args, "missing").ok(), Some(None));
        assert_eq!(optional_strict_str(&args, "ok_str").ok(), Some(Some("hi")));
        assert!(optional_strict_bool(&args, "yes").is_err());
        assert_eq!(
            optional_strict_bool(&args, "ok_bool").ok(),
            Some(Some(true))
        );
    }

    #[test]
    fn json_escaped_tail_bounds_control_chars_and_rejects_system_dirs_and_bidi_titles() {
        let esc = "\x1b".repeat(50);
        let (tail, cut) = truncate_json_escaped_tail(&esc, 18);
        assert!(cut);
        assert_eq!(tail.chars().count(), 3);
        let (empty, cut_emoji) = truncate_json_escaped_tail("🚀", 2);
        assert!(cut_emoji && empty.is_empty());

        assert!(validate_explicit_title("a\u{202E}b").is_err());
        assert!(validate_explicit_title("a\x1bb").is_err());
        assert_eq!(strip_forbidden_text_chars("a\u{202E}\x1b\rb"), "ab");
        assert!(validate_text_len("task", &"x".repeat(MAX_TASK_BYTES + 1)).is_err());
        #[cfg(unix)]
        {
            assert!(reject_system_dir(Path::new("/etc")).is_err());
            assert!(reject_system_dir(Path::new("/private/etc/ssh")).is_err());
            assert!(reject_system_dir(Path::new("/")).is_err());
        }
    }

    #[tokio::test]
    async fn archive_failed_child_skips_cleanup_when_child_not_archived() -> Result<(), String> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let h = crate::team::tests::make_harness(Duration::from_secs(5)).await?;
        let cleaned = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cleaned);
        h.coord.set_child_archive_cleanup(Arc::new(move |_| {
            let flag = Arc::clone(&flag);
            Box::pin(async move {
                flag.store(true, Ordering::SeqCst);
            })
        }));
        let parent = h
            .create_parent("父", mesh_protocol::PermissionMode::Auto)
            .await?;
        let other = h
            .create_parent("他父", mesh_protocol::PermissionMode::Auto)
            .await?;
        let child = h
            .hub
            .create_child(
                &parent.id,
                "子",
                "mock-a",
                mesh_protocol::PermissionMode::Auto,
            )
            .await
            .map_err(|e| e.to_string())?;
        // 传入错误 parent_id 使 archive_owned_child 失败且子会话仍未归档：不得误调清理回调。
        archive_failed_child(&h.coord, &other.id, &child.id).await;
        assert!(!cleaned.load(Ordering::SeqCst));
        // 归档成功后正常触发清理回调。
        archive_failed_child(&h.coord, &parent.id, &child.id).await;
        assert!(cleaned.load(Ordering::SeqCst));
        Ok(())
    }
}
