//! 内嵌 Hub 的本机空闲切换入口。私有套接字只服务当前实例，不经过网络。
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{HUB_RESUME_FILE, idle_stop_socket};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

use super::AppState;

/// 先完成 listen 再发布 server.json，避免套接字文件已存在但尚不能接收连接。
pub(super) fn bind(dir: &Path) -> std::io::Result<Option<UnixListener>> {
    crate::fs_util::ensure_runtime_subdir(dir, None)?;
    if !super::discovery::is_embedded_hub() {
        return Ok(None);
    }
    let path = dir.join(idle_stop_socket(std::process::id()));
    let _ = std::fs::remove_file(&path);
    UnixListener::bind(path).map(Some)
}

pub(super) fn listen(
    dir: &Path,
    state: &Arc<AppState>,
    bound: std::io::Result<Option<UnixListener>>,
) {
    let listener = match bound {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(%err, "无法启用内嵌 Hub 空闲切换");
            return;
        }
    };
    // 必须在发现文件发布成功后才消费恢复意图，启动失败仍由下次启动重试。
    let resume = dir.join(HUB_RESUME_FILE);
    if let Err(err) = crate::fs_util::remove_verified_file(&resume) {
        tracing::warn!(%err, "无法清除已完成的切换记录");
    }
    let Some(listener) = listener else { return };
    let pid = std::process::id();
    let path = dir.join(idle_stop_socket(pid));
    let mut shutdown = state.shutdown_rx.clone();
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = (tokio::select! {
                _ = shutdown.changed() => break,
                conn = listener.accept() => conn,
            }) else {
                break;
            };
            let limit = Duration::from_secs(2);
            if !matches!(tokio::time::timeout(limit, socket.read_u32()).await, Ok(Ok(id)) if id == pid)
            {
                continue;
            }
            let Some(state) = state.upgrade() else { break };
            let commit = state.sessions.stop_if_idle(|| {
                state.bg_tasks.stop_if_idle(|| {
                    crate::fs_util::write_private_atomic(&resume, &pid.to_be_bytes()).is_ok()
                })
            });
            let accepted = tokio::time::timeout(limit, commit).await.unwrap_or(false);
            // 关闸后即使请求端已退出也必须停机，下一任 Hub 就绪后才消费恢复记录。
            let _ = tokio::time::timeout(limit, socket.write_u8(u8::from(accepted))).await;
            if accepted {
                state.stop_request.notify_one();
                break;
            }
        }
        let _ = std::fs::remove_file(path);
    });
}
