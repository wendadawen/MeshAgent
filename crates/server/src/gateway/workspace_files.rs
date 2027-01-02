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

/// 入站文件路径与展开后路径最大字节上限，防异常超长路径放大分量拆分与软链环检测开销。
const MAX_FILE_PATH_BYTES: usize = 8192;

fn invalid_path() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::InvalidInput, "无效的文件路径")
}

/// 将绝对路径、`~/` 路径或相对会话工作目录的路径（含 `../`）统一解析为宿主机路径，并拦截敏感凭据、私钥与多跳软链环。
async fn resolve_file_with_root(
    root: &Path,
    data_dir: &Path,
    raw: &str,
) -> Result<ScopedFile, ErrorPayload> {
    if raw.is_empty() || raw.len() > MAX_FILE_PATH_BYTES || raw.contains('\0') {
        return Err(invalid_path());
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
        tokio::task::spawn_blocking(move || {
            std::sync::Arc::new(external_files::PathPolicy::new(&data))
        })
        .await
        .map_err(|_| sensitive())?
    };
    if policy.is_sensitive(&requested) {
        return Err(sensitive());
    }
    if let (Some(c_root), Some(rel_slash)) = (canon_root.as_deref(), clean_rel.as_deref()) {
        check_rel_file_ancestors(c_root, rel_slash, &policy).await?;
    } else {
        // 对包含 `..` 的相对路径与绝对路径同样执行逐跳软链环与中间敏感路径拦截，防绕过 `check_rel_file_ancestors`。
        let req_check = requested.clone();
        let policy_check = std::sync::Arc::clone(&policy);
        tokio::task::spawn_blocking(move || {
            check_arbitrary_path_symlink_loops(&req_check, &policy_check)
        })
        .await
        .map_err(|_| sensitive())??;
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

pub(in crate::gateway) async fn read_lines(
    state: &AppState,
    session_id: &str,
    path: &str,
    path_in_repo: bool,
    rev: Option<&str>,
    start: u64,
) -> Result<Reply, ErrorPayload> {
    let lines = match rev {
        Some(rev) => {
            let root = session_root_dir(state, session_id).await?;
            state
                .git
                .git_file_lines(&root, path, path_in_repo, rev, start)
                .await?
        }
        None => {
            let scoped = resolve_file(state, session_id, path).await?;
            state.fs.read_file_lines(&scoped.path, start).await?
        }
    };
    Ok(Reply::FileLines(lines))
}

pub(super) async fn read_workspace_file_chunk(
    state: &AppState,
    session_id: &str,
    path: &str,
    offset: u64,
    revision: Option<&str>,
) -> Result<Reply, ErrorPayload> {
    let scoped = resolve_file(state, session_id, path).await?;
    let mut chunk = state
        .fs
        .read_file_chunk(&scoped.path, offset, revision)
        .await?;
    if let Some(name) = Path::new(&scoped.display_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
    {
        chunk.file_name = name.to_owned();
    }
    Ok(Reply::FileChunk(chunk))
}

/// 逐分量展开路径并跟踪符号链接跳转，拦截多跳软链环与中间经过的敏感凭据目录。
/// `active_links` 采用栈帧语义：进入符号链接时入栈、展开完其目标后弹出，避免合法 `..` 重访共享软链目录（如 `/tmp`）误报成环。
fn check_arbitrary_path_symlink_loops(
    requested: &Path,
    policy: &external_files::PathPolicy,
) -> Result<(), ErrorPayload> {
    use std::collections::HashSet;
    use std::path::Component;

    enum Step {
        Part(std::ffi::OsString),
        ExitLink(PathBuf),
    }

    if requested.as_os_str().len() > MAX_FILE_PATH_BYTES {
        return Err(invalid_path());
    }
    const MAX_SYMLINK_HOPS: usize = 40;
    let mut current = PathBuf::new();
    let mut hops = 0usize;
    let mut active_links: HashSet<PathBuf> = HashSet::new();
    let mut remaining: Vec<Step> = requested
        .components()
        .map(|c| Step::Part(c.as_os_str().to_owned()))
        .collect();
    remaining.reverse();

    while let Some(step) = remaining.pop() {
        let part = match step {
            Step::ExitLink(link_path) => {
                active_links.remove(&link_path);
                continue;
            }
            Step::Part(part) => part,
        };
        let p = Path::new(&part);
        if part == std::ffi::OsStr::new("/") {
            current = PathBuf::from("/");
            continue;
        }
        if p.components().count() == 1
            && matches!(p.components().next(), Some(Component::Prefix(_)))
        {
            current.push(p);
            continue;
        }
        if part == std::ffi::OsStr::new(".") {
            continue;
        }
        if part == std::ffi::OsStr::new("..") {
            current.pop();
            continue;
        }
        current.push(&part);
        if !policy.may_traverse(&current) {
            return Err(sensitive());
        }
        let Ok(meta) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        hops += 1;
        if hops > MAX_SYMLINK_HOPS || !active_links.insert(current.clone()) {
            return Err(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "检测到软链循环或跳转层级过深",
            ));
        }
        let link_path = current.clone();
        let target = std::fs::read_link(&current)
            .map_err(|err| ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()))?;
        if target.is_absolute() {
            current.clear();
        } else {
            current.pop();
        }
        remaining.push(Step::ExitLink(link_path));
        let mut target_parts: Vec<Step> = target
            .components()
            .map(|c| Step::Part(c.as_os_str().to_owned()))
            .collect();
        target_parts.reverse();
        remaining.extend(target_parts);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_support::TestDir;

    #[tokio::test]
    async fn resolve_file_allows_relative_parent_external_and_symlink_but_blocks_secrets()
    -> Result<(), Box<dyn std::error::Error>> {
        let root_dir = TestDir::new("gw-files");
        let root = root_dir.path();
        let project = root.join("workspace/demo");
        let external = root.join("shared");
        let data_dir = root.join("hub-data");
        tokio::fs::create_dir_all(&project).await?;
        tokio::fs::create_dir_all(&external).await?;
        tokio::fs::create_dir_all(data_dir.join("secrets")).await?;

        tokio::fs::write(project.join("main.rs"), "fn main() {}\n").await?;
        tokio::fs::write(project.join(".env"), "TOKEN=secret").await?;
        tokio::fs::write(external.join("p900_exec.py"), "print('ok')\n").await?;
        tokio::fs::write(external.join("id_ed25519"), "PRIVATE KEY").await?;
        tokio::fs::write(data_dir.join("secrets/hub.key"), "hub-secret").await?;

        // 1. 项目内相对路径返回相对展示名
        let inside = resolve_file_with_root(&project, &data_dir, "main.rs")
            .await
            .map_err(|e| e.detail)?;
        assert_eq!(inside.display_path, "main.rs");

        // 2. 跨目录相对路径 `../../shared/p900_exec.py` 正常解析放行，展示为规范化绝对路径
        let parent_rel = resolve_file_with_root(&project, &data_dir, "../../shared/p900_exec.py")
            .await
            .map_err(|e| e.detail)?;
        assert!(parent_rel.display_path.ends_with("/shared/p900_exec.py"));

        // 3. 绝对路径直接放行
        let abs_raw = external.join("p900_exec.py").to_string_lossy().into_owned();
        let abs_ok = resolve_file_with_root(&project, &data_dir, &abs_raw)
            .await
            .map_err(|e| e.detail)?;
        assert_eq!(abs_ok.path, parent_rel.path);

        // 4. 指向项目外用户文件（含 .env 与私钥）的软链与路径全部放行；指向 Hub 内部运行态或软链环一律拦截
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(external.join("p900_exec.py"), project.join("ext-link.py"))?;
            std::os::unix::fs::symlink(&external, project.join(".agents"))?;
            std::os::unix::fs::symlink(
                data_dir.join("secrets/hub.key"),
                project.join("hub-link.txt"),
            )?;
            let sym_ok = resolve_file_with_root(&project, &data_dir, "ext-link.py")
                .await
                .map_err(|e| e.detail)?;
            assert_eq!(sym_ok.path, parent_rel.path);
            assert_eq!(sym_ok.display_path, "ext-link.py");

            let dir_sym_ok = resolve_file_with_root(&project, &data_dir, ".agents/p900_exec.py")
                .await
                .map_err(|e| e.detail)?;
            assert_eq!(dir_sym_ok.path, parent_rel.path);
            assert_eq!(dir_sym_ok.display_path, ".agents/p900_exec.py");

            let sym_err = resolve_file_with_root(&project, &data_dir, "hub-link.txt")
                .await
                .err()
                .ok_or("指向 Hub 内部密钥的软链必须被拦截")?;
            assert_eq!(sym_err.code, ErrorCode::FileAccessDenied);

            tokio::fs::create_dir_all(project.join("loop_a")).await?;
            tokio::fs::create_dir_all(project.join("loop_b")).await?;
            tokio::fs::write(project.join("loop_a/note.md"), "ok").await?;
            std::os::unix::fs::symlink("../loop_b", project.join("loop_a/to_b"))?;
            std::os::unix::fs::symlink("../loop_a", project.join("loop_b/to_a"))?;
            let loop_err = resolve_file_with_root(&project, &data_dir, "loop_a/to_b/to_a/note.md")
                .await
                .err()
                .ok_or("多跳互指目录软链环必须被拦截")?;
            assert_eq!(loop_err.code, ErrorCode::InvalidInput);
        }

        for allowed in [".env", "../../shared/id_ed25519"] {
            resolve_file_with_root(&project, &data_dir, allowed)
                .await
                .map_err(|e| format!("用户文件应放行 {allowed}: {}", e.detail))?;
        }

        let hub_err = resolve_file_with_root(&project, &data_dir, "../../hub-data/secrets/hub.key")
            .await
            .err()
            .ok_or("Hub 内部路径必须被拦截")?;
        assert_eq!(hub_err.code, ErrorCode::FileAccessDenied);

        let oversized = "a".repeat(MAX_FILE_PATH_BYTES + 1);
        for invalid in ["", "a\0b", oversized.as_str()] {
            let err = resolve_file_with_root(&project, &data_dir, invalid)
                .await
                .err()
                .ok_or_else(|| format!("非法路径必须被拒绝: {invalid:?}"))?;
            assert_eq!(err.code, ErrorCode::InvalidInput);
        }
        Ok(())
    }
}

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

        let sandbox = data.join("sessions/other/workspace");
        tokio::fs::create_dir_all(&sandbox).await?;
        let doc = sandbox.join("示例 文件.md");
        tokio::fs::write(&doc, "ok").await?;
        let absolute = resolve_file_with_root(&sandbox, &data, doc.to_str().unwrap())
            .await
            .map_err(|e| e.detail)?;
        assert_eq!(absolute.path, std::fs::canonicalize(&doc)?);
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
            let scoped = resolve_file_with_root(&project, &data, alias)
                .await
                .map_err(|e| e.detail)?;
            let fs = crate::workspace::LocalFileSystem::with_data_dir(data.clone());
            assert!(matches!(
                fs.read_external_file(&scoped.path).await,
                Err(crate::workspace::WorkspaceError::FileAccessDenied(_))
            ));
            assert!(matches!(
                fs.read_file_chunk(&scoped.path, 0, None).await,
                Err(crate::workspace::WorkspaceError::FileAccessDenied(_))
            ));
        }
        // 多跳软链环经 `..` 相对路径与绝对路径均必须被拦截（V50-881）。
        let loop_a = project.join("loop_a");
        let loop_b = project.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a)?;
        std::os::unix::fs::symlink(&loop_a, &loop_b)?;
        for bad in [
            "../project/loop_a/file.txt",
            loop_a.join("file.txt").to_string_lossy().as_ref(),
        ] {
            let err = resolve_file_with_root(&project, &data, bad)
                .await
                .err()
                .ok_or_else(|| format!("软链环 {bad} 必须被拦截"))?;
            assert_eq!(err.code, ErrorCode::FileAccessDenied);
        }

        // 合法 `..` 重访同一非成环软链目录（如 macOS `/tmp -> /private/tmp`）不得误报为软链环。
        let real_sub = base.join("real_sub");
        let alias_sub = base.join("alias_sub");
        tokio::fs::create_dir_all(real_sub.join("nested")).await?;
        tokio::fs::write(real_sub.join("ok.txt"), "hello").await?;
        std::os::unix::fs::symlink(&real_sub, &alias_sub)?;
        let revisit = alias_sub
            .join("nested/../../alias_sub/ok.txt")
            .to_string_lossy()
            .into_owned();
        let ok = resolve_file_with_root(&project, &data, &revisit)
            .await
            .map_err(|e| format!("合法重访软链目录不应误报成环: {}", e.detail))?;
        assert!(ok.path.ends_with("ok.txt"));
        Ok(())
    }
}
