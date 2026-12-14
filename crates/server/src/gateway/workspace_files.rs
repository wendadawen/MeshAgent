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
    let (policy, canvas) = {
        let data = data_dir.to_owned();
        let project = root.clone();
        let path = requested.clone();
        tokio::task::spawn_blocking(move || {
            let policy = external_files::PathPolicy::new(&data);
            let canvas = absolute
                .then(|| external_files::cursor_canvas_artifact(&path, &project))
                .flatten();
            (policy, canvas)
        })
        .await
        .map_err(|_| denied())?
    };
    // 只允许读取本项目、由会话引用的单个 Cursor 画布及配套数据文件。
    if let Some((target, source)) = canvas
        && let Some(source_str) = source.to_str()
        && target.to_str().is_some()
        && (data_dir.as_os_str().is_empty()
            || !target.starts_with(
                tokio::fs::canonicalize(data_dir)
                    .await
                    .unwrap_or_else(|_| data_dir.to_owned()),
            ))
        && session_mentions_file(state, session_id, &source, source_str).await
    {
        return Ok(ScopedFile::new(target, None));
    }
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
            if !absolute
                || in_root
                || (!has_parent_dir && policy.is_artifact(&requested))
                || session_mentions_file(state, session_id, &requested, raw).await
            {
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
    if session_mentions_file(state, session_id, &canon, raw).await {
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

/// 仅采信本会话及父会话的 Agent 输出，按历史游标逐页查找，避免旧产物链接随事件增多失效。
async fn session_mentions_file(
    state: &AppState,
    session_id: &str,
    path: &Path,
    raw_path: &str,
) -> bool {
    let mut ids = vec![session_id.to_owned()];
    if let Ok(session) = state.sessions.get_session(session_id).await
        && let Some(pid) = session.parent_id
    {
        ids.push(pid);
    }
    agent_path_mentioned(state.store.as_ref(), &ids, path, raw_path).await
}

async fn agent_path_mentioned(
    store: &dyn crate::storage::Store,
    session_ids: &[String],
    path: &Path,
    raw_path: &str,
) -> bool {
    let (path, raw_path) = (path.to_owned(), raw_path.to_owned());
    let Ok(mentions) =
        tokio::task::spawn_blocking(move || external_files::MentionPaths::new(&path, &raw_path))
            .await
    else {
        return false;
    };
    for sid in session_ids {
        let mut before = None;
        let mut reversed_chunks = Vec::new();
        loop {
            let Ok(events) = store.list_session_events_before(sid, before, 512).await else {
                break;
            };
            let Some(first) = events.first() else { break };
            before = Some(first.seq);
            let mut texts = Vec::new();
            // 倒序扫描可尽早找到近期链接。跨分页的流式文本在回合边界重新拼接。
            for env in events.into_iter().rev() {
                match env.event {
                    Event::TurnStarted { .. } => {
                        reversed_chunks.reverse();
                        texts.push(reversed_chunks.concat());
                        reversed_chunks.clear();
                    }
                    Event::TextDelta { text } => reversed_chunks.push(text),
                    Event::ToolStarted { input_summary, .. } => texts.push(input_summary),
                    Event::ToolFinished {
                        output_summary,
                        input_summary,
                        ..
                    } => {
                        texts.push(output_summary);
                        texts.extend(input_summary);
                    }
                    _ => {}
                }
            }
            if mentions.matches(&texts) {
                return true;
            }
        }
        reversed_chunks.reverse();
        if mentions.matches(&[reversed_chunks.concat()]) {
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
