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
) -> std::io::Result<()> {
    let disables = collect_repo_driver_disables(root, timeout)
        .await
        .map_err(std::io::Error::other)?;
    let mut child = isolated_command(
        root,
        &disables,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
        ],
        false,
    )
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
