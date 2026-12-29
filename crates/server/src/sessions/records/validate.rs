//! 会话元数据输入校验与重启后未回答异步提问恢复辅助。

use std::collections::HashMap;
use std::path::Path;

use mesh_protocol::{Event, QuestionRequest};

use crate::sessions::SessionError;
use crate::sessions::engine::Engine;

/// 会话标题最大字符数（全服务端单一真源，防止超长标题击穿单帧传输预算）。
pub const MAX_SESSION_TITLE_CHARS: usize = 128;

/// 拒绝将已规范化后的系统敏感目录（含其子目录或根目录）作为工作目录（V50-849）。
pub fn reject_system_dir(canonical: &Path) -> Result<(), String> {
    if canonical.parent().is_none() {
        return Err("禁止将文件系统根目录作为工作目录".into());
    }
    #[cfg(unix)]
    {
        const BLOCKED_PREFIXES: &[&str] = &[
            "/etc",
            "/private/etc",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
            "/root",
            "/bin",
            "/sbin",
            "/usr/bin",
            "/usr/sbin",
            "/lib",
            "/lib64",
            "/System",
            "/Library",
            "/var/run",
            "/private/var/run",
            "/var/db",
            "/private/var/db",
        ];
        for prefix in BLOCKED_PREFIXES {
            if canonical.starts_with(Path::new(prefix)) {
                return Err(format!(
                    "禁止将系统敏感目录作为工作目录: {}",
                    canonical.display()
                ));
            }
        }
    }
    #[cfg(windows)]
    {
        let lowered = canonical.to_string_lossy().to_ascii_lowercase();
        for prefix in [
            "c:\\windows",
            "c:\\program files",
            "c:\\program files (x86)",
        ] {
            if lowered == prefix || lowered.starts_with(&format!("{prefix}\\")) {
                return Err(format!(
                    "禁止将系统敏感目录作为工作目录: {}",
                    canonical.display()
                ));
            }
        }
    }
    Ok(())
}
/// 会话 ID 最大字节数（防止超长 ID 放大错误帧）。
pub(in crate::sessions) const MAX_SESSION_ID_BYTES: usize = 256;
/// 模型、推理强度、上下文档位等名称字符上限（与网关设置校验规则保持一致）。
pub(super) const MAX_MODEL_NAME_CHARS: usize = 128;

/// 校验会话 ID 非空、无 NUL 字节且不超过长度上限。
pub(in crate::sessions) fn validate_session_id(session_id: &str) -> Result<(), SessionError> {
    if session_id.trim().is_empty()
        || session_id.contains('\0')
        || session_id.len() > MAX_SESSION_ID_BYTES
    {
        return Err(SessionError::InvalidInput("会话 ID 无效".into()));
    }
    Ok(())
}

/// 判断字符是否为可伪造界面显示或终端注入的控制/双向/零宽/不可见填充字符。
pub(in crate::sessions) fn is_unsafe_display_char(ch: char) -> bool {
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

/// 校验并规整会话标题（允许为空字符串，限制最大字符数并拒绝控制符与双向/零宽欺骗符）。
pub(in crate::sessions) fn validate_session_title(title: &str) -> Result<String, SessionError> {
    let trimmed = title.trim();
    if trimmed.chars().count() > MAX_SESSION_TITLE_CHARS {
        return Err(SessionError::InvalidInput(format!(
            "标题过长，最多 {MAX_SESSION_TITLE_CHARS} 个字符"
        )));
    }
    if trimmed.chars().any(is_unsafe_display_char) {
        return Err(SessionError::InvalidInput(
            "标题不能包含控制字符或不可见格式符".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 对 `NotFound` 错误 detail 中的 ID 做有界截断，避免放大出站错误帧。
pub(in crate::sessions) fn bounded_not_found(session_id: &str) -> SessionError {
    SessionError::NotFound(crate::util::truncate_chars(session_id, 128))
}

/// 从持久事件流中重建未归档会话尚未回答的 `deferred: true` 异步提问（用于 Hub 重启后恢复）。
pub(in crate::sessions) async fn load_pending_deferred_questions(
    engine: &Engine,
    session_id: &str,
) -> Vec<QuestionRequest> {
    let rows = match engine
        .store
        .list_session_events_range_by_types_desc(
            session_id,
            None,
            None,
            &[
                "question_requested",
                "question_resolved",
                "request_escalated",
            ],
            256,
        )
        .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(session_id, "扫描未回答异步提问失败: {err}");
            return Vec::new();
        }
    };
    let mut order: Vec<String> = Vec::new();
    let mut active: HashMap<String, QuestionRequest> = HashMap::new();
    for env in rows.into_iter().rev() {
        match env.event {
            Event::QuestionRequested { request } => {
                if let Some(old) = active.get_mut(&request.id) {
                    let mut updated = request;
                    updated.created_at = old.created_at;
                    updated.awaiting_parent = old.awaiting_parent;
                    updated.deferred = old.deferred;
                    *old = updated;
                } else if request.deferred {
                    order.push(request.id.clone());
                    active.insert(request.id.clone(), request);
                }
            }
            Event::RequestEscalated { request_id } => {
                if let Some(q) = active.get_mut(&request_id) {
                    q.awaiting_parent = false;
                }
            }
            Event::QuestionResolved { question_id, .. } => {
                active.remove(&question_id);
            }
            _ => {}
        }
    }
    order
        .into_iter()
        .filter_map(|id| active.remove(&id))
        .collect()
}

#[cfg(test)]
mod synergy_tests {
    use super::{MAX_SESSION_TITLE_CHARS, reject_system_dir, validate_session_title};
    use std::path::Path;

    #[test]
    fn v50_849_and_single_title_limit() {
        assert_eq!(MAX_SESSION_TITLE_CHARS, 128);
        assert!(validate_session_title(&"a".repeat(129)).is_err());
        assert!(validate_session_title(&"a".repeat(128)).is_ok());
        #[cfg(unix)]
        {
            assert!(reject_system_dir(Path::new("/")).is_err());
            assert!(reject_system_dir(Path::new("/etc")).is_err());
            assert!(reject_system_dir(Path::new("/private/etc/ssh")).is_err());
        }
    }
}
