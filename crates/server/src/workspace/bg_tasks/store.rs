//! 后台任务与定时器的受保护持久化快照存储。
//!
//! 所有记录按会话隔离落盘于 `<data_dir>/runtime/bg-tasks/<session_id>.json`：
//! - 复用 Hub 既有受保护 `runtime/` 目录（macOS 沙盒与工作区外部文件策略均禁止会话进程和工作区接口访问）；
//! - 每步先核实真实目录与普通文件（拒绝软链，绝不对软链执行 `chmod` 或删除）；
//! - 写前与读时共用同一大小上限，通过同目录唯一临时文件原子替换，磁盘 I/O 卸载到 `spawn_blocking`。

use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use mesh_protocol::{BgTaskKind, BgTaskStatus};
use serde::{Deserialize, Serialize};

use crate::fs_util::{ensure_runtime_subdir, remove_verified_file, write_private_atomic};

pub(super) const SNAPSHOT_VERSION: u32 = 1;
pub(super) const MAX_PERSISTED_LOG_BYTES: usize = 64 * 1024;
pub(super) const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionSnapshot {
    pub(super) version: u32,
    pub(super) session_id: String,
    pub(super) tasks: Vec<PersistedTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PersistedTask {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dispatch_id: Option<String>,
    pub(super) id: String,
    pub(super) name: String,
    pub(super) kind: BgTaskKind,
    pub(super) command: String,
    pub(super) status: BgTaskStatus,
    pub(super) pid: Option<u32>,
    /// 进程组组长启动标识，重启时核对 pid 归属；旧快照缺省为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pid_start: Option<String>,
    pub(super) exit_code: Option<i32>,
    pub(super) started_at: i64,
    pub(super) finished_at: Option<i64>,
    pub(super) fire_at: Option<i64>,
    #[serde(default)]
    pub(super) log: String,
    #[serde(default)]
    pub(super) log_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) wake_pending: Option<String>,
}

/// 严格校验会话 ID 为单级安全标识符，禁止路径穿越或分隔符。
pub(super) fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// 同步和异步停机共用。许可交给阻塞线程，调用者被取消也不会提前释放。
#[derive(Debug, Default)]
struct WriteBarrier {
    state: Mutex<WriteState>,
    drained: Condvar,
    #[cfg(test)]
    closed_notify: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct WriteState {
    closed: bool,
    active: usize,
}

struct WritePermit(Arc<WriteBarrier>);

impl WriteBarrier {
    fn enter(self: &Arc<Self>) -> io::Result<WritePermit> {
        let mut state = crate::util::lock_unpoisoned(&self.state);
        if state.closed {
            return Err(io::Error::other("后台快照存储已停止写入"));
        }
        state.active += 1;
        Ok(WritePermit(self.clone()))
    }

    fn close(&self) {
        let mut state = crate::util::lock_unpoisoned(&self.state);
        state.closed = true;
        #[cfg(test)]
        self.closed_notify.notify_waiters();
        while state.active > 0 {
            state = self.drained.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for WritePermit {
    fn drop(&mut self) {
        let mut state = crate::util::lock_unpoisoned(&self.0.state);
        state.active -= 1;
        if state.active == 0 {
            self.0.drained.notify_all();
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct SnapshotStore {
    data_dir: PathBuf,
    writes: Arc<WriteBarrier>,
}

impl SnapshotStore {
    pub(super) fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            writes: Arc::default(),
        }
    }

    fn runtime_dir(&self) -> PathBuf {
        self.data_dir.join("runtime")
    }

    fn root_dir(&self) -> PathBuf {
        self.runtime_dir().join("bg-tasks")
    }

    pub(super) async fn write_or_remove(
        &self,
        session_id: String,
        snapshot: Option<SessionSnapshot>,
    ) -> io::Result<()> {
        let permit = self.writes.enter()?;
        let store = self.clone();
        run_blocking(move || {
            let _permit = permit;
            store.write_or_remove_sync(&session_id, snapshot.as_ref())
        })
        .await
    }

    pub(super) fn close_writes(&self) {
        self.writes.close();
    }

    pub(super) async fn list_session_files(&self) -> Vec<(String, PathBuf)> {
        let store = self.clone();
        run_blocking(move || Ok(store.list_session_files_sync()))
            .await
            .unwrap_or_default()
    }

    pub(super) async fn load_session(
        &self,
        session_id: String,
        path: PathBuf,
    ) -> Option<SessionSnapshot> {
        let store = self.clone();
        run_blocking(move || Ok(store.load_session_sync(&session_id, &path)))
            .await
            .ok()
            .flatten()
    }

    pub(super) async fn remove_session_file(&self, path: PathBuf) {
        let store = self.clone();
        let target_path = path.clone();
        if let Err(err) = run_blocking(move || {
            store.remove_verified_file_sync(&path)?;
            Ok(())
        })
        .await
        {
            tracing::warn!(path = %target_path.display(), error = %err, "删除残留后台任务快照失败");
        }
    }

    pub(super) fn write_or_remove_sync(
        &self,
        session_id: &str,
        snapshot: Option<&SessionSnapshot>,
    ) -> io::Result<()> {
        if !is_valid_session_id(session_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("非法会话编号: {session_id}"),
            ));
        }
        let target = self.root_dir().join(format!("{session_id}.json"));
        let Some(snapshot) = snapshot.filter(|s| !s.tasks.is_empty()) else {
            return self.remove_verified_file_sync(&target);
        };
        let payload = encode_snapshot(snapshot)?;
        ensure_runtime_subdir(&self.data_dir, Some("bg-tasks"))?;
        write_private_atomic(&target, &payload)
    }

    fn list_session_files_sync(&self) -> Vec<(String, PathBuf)> {
        if !self.verify_existing_protected_dirs().unwrap_or(false) {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(self.root_dir()) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".tmp") {
                let _ = fs::remove_file(&path);
                continue;
            }
            if let Some(stem) = name.strip_suffix(".json") {
                found.push((stem.to_owned(), path));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    /// 停机取消专用落盘：若旧快照元数据超限导致常规编码报 `InvalidData`，自动裁剪超长字段确保 `stop()` 永不被锁死。
    pub(super) async fn write_stop_snapshot(
        &self,
        session_id: String,
        mut snapshot: SessionSnapshot,
    ) -> io::Result<()> {
        match self
            .write_or_remove(session_id.clone(), Some(snapshot.clone()))
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                for rec in &mut snapshot.tasks {
                    rec.log.clear();
                    if let Some(p) = rec.wake_pending.as_mut()
                        && p.len() > 1024
                    {
                        let (tail, _) = crate::util::truncate_utf8_tail(p, 1024);
                        *p = tail.to_owned();
                    }
                    if rec.command.len() > 1024 {
                        let (tail, _) = crate::util::truncate_utf8_tail(&rec.command, 1024);
                        rec.command = tail.to_owned();
                    }
                }
                self.write_or_remove(session_id, Some(snapshot)).await
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn load_session_sync(
        &self,
        session_id: &str,
        path: &Path,
    ) -> Option<SessionSnapshot> {
        if !is_valid_session_id(session_id)
            || !self.verify_existing_protected_dirs().unwrap_or(false)
        {
            return None;
        }
        let meta = fs::symlink_metadata(path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            tracing::warn!(session_id, "跳过符号链接或非普通文件的后台任务快照");
            return None;
        }
        if meta.len() > MAX_SNAPSHOT_BYTES as u64 {
            tracing::warn!(
                session_id,
                bytes = meta.len(),
                "后台任务快照超过上限，已忽略"
            );
            return None;
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        crate::workspace::external_files::apply_no_follow_nonblock(&mut options);
        let file = match options.open(path) {
            Ok(f) => f,
            Err(err) => {
                tracing::warn!(session_id, error = %err, "打开后台任务快照失败");
                return None;
            }
        };
        let after = file.metadata().ok()?;
        if !after.is_file()
            || !crate::fs_util::same_file_identity(&meta, &after)
            || after.len() > MAX_SNAPSHOT_BYTES as u64
            || crate::fs_util::verify_single_hardlink(&after, path).is_err()
        {
            tracing::warn!(session_id, "后台任务快照文件身份异常或存在硬链接，已忽略");
            return None;
        }
        let mut bytes = Vec::new();
        if file
            .take(MAX_SNAPSHOT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > MAX_SNAPSHOT_BYTES
        {
            return None;
        }
        let snapshot: SessionSnapshot = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(session_id, error = %err, "解析后台任务快照失败");
                return None;
            }
        };
        if snapshot.version != SNAPSHOT_VERSION || snapshot.session_id != session_id {
            tracing::warn!(session_id, "后台任务快照版本或归属不匹配，已忽略");
            return None;
        }
        Some(snapshot)
    }

    /// 核实 `runtime/` 与 `runtime/bg-tasks/` 若已存在则均为真实目录（绝不穿越软链）。
    fn verify_existing_protected_dirs(&self) -> io::Result<bool> {
        for dir in [self.runtime_dir(), self.root_dir()] {
            match fs::symlink_metadata(&dir) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("受保护目录异常（软链或非目录）: {}", dir.display()),
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }

    fn remove_verified_file_sync(&self, path: &Path) -> io::Result<()> {
        if !self.verify_existing_protected_dirs()? {
            return Ok(());
        }
        if path.parent() != Some(self.root_dir().as_path()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "快照路径越界"));
        }
        remove_verified_file(path)
    }
}

/// 先核算不可裁剪的元数据，再按转义后的实际大小平分剩余预算，只舍弃日志前缀。
fn encode_snapshot(snapshot: &SessionSnapshot) -> io::Result<Vec<u8>> {
    let mut bounded = snapshot.clone();
    for record in &mut bounded.tasks {
        record.log.clear();
    }
    let metadata = serde_json::to_vec(&bounded)
        .map_err(io::Error::other)?
        .len();
    let Some(mut remaining) = MAX_SNAPSHOT_BYTES.checked_sub(metadata) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "后台任务快照元数据超过大小上限",
        ));
    };
    let mut logs = Vec::new();
    for (index, record) in snapshot.tasks.iter().enumerate() {
        if !record.log.is_empty() {
            let encoded = serde_json::to_vec(&record.log).map_err(io::Error::other)?;
            logs.push((encoded.len() - 2, index));
        }
    }
    logs.sort_unstable();
    let count = logs.len();
    for (i, (size, index)) in logs.into_iter().enumerate() {
        let record = &mut bounded.tasks[index];
        let original = &snapshot.tasks[index].log;
        let budget = remaining / (count - i);
        let mut start = 0;
        let mut used = size;
        let mut tail = original.as_str();
        while used > budget {
            start += (original.len() - start).div_ceil(2);
            let (slice, _) =
                crate::util::truncate_utf8_tail(original, original.len().saturating_sub(start));
            tail = slice;
            start = original.len() - tail.len();
            used = serde_json::to_vec(tail).map_err(io::Error::other)?.len() - 2;
        }
        record.log.push_str(tail);
        record.log_truncated |= start > 0;
        remaining -= used;
    }
    // false 改为 true 只会减少一个字节，元数据不会增长。
    serde_json::to_vec(&bounded).map_err(io::Error::other)
}

async fn run_blocking<T, F>(op: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|err| io::Error::other(format!("后台快照工作线程异常: {err}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_blocks_new_writes_and_waits_for_owned_permit() {
        let writes = Arc::new(WriteBarrier::default());
        let permit = writes.enter().unwrap();
        let mut closed = std::pin::pin!(writes.closed_notify.notified());
        closed.as_mut().enable();
        let closing = Arc::clone(&writes);
        let waiter = tokio::task::spawn_blocking(move || closing.close());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            closed.await;
            assert!(writes.state.lock().unwrap().closed);
            assert!(!waiter.is_finished());
            assert!(writes.enter().is_err());
            drop(permit);
            waiter.await.unwrap();
        })
        .await
        .unwrap();
    }
}
