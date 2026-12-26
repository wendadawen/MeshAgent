//! 文件预览与下载使用同一套路径安全校验：已配对用户可只读浏览宿主机普通文件，硬拦截敏感凭据与 Hub 内部状态。

use super::session_root_dir;
use crate::gateway::AppState;
use crate::workspace::external_files;
use crate::workspace::files::{check_rel_file_ancestors, ensure_safe_rel_path, to_slash_path};
use mesh_protocol::{ErrorCode, ErrorPayload, Reply};
use std::path::{Path, PathBuf};

struct ScopedFile {
    path: PathBuf,
    display_path: String,
    workspace_root: Option<PathBuf>,
}

impl ScopedFile {
    fn new(path: PathBuf, relative_to: Option<&Path>, clean_rel_display: Option<String>) -> Self {
        let display_path = match clean_rel_display {
            Some(rel) => rel,
            None => {
                let shown = relative_to
                    .and_then(|root| path.strip_prefix(root).ok())
                    .unwrap_or(&path);
                external_files::normalize_display_path(shown)
            }
        };
        Self {
            path,
            display_path,
            workspace_root: relative_to.map(Path::to_path_buf),
        }
    }
}

fn sensitive() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::FileAccessDenied, "受保护的敏感凭据路径")
}

/// 将绝对路径、`~/` 路径或相对会话工作目录的路径（含 `../`）统一解析为宿主机路径，并拦截敏感凭据、私钥与多跳软链环。
async fn resolve_file_with_root(
    root: &Path,
    data_dir: &Path,
    raw: &str,
) -> Result<ScopedFile, ErrorPayload> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "无效的文件路径"));
    }
    let absolute = external_files::is_absolute_path_str(raw);
    let clean_rel = (!absolute)
        .then(|| ensure_safe_rel_path(raw).ok())
        .flatten()
        .and_then(|rel| to_slash_path(Path::new(rel)))
        .filter(|s| !s.is_empty());
    let canon_root = tokio::fs::canonicalize(root).await.ok();
    let requested = if absolute {
        external_files::expand_tilde_path(raw)?
    } else {
        canon_root
            .as_deref()
            .ok_or_else(|| ErrorPayload::new(ErrorCode::PathNotFound, "工作目录不存在"))?
            .join(raw)
    };
    let policy = {
        let data = data_dir.to_owned();
        tokio::task::spawn_blocking(move || external_files::PathPolicy::new(&data))
            .await
            .map_err(|_| sensitive())?
    };
    if policy.is_sensitive(&requested) {
        return Err(sensitive());
    }
    if let (Some(c_root), Some(rel_slash)) = (canon_root.as_deref(), clean_rel.as_deref()) {
        check_rel_file_ancestors(c_root, rel_slash, &policy).await?;
    }
    let canon = match tokio::fs::canonicalize(&requested).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ErrorPayload::new(
                ErrorCode::PathNotFound,
                "源文件已移动或删除",
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "系统无权读取该文件",
            ));
        }
        Err(err) => {
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()));
        }
    };
    if policy.is_sensitive(&canon) {
        return Err(sensitive());
    }
    // 复核规范目标的底层 inode（nlink > 1 时扫描 data_dir 敏感目录），阻断同 UID 硬链接窃取 Hub 密钥或数据库。
    let canon_check = canon.clone();
    let hardlink_sensitive = tokio::task::spawn_blocking(move || {
        let meta = std::fs::symlink_metadata(&canon_check)?;
        Ok::<bool, std::io::Error>(
            !meta.file_type().is_symlink() && meta.is_file() && policy.is_sensitive_inode(&meta),
        )
    })
    .await
    .map_err(|_| sensitive())?;
    match hardlink_sensitive {
        Ok(true) => return Err(sensitive()),
        Ok(false) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ErrorPayload::new(
                ErrorCode::PathNotFound,
                "源文件已移动或删除",
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "系统无权读取该文件",
            ));
        }
        Err(err) => {
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()));
        }
    }
    let inside_root = canon_root.as_deref().filter(|r| canon.starts_with(r));
    Ok(ScopedFile::new(canon, inside_root, clean_rel))
}

async fn resolve_file(
    state: &AppState,
    session_id: &str,
    raw: &str,
) -> Result<ScopedFile, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    resolve_file_with_root(&root, Path::new(&state.meta.data_dir), raw).await
}

pub(super) async fn read_workspace_file_scoped(
    state: &AppState,
    session_id: &str,
    path: &str,
) -> Result<Reply, ErrorPayload> {
    let scoped = resolve_file(state, session_id, path).await?;
    let mut file = state.fs.read_external_file(&scoped.path).await?;
    file.path = scoped.display_path;
    if let Some(root) = scoped.workspace_root.as_deref() {
        state
            .fs
            .annotate_file_git_status(root, &scoped.path, &mut file)
            .await;
    }
    Ok(Reply::WorkspaceFile(file))
}

pub(super) async fn read_workspace_file_chunk(
    state: &AppState,
    session_id: &str,
    path: &str,
    offset: u64,
    revision: Option<&str>,
) -> Result<Reply, ErrorPayload> {
    let scoped = resolve_file(state, session_id, path).await?;
    let chunk = state
        .fs
        .read_file_chunk(&scoped.path, offset, revision)
        .await?;
    Ok(Reply::FileChunk(chunk))
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
mod hardlink_tests {
    use super::*;
    use crate::workspace::test_support::TestDir;

    #[tokio::test]
    async fn resolve_file_blocks_hardlinks_to_hub_secrets_db_and_logs()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = TestDir::new("gw-hardlink");
        let project = base.join("project");
        let data = base.join("hub-data");
        tokio::fs::create_dir_all(&project).await?;
        tokio::fs::create_dir_all(data.join("secrets")).await?;
        tokio::fs::create_dir_all(data.join("runtime/bg-tokens")).await?;
        tokio::fs::create_dir_all(data.join("sessions/other")).await?;

        let targets = [
            (
                "noise.key",
                data.join("secrets/noise.key"),
                "NOISE_PRIV_44B",
            ),
            ("hub.key", data.join("secrets/hub.key"), "HUB_KEY_SECRET"),
            ("db.txt", data.join("mesh.db"), "SQLITE_SECRET"),
            ("log.txt", data.join("server.log"), "HUB_LOG_SECRET"),
            ("tok.txt", data.join("runtime/bg-tokens/s1.token"), "BG_TOK"),
            ("hand.md", data.join("sessions/other/handoff-raw.md"), "RAW"),
        ];
        for (alias, real, content) in targets {
            tokio::fs::write(&real, content).await?;
            std::fs::hard_link(&real, project.join(alias))?;
            let err = resolve_file_with_root(&project, &data, alias)
                .await
                .err()
                .ok_or_else(|| format!("硬链接到 {alias} 必须被拦截"))?;
            assert_eq!(err.code, ErrorCode::FileAccessDenied);
        }
        Ok(())
    }
}
