//! 扫描本机 Cursor CLI 历史会话目录（`~/.cursor/chats/<hash>/<chat_id>/meta.json`）。

use std::path::{Path, PathBuf};

use mesh_protocol::{ProviderKind, TerminalSessionCandidate};
use serde::Deserialize;

const MAX_CANDIDATES: usize = 50;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatMeta {
    #[serde(default)]
    has_conversation: bool,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    updated_at_ms: Option<i64>,
    #[serde(default)]
    created_at_ms: Option<i64>,
}

/// 扫描默认 `~/.cursor/chats` 下的终端历史会话。
pub(crate) async fn list_cursor_chats() -> Vec<TerminalSessionCandidate> {
    let Some(root) = default_chats_dir() else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || scan_chats_dir(&root))
        .await
        .unwrap_or_default()
}

fn default_chats_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".cursor").join("chats"))
}

/// 从指定目录收集有效的 Cursor 会话候选列表，按最近更新时间倒序排列。
pub(crate) fn scan_chats_dir(root: &Path) -> Vec<TerminalSessionCandidate> {
    let Ok(workspaces) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for ws in workspaces.flatten() {
        if !ws.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(chats) = std::fs::read_dir(ws.path()) else {
            continue;
        };
        for chat in chats.flatten() {
            if !chat.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if let Some(candidate) = read_candidate(&chat.path()) {
                found.push(candidate);
            }
        }
    }
    found.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.external_id.cmp(&right.external_id))
    });
    found.truncate(MAX_CANDIDATES);
    found
}

fn read_candidate(chat_dir: &Path) -> Option<TerminalSessionCandidate> {
    let external_id = chat_dir.file_name()?.to_str()?.trim();
    if external_id.is_empty() {
        return None;
    }
    let meta_path = chat_dir.join("meta.json");
    let text = std::fs::read_to_string(&meta_path).ok()?;
    let meta: ChatMeta = serde_json::from_str(&text).ok()?;
    if !meta.has_conversation {
        return None;
    }
    let cwd = meta.cwd.as_deref()?.trim().to_owned();
    if cwd.is_empty() || !Path::new(&cwd).is_dir() {
        return None;
    }
    let updated_at = meta.updated_at_ms.or(meta.created_at_ms).unwrap_or(0);
    let title = pick_title(&meta, &cwd, external_id);
    Some(TerminalSessionCandidate {
        external_id: external_id.to_owned(),
        provider: ProviderKind::Cursor,
        cwd,
        title,
        updated_at,
    })
}

fn pick_title(meta: &ChatMeta, cwd: &str, external_id: &str) -> String {
    if let Some(custom) = meta
        .title
        .as_deref()
        .or(meta.name.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return custom.to_owned();
    }
    let folder = Path::new(cwd)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("终端会话");
    let short_id: String = external_id.chars().take(8).collect();
    format!("{folder} · {short_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_valid_chats_and_skips_missing_cwd_or_empty_sessions() {
        let root = std::env::temp_dir().join(format!("mesh-chats-{}", uuid::Uuid::new_v4()));
        let ws_dir = root.join("work-a");
        let chats_root = root.join("chats");
        let valid = chats_root.join("hash1").join("11111111-aaaa-bbbb-cccc-222222222222");
        let empty = chats_root.join("hash1").join("33333333-aaaa-bbbb-cccc-444444444444");
        let missing_cwd = chats_root.join("hash2").join("55555555-aaaa-bbbb-cccc-666666666666");
        let newer = chats_root.join("hash2").join("77777777-aaaa-bbbb-cccc-888888888888");
        for dir in [&ws_dir, &valid, &empty, &missing_cwd, &newer] {
            std::fs::create_dir_all(dir).expect("创建测试目录");
        }
        let ws_text = ws_dir.to_string_lossy();
        std::fs::write(
            valid.join("meta.json"),
            format!(
                r#"{{"hasConversation":true,"updatedAtMs":100,"cwd":"{ws_text}"}}"#
            ),
        )
        .expect("写入有效会话");
        std::fs::write(
            empty.join("meta.json"),
            format!(
                r#"{{"hasConversation":false,"updatedAtMs":200,"cwd":"{ws_text}"}}"#
            ),
        )
        .expect("写入空会话");
        std::fs::write(
            missing_cwd.join("meta.json"),
            r#"{"hasConversation":true,"updatedAtMs":300,"cwd":"/path/that/does/not/exist/mesh"}"#,
        )
        .expect("写入失效目录会话");
        std::fs::write(
            newer.join("meta.json"),
            format!(
                r#"{{"hasConversation":true,"updatedAtMs":500,"title":"自定义标题","cwd":"{ws_text}"}}"#
            ),
        )
        .expect("写入较新会话");

        let list = scan_chats_dir(&chats_root);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].external_id, "77777777-aaaa-bbbb-cccc-888888888888");
        assert_eq!(list[0].title, "自定义标题");
        assert_eq!(list[1].external_id, "11111111-aaaa-bbbb-cccc-222222222222");
        assert_eq!(list[1].title, "work-a · 11111111");

        let _ = std::fs::remove_dir_all(&root);
    }
}
