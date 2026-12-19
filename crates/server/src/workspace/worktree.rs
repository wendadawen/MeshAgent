//! 按需会话级 Git Worktree 管理：统一收口至 `<main_repo>/.meshagent-worktrees/<slug>` 受管目录，
//! 严格校验路径边界与脏改动拒删保护，绝不触碰用户手建目录或未提交代码。

use std::path::{Path, PathBuf};

use mesh_protocol::WorktreeInfo;

use super::git::{resolve_repo_root, run_git_io, run_git_stdout as run_git};
use super::git_graph::validate_ref_name;
use super::traits::WorkspaceError;

const MANAGED_DIR_NAME: &str = ".meshagent-worktrees";
const WORKTREE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 解析主仓库工作区根目录（即使传入的是某个 linked worktree，也返回主仓库路径）。
async fn resolve_main_repo_root(dir: &Path) -> Result<PathBuf, WorkspaceError> {
    let Some(repo_root) = resolve_repo_root(dir).await? else {
        return Err(WorkspaceError::Git("当前目录不是 Git 仓库".into()));
    };
    let out = run_git(&repo_root, &["worktree", "list", "--porcelain"]).await?;
    for line in out.lines() {
        if let Some(wt) = line.strip_prefix("worktree ") {
            let trimmed = wt.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                return Ok(std::fs::canonicalize(&path).unwrap_or(path));
            }
        }
    }
    Ok(std::fs::canonicalize(&repo_root).unwrap_or(repo_root))
}

/// 将受管目录写入 `<git-common-dir>/info/exclude`（幂等），避免污染仓库 `.gitignore` 与 `git status`。
async fn ensure_excluded(main_repo: &Path) {
    const MAX_EXCLUDE_BYTES: u64 = 256 * 1024;
    let Ok(out) = run_git(main_repo, &["rev-parse", "--git-common-dir"]).await else {
        return;
    };
    let raw = out.trim();
    if raw.is_empty() {
        return;
    }
    let common_dir = {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            main_repo.join(p)
        }
    };
    let entry = format!("{MANAGED_DIR_NAME}/");
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::{Error, ErrorKind, Write};
        let common_meta = std::fs::symlink_metadata(&common_dir)?;
        if common_meta.file_type().is_symlink() || !common_meta.is_dir() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "git common dir 为符号链接或非目录",
            ));
        }
        let info_dir = common_dir.join("info");
        crate::workspace::private_fs::ensure_real_dir(&info_dir, false)?;
        let exclude_path = info_dir.join("exclude");
        let current = match std::fs::symlink_metadata(&exclude_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "info/exclude 为符号链接或非普通文件",
                    ));
                }
                if meta.len() > MAX_EXCLUDE_BYTES {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "info/exclude 超过大小上限",
                    ));
                }
                std::fs::read_to_string(&exclude_path)?
            }
            Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err),
        };
        if current
            .lines()
            .any(|l| l.trim() == entry || l.trim() == MANAGED_DIR_NAME)
        {
            return Ok(());
        }
        let mut updated = current;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(&entry);
        updated.push('\n');
        let tmp_path = info_dir.join(format!(".exclude.{}.tmp", uuid::Uuid::new_v4().simple()));
        let write_res = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(updated.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp_path, &exclude_path)
        })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_res
    })
    .await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(repo = %main_repo.display(), %err, "更新 info/exclude 失败"),
        Err(err) => {
            tracing::warn!(repo = %main_repo.display(), %err, "更新 info/exclude 阻塞任务异常")
        }
    }
}

/// 校验并规范化分支名，同时生成安全的扁平目录 slug（阻断 `..` 与路径穿越）。
fn sanitize_branch_and_slug(raw: Option<&str>) -> Result<(String, String), WorkspaceError> {
    let candidate = match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => name.to_owned(),
        None => {
            let short = uuid::Uuid::new_v4().simple().to_string();
            format!("wt-{}", &short[..8])
        }
    };
    let validated = validate_ref_name(&candidate)?;
    if validated.starts_with('/')
        || validated.ends_with('/')
        || validated.ends_with(".lock")
        || validated.contains('\\')
        || validated.contains(':')
        || validated.contains('~')
        || validated.contains('^')
        || validated.contains('?')
        || validated.contains('*')
        || validated.contains('[')
        || !validated
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.'))
    {
        return Err(WorkspaceError::InvalidPath(format!(
            "分支名包含不支持的字符: {candidate}"
        )));
    }
    let slug: String = validated
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() || slug == "." || slug == ".." {
        return Err(WorkspaceError::InvalidPath(format!(
            "无效的 Worktree 目录名: {candidate}"
        )));
    }
    Ok((validated.to_owned(), slug))
}

/// 判断规范化路径是否严格位于受管 Worktree 根目录（`<main_repo>/.meshagent-worktrees`）的直接子目录内。
/// 显式拒绝 `.meshagent-worktrees` 为软链，阻断外部手建 Worktree 被误标为受管目录。
pub(super) fn is_inside_managed_dir(main_repo: &Path, candidate: &Path) -> bool {
    let managed_dir = main_repo.join(MANAGED_DIR_NAME);
    let Ok(managed_meta) = std::fs::symlink_metadata(&managed_dir) else {
        return false;
    };
    if managed_meta.file_type().is_symlink() || !managed_meta.is_dir() {
        return false;
    }
    let Ok(canon_main) = std::fs::canonicalize(main_repo) else {
        return false;
    };
    let Ok(canon_managed) = std::fs::canonicalize(&managed_dir) else {
        return false;
    };
    if canon_managed != canon_main.join(MANAGED_DIR_NAME) {
        return false;
    }
    let Ok(cand_meta) = std::fs::symlink_metadata(candidate) else {
        return false;
    };
    if cand_meta.file_type().is_symlink() {
        return false;
    }
    let Ok(canon_cand) = std::fs::canonicalize(candidate) else {
        return false;
    };
    canon_cand != canon_managed
        && canon_cand.starts_with(&canon_managed)
        && canon_cand.parent() == Some(canon_managed.as_path())
}

fn count_active_sessions(
    wt_path: &Path,
    excluded_subtree: Option<&Path>,
    active_session_cwds: &[String],
) -> u32 {
    let canon_wt = std::fs::canonicalize(wt_path).unwrap_or_else(|_| wt_path.to_path_buf());
    let canon_excluded =
        excluded_subtree.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    active_session_cwds
        .iter()
        .filter(|cwd| {
            let p = Path::new(cwd.as_str());
            let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let in_wt = canon == canon_wt || canon.starts_with(&canon_wt);
            if !in_wt {
                return false;
            }
            if let Some(excluded) = &canon_excluded
                && (canon == *excluded || canon.starts_with(excluded))
            {
                return false;
            }
            true
        })
        .count() as u32
}

async fn is_worktree_dirty(wt_path: &Path) -> bool {
    // 显式传入 status.showUntrackedFiles=normal，避免全局 git config 隐蔽未跟踪文件。
    let Ok(out) = run_git_io(
        wt_path,
        &[
            "-c",
            "status.showUntrackedFiles=normal",
            "status",
            "--porcelain",
        ],
        None,
        WORKTREE_TIMEOUT,
    )
    .await
    else {
        // 读取状态失败时按脏处理，宁可拒删也绝不误删。
        return true;
    };
    !out.ok || !out.stdout.trim().is_empty()
}

struct ParsedWorktree {
    path: PathBuf,
    head_sha: Option<String>,
    branch: Option<String>,
}

fn parse_worktree_list(stdout: &str) -> Vec<ParsedWorktree> {
    let mut items = Vec::new();
    let mut cur: Option<ParsedWorktree> = None;
    for line in stdout.lines() {
        if line.trim().is_empty() {
            if let Some(item) = cur.take() {
                items.push(item);
            }
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("worktree ") {
            if let Some(item) = cur.take() {
                items.push(item);
            }
            cur = Some(ParsedWorktree {
                path: PathBuf::from(raw_path.trim()),
                head_sha: None,
                branch: None,
            });
        } else if let Some(sha) = line.strip_prefix("HEAD ") {
            if let Some(item) = cur.as_mut() {
                let s = sha.trim();
                if !s.is_empty() {
                    item.head_sha = Some(s.chars().take(12).collect());
                }
            }
        } else if let Some(branch_ref) = line.strip_prefix("branch ")
            && let Some(item) = cur.as_mut()
        {
            let b = branch_ref.trim();
            item.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
        }
    }
    if let Some(item) = cur {
        items.push(item);
    }
    items
}

/// 列出当前仓库关联的全部 Worktree（含托管标记、脏状态与活跃会话引用数）。
pub(super) async fn list_worktrees(
    dir: &Path,
    active_session_cwds: &[String],
) -> Result<Vec<WorktreeInfo>, WorkspaceError> {
    let main_repo = resolve_main_repo_root(dir).await?;
    let managed_dir = main_repo.join(MANAGED_DIR_NAME);
    let out = run_git(&main_repo, &["worktree", "list", "--porcelain"]).await?;
    let parsed = parse_worktree_list(&out);
    let mut results = Vec::with_capacity(parsed.len());
    for (idx, item) in parsed.into_iter().enumerate() {
        let canon = std::fs::canonicalize(&item.path).unwrap_or_else(|_| item.path.clone());
        let is_main = idx == 0 || canon == main_repo;
        let is_managed = !is_main && is_inside_managed_dir(&main_repo, &item.path);
        let dirty = if canon.is_dir() {
            is_worktree_dirty(&canon).await
        } else {
            false
        };
        let excluded = is_main.then_some(managed_dir.as_path());
        let active_sessions = count_active_sessions(&canon, excluded, active_session_cwds);
        results.push(WorktreeInfo {
            path: canon.to_string_lossy().into_owned(),
            branch: item.branch,
            head_sha: item.head_sha,
            is_main,
            is_managed,
            dirty,
            active_sessions,
        });
    }
    Ok(results)
}

/// 在受管目录 `<main_repo>/.meshagent-worktrees/<slug>` 按需创建独立 Worktree 与新分支。
pub(super) async fn create_worktree(
    dir: &Path,
    branch_name: Option<&str>,
    base_ref: Option<&str>,
) -> Result<WorktreeInfo, WorkspaceError> {
    let main_repo = resolve_main_repo_root(dir).await?;
    let (branch, slug) = sanitize_branch_and_slug(branch_name)?;
    let start_ref = match base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => validate_ref_name(b)?.to_owned(),
        None => "HEAD".to_owned(),
    };
    let managed_dir = main_repo.join(MANAGED_DIR_NAME);
    if let Ok(meta) = tokio::fs::symlink_metadata(&managed_dir).await
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(WorkspaceError::InvalidPath(
            "Worktree 托管目录不可为软链接或非目录".into(),
        ));
    }
    tokio::fs::create_dir_all(&managed_dir)
        .await
        .map_err(|err| WorkspaceError::Io(format!("创建 Worktree 托管目录失败: {err}")))?;
    let canon_managed = tokio::fs::canonicalize(&managed_dir)
        .await
        .map_err(|err| WorkspaceError::Io(format!("规范化 Worktree 托管目录失败: {err}")))?;
    if canon_managed != main_repo.join(MANAGED_DIR_NAME) {
        return Err(WorkspaceError::InvalidPath(
            "Worktree 托管目录越出仓库根目录".into(),
        ));
    }
    ensure_excluded(&main_repo).await;

    let target = canon_managed.join(&slug);
    if target.exists() {
        return Err(WorkspaceError::InvalidPath(format!(
            "Worktree 目标目录已存在: {slug}"
        )));
    }
    let target_str = target
        .to_str()
        .ok_or_else(|| WorkspaceError::InvalidPath("Worktree 路径不是 UTF-8".into()))?;
    let out = run_git_io(
        &main_repo,
        &["worktree", "add", "-b", &branch, target_str, &start_ref],
        None,
        WORKTREE_TIMEOUT,
    )
    .await?;
    if !out.ok {
        let msg = out.stderr.trim();
        return Err(WorkspaceError::Git(if msg.is_empty() {
            "创建 Worktree 失败".into()
        } else {
            msg.to_owned()
        }));
    }
    let canon_target = std::fs::canonicalize(&target).unwrap_or(target);
    let head_sha = run_git(&canon_target, &["rev-parse", "--short=12", "HEAD"])
        .await
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(WorktreeInfo {
        path: canon_target.to_string_lossy().into_owned(),
        branch: Some(branch),
        head_sha,
        is_main: false,
        is_managed: true,
        dirty: false,
        active_sessions: 0,
    })
}

/// 安全删除指定受管 Worktree（严禁删除主工作树、非受管目录、有活跃会话引用或含未提交改动的工作树）。
pub(super) async fn remove_worktree(
    dir: &Path,
    path: &str,
    active_session_cwds: &[String],
) -> Result<(bool, Option<String>), WorkspaceError> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(WorkspaceError::InvalidPath("Worktree 路径不能为空".into()));
    }
    let main_repo = resolve_main_repo_root(dir).await?;
    let target = PathBuf::from(trimmed);
    let canon_target = std::fs::canonicalize(&target)
        .map_err(|_| WorkspaceError::NotFound(format!("Worktree 不存在: {trimmed}")))?;

    if canon_target == main_repo {
        return Ok((false, Some("禁止删除主工作区目录".into())));
    }
    if !is_inside_managed_dir(&main_repo, &target) {
        return Err(WorkspaceError::InvalidPath(
            "仅允许清理 MeshAgent 托管目录内的 Worktree".into(),
        ));
    }
    let list_out = run_git(&main_repo, &["worktree", "list", "--porcelain"]).await?;
    let registered = parse_worktree_list(&list_out)
        .into_iter()
        .any(|item| std::fs::canonicalize(&item.path).unwrap_or(item.path) == canon_target);
    if !registered {
        return Ok((false, Some("目标路径不是已登记的 Git Worktree".into())));
    }
    let active_count = count_active_sessions(&canon_target, None, active_session_cwds);
    if active_count > 0 {
        return Ok((
            false,
            Some(format!(
                "仍有 {active_count} 个未归档会话正在使用该 Worktree"
            )),
        ));
    }
    if is_worktree_dirty(&canon_target).await {
        return Ok((
            false,
            Some("该 Worktree 存在未提交改动或未跟踪文件，已拒绝删除以保护代码".into()),
        ));
    }
    let target_str = canon_target
        .to_str()
        .ok_or_else(|| WorkspaceError::InvalidPath("Worktree 路径不是 UTF-8".into()))?;
    let out = run_git_io(
        &main_repo,
        &["worktree", "remove", target_str],
        None,
        WORKTREE_TIMEOUT,
    )
    .await?;
    if !out.ok {
        return Ok((false, Some(out.stderr.trim().to_owned())));
    }
    let _ = run_git(&main_repo, &["worktree", "prune"]).await;
    Ok((true, None))
}

/// 批量清理所有「受管 + 干净 + 无活跃会话引用」的孤儿 Worktree。
pub(super) async fn prune_worktrees(
    dir: &Path,
    active_session_cwds: &[String],
) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
    let main_repo = resolve_main_repo_root(dir).await?;
    let all = list_worktrees(&main_repo, active_session_cwds).await?;
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    for wt in all {
        if wt.is_main || !wt.is_managed {
            continue;
        }
        if wt.active_sessions > 0 {
            skipped.push(format!(
                "{}（{} 个会话使用中）",
                wt.path, wt.active_sessions
            ));
            continue;
        }
        if wt.dirty {
            skipped.push(format!("{}（有未提交改动）", wt.path));
            continue;
        }
        match remove_worktree(&main_repo, &wt.path, active_session_cwds).await {
            Ok((true, _)) => removed.push(wt.path),
            Ok((false, reason)) => {
                skipped.push(format!("{}（{}）", wt.path, reason.unwrap_or_default()))
            }
            Err(err) => skipped.push(format!("{}（{err}）", wt.path)),
        }
    }
    let _ = run_git(&main_repo, &["worktree", "prune"]).await;
    Ok((removed, skipped))
}

/// 供会话归档收尾调用：若归档会话的 `cwd` 位于受管 Worktree 目录内且干净、无其他活跃会话引用，则安全回收。
pub async fn cleanup_archived_worktree(
    cwd: &Path,
    active_session_cwds: &[String],
) -> Result<(bool, Option<String>), WorkspaceError> {
    let has_managed_segment = cwd
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new(MANAGED_DIR_NAME));
    if !has_managed_segment || !cwd.exists() {
        return Ok((false, None));
    }
    let Ok(main_repo) = resolve_main_repo_root(cwd).await else {
        return Ok((false, None));
    };
    if !is_inside_managed_dir(&main_repo, cwd) {
        return Ok((false, None));
    }
    let Some(path_str) = cwd.to_str() else {
        return Ok((false, None));
    };
    remove_worktree(&main_repo, path_str, active_session_cwds).await
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod tests;
