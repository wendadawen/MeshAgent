//! 工作区外部文件的只读授权与历史产物定位。
use super::{fail, ok, session_root_dir};
use crate::gateway::AppState;
use crate::workspace::external_files;
use mesh_protocol::{ErrorCode, ErrorPayload, Event, Reply, RpcResult};
use std::path::Path;

/// 统一处理工作区文件与受控项目外文件只读预览：
/// 1. 相对路径统一先去首尾空白再做规范化与越界/敏感凭据硬拦截（失败即拒，绝不放行）；
/// 2. 绝对/主目录路径：保护敏感文件，允许项目内文件、受控产物目录及管理员会话引用的外部文件。
/// 3. Cursor 画布仅允许管理员读取本项目已引用的源文件及对应数据文件。
pub(super) async fn read_workspace_file_scoped(
    state: &AppState,
    is_admin: bool,
    session_id: &str,
    path: &str,
) -> RpcResult {
    let root = match session_root_dir(state, session_id, false).await {
        Ok(dir) => dir,
        Err(err) => return fail(err),
    };
    let data_dir = Path::new(&state.meta.data_dir);
    let trimmed = path.trim();
    if !external_files::is_absolute_path_str(trimmed) {
        let rel = trimmed.trim_start_matches('/');
        if rel.is_empty() {
            return fail(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "文件路径不能为空",
            ));
        }
        if Path::new(rel).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            return fail(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("禁止越界访问路径: {rel}"),
            ));
        }
        let Ok(canon_root) = tokio::fs::canonicalize(&root).await else {
            return fail(ErrorPayload::new(ErrorCode::NotFound, "工作目录不存在"));
        };
        let canon = match tokio::fs::canonicalize(canon_root.join(rel)).await {
            Ok(p) => p,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return fail(ErrorPayload::new(ErrorCode::NotFound, rel));
            }
            Err(err) => {
                return fail(ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()));
            }
        };
        if !canon.starts_with(&canon_root) {
            return fail(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("路径超出项目根目录范围: {rel}"),
            ));
        }
        if external_files::is_sensitive_path(&canon, data_dir) {
            return fail(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "禁止预览受保护的敏感凭据路径",
            ));
        }
        return match state.fs.read_file(&root, rel).await {
            Ok(file) => ok(Reply::WorkspaceFile(file)),
            Err(err) => fail(err),
        };
    }

    let expanded = match external_files::expand_tilde_path(trimmed) {
        Ok(p) => p,
        Err(err) => return fail(err),
    };
    // 编辑器内部画布属于独立的、按项目及会话引用鉴权的只读产物。
    if is_admin
        && let Some((target, source)) = external_files::cursor_canvas_artifact(&expanded, &root)
        && (data_dir.as_os_str().is_empty()
            || !target.starts_with(
                tokio::fs::canonicalize(data_dir)
                    .await
                    .unwrap_or_else(|_| data_dir.to_path_buf()),
            ))
        && session_mentions_file(state, session_id, &source, &source.to_string_lossy()).await
    {
        return match state.fs.read_external_file(&target).await {
            Ok(file) => ok(Reply::WorkspaceFile(file)),
            Err(err) => fail(err),
        };
    }
    if external_files::is_sensitive_path(&expanded, data_dir) {
        return fail(ErrorPayload::new(
            ErrorCode::FileAccessDenied,
            if trimmed.to_ascii_lowercase().ends_with(".canvas.tsx") {
                "画布位于受保护的编辑器内部目录，请让生成画布的 Agent 将单个画布文件导出到当前项目目录后预览"
            } else {
                "禁止预览受保护的敏感凭据路径"
            },
        ));
    }
    let canon = match tokio::fs::canonicalize(&expanded).await {
        Ok(p) => p,
        Err(err) => {
            // 已授权引用的文件被删除或移动时，准确提示文件状态。
            let known = expanded.starts_with(&root)
                || external_files::is_agent_artifact_path(&expanded)
                || (is_admin && session_mentions_file(state, session_id, &expanded, trimmed).await);
            if known && err.kind() == std::io::ErrorKind::NotFound {
                return fail(ErrorPayload::new(
                    ErrorCode::PathNotFound,
                    "源文件已移动或删除",
                ));
            }
            return fail(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "仅允许预览当前项目目录、Agent 报告目录或本会话中提及的文件",
            ));
        }
    };
    if external_files::is_sensitive_path(&canon, data_dir) {
        return fail(ErrorPayload::new(
            ErrorCode::FileAccessDenied,
            "禁止预览受保护的敏感凭据路径",
        ));
    }
    if let Ok(canon_root) = tokio::fs::canonicalize(&root).await
        && let Ok(rel) = canon.strip_prefix(&canon_root)
    {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        return match state.fs.read_file(&root, &rel_str).await {
            Ok(file) => ok(Reply::WorkspaceFile(file)),
            Err(err) => fail(err),
        };
    }

    // 非管理员仅允许访问工作区内文件或受控 Agent 产物目录，严禁借免审工具/文本提及越狱读取宿主机任意文件。
    let allowed = if external_files::is_agent_artifact_path(&canon) {
        true
    } else if is_admin {
        session_mentions_file(state, session_id, &canon, trimmed).await
    } else {
        false
    };
    if !allowed {
        return fail(ErrorPayload::new(
            ErrorCode::FileAccessDenied,
            "仅允许预览当前项目目录、Agent 报告目录或本会话中提及的文件",
        ));
    }
    match state.fs.read_external_file(&canon).await {
        Ok(file) => ok(Reply::WorkspaceFile(file)),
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
