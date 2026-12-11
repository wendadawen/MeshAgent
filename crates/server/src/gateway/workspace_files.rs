//! 文件预览、下载与单文件共享使用同一套路径授权。

use super::{fail, ok, session_root_dir};
use crate::gateway::AppState;
use crate::workspace::external_files;
use mesh_protocol::{ErrorCode, ErrorPayload, Event, Reply, RpcResult};
use std::path::{Component, Path, PathBuf};

struct ScopedFile {
    path: PathBuf,
    display_path: String,
    shared_with_write: Option<bool>,
}

impl ScopedFile {
    fn new(path: PathBuf, relative_to: Option<&Path>, shared_with_write: Option<bool>) -> Self {
        let shown = relative_to
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(&path);
        let display_path = shown.to_string_lossy().replace('\\', "/");
        Self {
            path,
            display_path,
            shared_with_write,
        }
    }
}

fn denied() -> ErrorPayload {
    ErrorPayload::new(
        ErrorCode::FileAccessDenied,
        "请打开当前项目文件、Agent 报告或由管理员授权的会话产物",
    )
}

fn sensitive() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::FileAccessDenied, "受保护的敏感凭据路径")
}

async fn resolve_file(
    state: &AppState,
    is_admin: bool,
    session_id: &str,
    path: &str,
) -> Result<ScopedFile, ErrorPayload> {
    let root = session_root_dir(state, session_id, false).await?;
    let data_dir = Path::new(&state.meta.data_dir);
    let raw = path.trim();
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
        if Path::new(raw).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "路径超出项目根目录范围",
            ));
        }
        canon_root
            .as_ref()
            .ok_or_else(|| ErrorPayload::new(ErrorCode::PathNotFound, "工作目录不存在"))?
            .join(raw)
    };
    if let Some(archive) = state
        .sessions
        .handoff_archive(session_id, &requested)
        .await?
    {
        return Ok(ScopedFile::new(archive, None, None));
    }
    // 只允许读取本项目、由会话引用的单个 Cursor 画布及配套数据文件。
    if absolute
        && let Some((target, source)) = external_files::cursor_canvas_artifact(&requested, &root)
        && (data_dir.as_os_str().is_empty()
            || !target.starts_with(
                tokio::fs::canonicalize(data_dir)
                    .await
                    .unwrap_or_else(|_| data_dir.to_path_buf()),
            ))
        && session_mentions_file(state, session_id, &source, &source.to_string_lossy()).await
    {
        return Ok(ScopedFile::new(target, None, None));
    }
    if external_files::is_sensitive_path(&requested, data_dir) {
        return Err(sensitive());
    }
    let canon = match tokio::fs::canonicalize(&requested).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !absolute
                || requested.starts_with(&root)
                || external_files::is_agent_artifact_path(&requested)
                || state
                    .store
                    .is_workspace_file_shared(session_id, &requested.to_string_lossy())
                    .await?
                || (is_admin && session_mentions_file(state, session_id, &requested, raw).await)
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
    if external_files::is_sensitive_path(&canon, data_dir) {
        return Err(sensitive());
    }
    if let Some(root) = canon_root.as_deref().filter(|root| canon.starts_with(root)) {
        return Ok(ScopedFile::new(canon, Some(root), None));
    }
    if !absolute {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "路径超出项目根目录范围",
        ));
    }
    if external_files::is_agent_artifact_path(&canon) {
        return Ok(ScopedFile::new(canon, None, None));
    }
    // 普通权限按管理员记录的规范化路径读取。会话正文和工具记录仅用于管理员定位外部文件。
    let shared = state
        .store
        .is_workspace_file_shared(session_id, &canon.to_string_lossy())
        .await?;
    if shared || (is_admin && session_mentions_file(state, session_id, &canon, raw).await) {
        return Ok(ScopedFile::new(canon, None, is_admin.then_some(shared)));
    }
    Err(denied())
}

pub(super) async fn read_workspace_file_scoped(
    state: &AppState,
    is_admin: bool,
    session_id: &str,
    path: &str,
) -> RpcResult {
    let scoped = match resolve_file(state, is_admin, session_id, path).await {
        Ok(file) => file,
        Err(err) => return fail(err),
    };
    match state.fs.read_external_file(&scoped.path).await {
        Ok(mut file) => {
            file.path = scoped.display_path;
            file.shared_with_write = scoped.shared_with_write;
            ok(Reply::WorkspaceFile(file))
        }
        Err(err) => fail(err),
    }
}

pub(super) async fn read_workspace_file_chunk(
    state: &AppState,
    is_admin: bool,
    session_id: &str,
    path: &str,
    offset: u64,
    revision: Option<&str>,
) -> RpcResult {
    let scoped = match resolve_file(state, is_admin, session_id, path).await {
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

pub(super) async fn set_workspace_file_shared(
    state: &AppState,
    is_admin: bool,
    session_id: &str,
    path: &str,
    shared: bool,
) -> RpcResult {
    if !is_admin {
        return fail(ErrorCode::Forbidden);
    }
    let scoped = match resolve_file(state, true, session_id, path).await {
        Ok(file) => file,
        Err(err) => return fail(err),
    };
    if scoped.shared_with_write.is_none() || !scoped.path.is_file() {
        return fail(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "请选择可单独授权的外部文件",
        ));
    }
    match state
        .store
        .set_workspace_file_shared(session_id, &scoped.path.to_string_lossy(), shared)
        .await
    {
        Ok(()) => ok(Reply::Ok),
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
            if external_files::is_path_mentioned_in_texts(path, raw_path, &texts) {
                return true;
            }
        }
        reversed_chunks.reverse();
        if external_files::is_path_mentioned_in_texts(path, raw_path, &[reversed_chunks.concat()]) {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
