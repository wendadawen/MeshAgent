//! 文件预览与下载使用同一套路径授权。

use super::session_root_dir;
use crate::gateway::AppState;
use crate::gateway::router::{fail, ok};
use crate::workspace::{external_files, files};
use mesh_protocol::{ErrorCode, ErrorPayload, Event, Reply, RpcResult};
use std::path::{Path, PathBuf};

struct ScopedFile {
    path: PathBuf,
    display_path: String,
}

impl ScopedFile {
    fn new(path: PathBuf, relative_to: Option<&Path>) -> Self {
        let shown = relative_to
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(&path);
        let display_path = shown.to_string_lossy().replace('\\', "/");
        Self { path, display_path }
    }
}

fn denied() -> ErrorPayload {
    ErrorPayload::new(
        ErrorCode::FileAccessDenied,
        "请打开当前项目文件、Agent 报告或本会话引用的文件",
    )
}

fn sensitive() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::FileAccessDenied, "受保护的敏感凭据路径")
}

fn resolve_relative_in_root(canon_root: Option<&Path>, raw: &str) -> Result<PathBuf, ErrorPayload> {
    let safe_rel = files::ensure_safe_rel_path(raw)
        .map_err(|_| ErrorPayload::new(ErrorCode::InvalidInput, "路径超出项目根目录范围"))?;
    Ok(canon_root
        .ok_or_else(|| ErrorPayload::new(ErrorCode::PathNotFound, "工作目录不存在"))?
        .join(safe_rel))
}

async fn resolve_file(
    state: &AppState,
    session_id: &str,
    raw: &str,
) -> Result<ScopedFile, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let data_dir = Path::new(&state.meta.data_dir);
    if raw.is_empty() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "文件路径不能为空",
        ));
    }
    let absolute = external_files::is_absolute_path_str(raw);
    let canon_root = tokio::fs::canonicalize(&root).await.ok();
    let requested = if absolute {
        external_files::expand_tilde_path(raw)?
    } else {
        resolve_relative_in_root(canon_root.as_deref(), raw)?
    };
    let policy = {
        let data = data_dir.to_owned();
        tokio::task::spawn_blocking(move || external_files::PathPolicy::new(&data))
            .await
            .map_err(|_| denied())?
    };
    if policy.is_sensitive(&requested) {
        return Err(sensitive());
    }
    let canon = match tokio::fs::canonicalize(&requested).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let has_parent_dir = requested
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir));
            let canon_root = tokio::fs::canonicalize(&root)
                .await
                .unwrap_or_else(|_| root.clone());
            let in_root = !has_parent_dir
                && (requested.starts_with(&root) || requested.starts_with(&canon_root));
            if !absolute || in_root || (!has_parent_dir && policy.is_artifact(&requested)) {
                return Err(ErrorPayload::new(
                    ErrorCode::PathNotFound,
                    "源文件已移动或删除",
                ));
            }
            return Err(denied());
        }
        Err(err) if !absolute => {
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()));
        }
        Err(_) => return Err(denied()),
    };
    if policy.is_sensitive(&canon) {
        return Err(sensitive());
    }
    if let Some(root) = canon_root.as_deref().filter(|root| canon.starts_with(root)) {
        return Ok(ScopedFile::new(canon, Some(root)));
    }
    if !absolute {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "路径超出项目根目录范围",
        ));
    }
    if policy.is_artifact(&canon) {
        return Ok(ScopedFile::new(canon, None));
    }
    // 项目外文件仍须由本会话的 Agent 提及。
    if session_mentions_file(state, session_id, &canon).await {
        return Ok(ScopedFile::new(canon, None));
    }
    Err(denied())
}

pub(super) async fn read_workspace_file_scoped(
    state: &AppState,
    session_id: &str,
    path: &str,
) -> RpcResult {
    let scoped = match resolve_file(state, session_id, path).await {
        Ok(file) => file,
        Err(err) => return fail(err),
    };
    match state.fs.read_external_file(&scoped.path).await {
        Ok(mut file) => {
            file.path = scoped.display_path;
            ok(Reply::WorkspaceFile(file))
        }
        Err(err) => fail(err),
    }
}

pub(super) async fn read_workspace_file_chunk(
    state: &AppState,
    session_id: &str,
    path: &str,
    offset: u64,
    revision: Option<&str>,
) -> RpcResult {
    let scoped = match resolve_file(state, session_id, path).await {
        Ok(file) => file,
        Err(err) => return fail(err),
    };
    match state
        .fs
        .read_file_chunk(&scoped.path, offset, revision)
        .await
    {
        Ok(chunk) => ok(Reply::FileChunk(chunk)),
        Err(err) => fail(err),
    }
}

/// 仅采信本会话及父会话的 Agent 输出，按有界页数/字节数倒序流式滚动匹配，防止 OOM 与无界扫库。
async fn session_mentions_file(state: &AppState, session_id: &str, path: &Path) -> bool {
    let mut ids = vec![session_id.to_owned()];
    if let Ok(session) = state.sessions.get_session(session_id).await
        && let Some(pid) = session.parent_id
    {
        ids.push(pid);
    }
    agent_path_mentioned(state.store.as_ref(), &ids, path).await
}

fn trim_utf8_prefix(buf: &str, max_bytes: usize) -> &str {
    if buf.len() <= max_bytes {
        return buf;
    }
    let mut end = max_bytes;
    while end > 0 && !buf.is_char_boundary(end) {
        end -= 1;
    }
    &buf[..end]
}

async fn agent_path_mentioned(
    store: &dyn crate::storage::Store,
    session_ids: &[String],
    path: &Path,
) -> bool {
    const MAX_SCAN_PAGES: usize = 32;
    const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;
    const MAX_WINDOW_BYTES: usize = 64 * 1024;

    let path = path.to_owned();
    let Ok(mentions) =
        tokio::task::spawn_blocking(move || external_files::MentionPaths::new(&path)).await
    else {
        return false;
    };
    let overlap = mentions.max_needle_bytes().clamp(512, 8192);
    let mut total_scanned = 0usize;

    for sid in session_ids {
        let mut before = None;
        // 倒序读取流式增量，保留右侧重叠前缀拼回跨片段被截断的路径。
        let mut rolling_suffix = String::new();
        for _ in 0..MAX_SCAN_PAGES {
            if total_scanned >= MAX_SCAN_BYTES {
                break;
            }
            let Ok(events) = store.list_session_events_before(sid, before, 512).await else {
                break;
            };
            let Some(first) = events.first() else { break };
            before = Some(first.seq);
            for env in events.into_iter().rev() {
                if total_scanned >= MAX_SCAN_BYTES {
                    break;
                }
                match env.event {
                    Event::TurnStarted { .. } => {
                        if !rolling_suffix.is_empty() && mentions.matches_text(&rolling_suffix) {
                            return true;
                        }
                        rolling_suffix.clear();
                    }
                    Event::TextDelta { text } => {
                        total_scanned = total_scanned.saturating_add(text.len());
                        let mut combined = String::with_capacity(
                            text.len()
                                .saturating_add(rolling_suffix.len())
                                .min(MAX_WINDOW_BYTES + overlap),
                        );
                        combined.push_str(&text);
                        combined.push_str(&rolling_suffix);
                        if mentions.matches_text(&combined) {
                            return true;
                        }
                        rolling_suffix = trim_utf8_prefix(&combined, overlap).to_owned();
                    }
                    Event::ToolStarted { input_summary, .. } => {
                        total_scanned = total_scanned.saturating_add(input_summary.len());
                        if mentions.matches_text(&input_summary) {
                            return true;
                        }
                    }
                    Event::ToolFinished {
                        output_summary,
                        input_summary,
                        ..
                    } => {
                        total_scanned = total_scanned.saturating_add(output_summary.len());
                        if mentions.matches_text(&output_summary) {
                            return true;
                        }
                        if let Some(inp) = input_summary {
                            total_scanned = total_scanned.saturating_add(inp.len());
                            if mentions.matches_text(&inp) {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !rolling_suffix.is_empty() && mentions.matches_text(&rolling_suffix) {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;

#[cfg(test)]
mod rel_path_tests {
    use super::*;

    #[test]
    fn resolve_relative_in_root_allows_special_names_and_blocks_traversal() {
        let root = Path::new("/tmp/mesh-project");
        for ok in ["docs/v1..v2.md", "-notes.txt", ":draft.md"] {
            assert_eq!(
                resolve_relative_in_root(Some(root), ok).ok(),
                Some(root.join(ok))
            );
        }
        for bad in ["", "../etc/passwd", "a/../b", "/etc/passwd", "a\0b"] {
            let err = resolve_relative_in_root(Some(root), bad).expect_err("应拒绝越界路径");
            assert_eq!(err.code, ErrorCode::InvalidInput);
        }
    }
}
