//! 流式读取 Git 文件清单，管道分批交给阻塞线程，取消时随请求回收子进程。
use super::{collect_repo_driver_disables, exec::isolated_command};
use std::path::Path;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::mpsc,
};

pub(in crate::workspace) async fn list_paths(
    root: &Path,
    tx: mpsc::Sender<Vec<String>>,
    timeout: Duration,
    include_tracked: bool,
) -> std::io::Result<()> {
    let disables = collect_repo_driver_disables(root, timeout)
        .await
        .map_err(std::io::Error::other)?;
    let mut args = vec![
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
        "--deduplicate",
    ];
    if include_tracked {
        args.push("--cached");
    }
    let mut child = isolated_command(root, &disables, &args, false)
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("缺少文件清单管道"))?;
    let mut records = BufReader::new(stdout).split(0);
    let mut batch = Vec::new();
    while let Some(raw) = records.next_segment().await? {
        if let Ok(path) = String::from_utf8(raw) {
            batch.push(path);
        }
        if batch.len() >= 128 && tx.send(std::mem::take(&mut batch)).await.is_err() {
            return Ok(());
        }
    }
    if !batch.is_empty() {
        let _ = tx.send(batch).await;
    }
    if !child.wait().await?.success() {
        return Err(std::io::Error::other("Git 文件清单读取失败"));
    }
    Ok(())
}

use super::{GIT_TIMEOUT, WorkspaceError, run_git_bounded};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, Weak},
};
use tokio::sync::OnceCell;

type Scan = OnceCell<Result<Arc<str>, String>>;

/// 只共享仍在进行的同仓扫描，下一轮刷新不会复用旧结果。
fn scan_for(root: &Path) -> Arc<Scan> {
    static ACTIVE: LazyLock<Mutex<HashMap<PathBuf, Weak<Scan>>>> = LazyLock::new(Default::default);
    let mut map = crate::util::lock_unpoisoned(&ACTIVE);
    map.retain(|_, scan| scan.strong_count() > 0);
    if let Some(cell) = map.get(root).and_then(Weak::upgrade) {
        return cell;
    }
    let cell = Arc::new(Scan::new());
    map.insert(root.to_owned(), Arc::downgrade(&cell));
    cell
}

pub(in crate::workspace) async fn status(root: &Path) -> Result<Arc<str>, WorkspaceError> {
    scan_for(root)
        .get_or_init(|| async {
            let primary = run_git_bounded(root, &["status", "--porcelain", "-z", "-uall"]).await;
            complete_status(primary, expand_untracked(root))
                .await
                .map(Arc::from)
                .map_err(|err| err.to_string())
        })
        .await
        .clone()
        .map_err(WorkspaceError::Git)
}

/// 截断时以已跟踪状态加流式未跟踪清单重建，不把目录压成文件。
async fn expand_untracked(root: &Path) -> Result<String, WorkspaceError> {
    let mut text = super::run_git_stdout(root, &["status", "--porcelain", "-z", "-uno"]).await?;
    let (tx, mut rx) = mpsc::channel::<Vec<String>>(2);
    let read = async {
        while let Some(batch) = rx.recv().await {
            for path in batch {
                if text.len() >= 16 * 1024 * 1024 {
                    return Err(std::io::Error::other("改动过多，未能完整列出"));
                }
                text.push_str("?? ");
                text.push_str(&path);
                text.push('\0');
            }
        }
        Ok(())
    };
    tokio::time::timeout(GIT_TIMEOUT, async {
        tokio::try_join!(list_paths(root, tx, GIT_TIMEOUT, false), read)
    })
    .await
    .map_err(|_| WorkspaceError::Git("读取改动超时".into()))?
    .map_err(|e| WorkspaceError::Git(e.to_string()))?;
    Ok(text)
}

async fn complete_status(
    primary: Result<(String, bool), WorkspaceError>,
    fallback: impl Future<Output = Result<String, WorkspaceError>>,
) -> Result<String, WorkspaceError> {
    match primary? {
        (text, false) => Ok(text),
        (_, true) => fallback.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn concurrent_scans_share_only_until_refresh() {
        let root = Path::new("scan-key");
        let first = scan_for(root);
        assert!(Arc::ptr_eq(&first, &scan_for(root)));
        let weak = Arc::downgrade(&first);
        drop(first);
        assert!(weak.upgrade().is_none());
        let direct = complete_status(Ok(("M  a.rs\0".into(), false)), async {
            Err(WorkspaceError::Git("不应降级".into()))
        })
        .await
        .unwrap();
        assert_eq!(direct, "M  a.rs\0");
        let partial = || Ok(("?? partial\0".into(), true));
        let expanded = complete_status(partial(), async { Ok("?? draft/child.rs\0".into()) })
            .await
            .unwrap();
        assert_eq!(expanded, "?? draft/child.rs\0");
        let failed = || Err(WorkspaceError::Git("扫描失败".into()));
        assert!(
            complete_status(partial(), async { failed() })
                .await
                .is_err()
        );
        assert!(
            complete_status(Err(WorkspaceError::Git("扫描失败".into())), async {
                Ok(String::new())
            })
            .await
            .is_err()
        );
    }
}
