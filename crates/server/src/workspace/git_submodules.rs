//! 父仓不递归运行 Git。仅对已初始化的 gitlink 使用独立的驱动隔离配置。
use super::{WorkspaceError, run_git_io};
use crate::workspace::git_diff_filter::{parse_porcelain_z, with_repo_paths};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{path::Path, time::Duration};

pub(in crate::workspace) async fn module_changes(
    root: &Path,
    data: &Path,
    prefix: &str,
) -> Result<String, WorkspaceError> {
    if !root.join(".gitmodules").is_file() {
        return Ok(String::new());
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut args = vec!["--literal-pathspecs", "ls-files", "--stage", "-z"];
        if !prefix.is_empty() {
            args.extend(["--", prefix]);
        }
        let index = run_git_io(root, &args, None, Duration::from_secs(5)).await?;
        if !index.ok || index.truncated {
            return Err(WorkspaceError::Git("无法完整检查子模块".into()));
        }
        let modules = with_repo_paths(root, data, move |paths| {
            index
                .stdout
                .split('\0')
                .filter_map(|row| {
                    let (_, path) = row.strip_prefix("160000 ")?.split_once('\t')?;
                    (!paths.sensitive(path)).then(|| path.to_owned())
                })
                .collect::<Vec<_>>()
        })
        .await?;
        let changes = stream::iter(modules)
            .map(|path| async move {
                let dir = root.join(&path);
                if !dir.join(".git").exists()
                    || std::fs::canonicalize(&dir).ok().as_deref() != Some(dir.as_path())
                {
                    return Ok(String::new());
                }
                let out = run_git_io(
                    &dir,
                    &["status", "--porcelain", "-z", "-uall", "--no-renames"],
                    None,
                    Duration::from_secs(5),
                )
                .await?;
                if !out.ok || out.truncated {
                    return Err(WorkspaceError::Git(format!("子模块 {path} 未检查完")));
                }
                with_repo_paths(&dir, data, move |paths| {
                    let mut result = String::new();
                    for record in parse_porcelain_z(&out.stdout, paths) {
                        result.push_str(&format!(
                            "{}{} {path}/{}\0",
                            record.x, record.y, record.path
                        ));
                    }
                    result
                })
                .await
            })
            .buffered(4)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(changes.concat())
    })
    .await
    .map_err(|_| WorkspaceError::Git("检查子模块超时".into()))?
}
