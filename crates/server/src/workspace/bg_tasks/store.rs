//! 后台任务与定时器的受保护持久化快照存储。
//!
//! 所有记录按会话隔离落盘于 `<data_dir>/runtime/bg-tasks/<session_id>.json`：
//! - 复用 Hub 既有受保护 `runtime/` 目录（macOS 沙盒与工作区外部文件策略均禁止会话进程和工作区接口访问）；
//! - 写入统一走同目录唯一临时文件原子替换，避免半写入或公共临时目录串扰；
//! - 单任务日志与单会话快照均设严格字节上限，防止异常文件放大内存。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mesh_protocol::{BgTaskKind, BgTaskStatus};
use serde::{Deserialize, Serialize};

pub(super) const SNAPSHOT_VERSION: u32 = 1;
pub(super) const MAX_PERSISTED_LOG_BYTES: usize = 64 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionSnapshot {
    pub(super) version: u32,
    pub(super) session_id: String,
    pub(super) tasks: Vec<PersistedTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PersistedTask {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) kind: BgTaskKind,
    pub(super) command: String,
    pub(super) status: BgTaskStatus,
    pub(super) pid: Option<u32>,
    pub(super) exit_code: Option<i32>,
    pub(super) started_at: i64,
    pub(super) finished_at: Option<i64>,
    pub(super) fire_at: Option<i64>,
    #[serde(default)]
    pub(super) log: String,
    #[serde(default)]
    pub(super) log_truncated: bool,
}

/// 严格校验会话 ID 为单级安全标识符，禁止路径穿越或分隔符。
pub(super) fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(Debug, Clone)]
pub(super) struct SnapshotStore {
    root: PathBuf,
}

impl SnapshotStore {
    pub(super) fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("runtime").join("bg-tasks"),
        }
    }

    pub(super) fn session_path(&self, session_id: &str) -> Option<PathBuf> {
        is_valid_session_id(session_id).then(|| self.root.join(format!("{session_id}.json")))
    }

    /// 原子更新单个会话的快照；当会话已移除或任务列表为空时删除对应文件。
    pub(super) fn write_or_remove(&self, session_id: &str, snapshot: Option<&SessionSnapshot>) {
        let Some(target) = self.session_path(session_id) else {
            tracing::warn!(session_id, "忽略非法会话编号的后台任务快照写入");
            return;
        };
        let Some(snapshot) = snapshot.filter(|s| !s.tasks.is_empty()) else {
            if let Err(err) = remove_if_exists(&target) {
                tracing::warn!(session_id, error = %err, "删除空后台任务快照失败");
            }
            return;
        };
        if let Err(err) = self.write_atomic(&target, session_id, snapshot) {
            tracing::warn!(session_id, error = %err, "保存后台任务快照失败");
        }
    }

    /// 枚举快照目录下的全部 `.json` 文件，并顺手清理异常退出遗留的 `.tmp` 文件。
    pub(super) fn list_session_files(&self) -> Vec<(String, PathBuf)> {
        let Ok(entries) = fs::read_dir(&self.root) else {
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

    /// 读取并校验单个会话快照（防符号链接、超大文件与会话错配）。
    pub(super) fn load_session(&self, session_id: &str, path: &Path) -> Option<SessionSnapshot> {
        if !is_valid_session_id(session_id) {
            return None;
        }
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) => {
                tracing::warn!(session_id, error = %err, "读取后台任务快照元数据失败");
                return None;
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            tracing::warn!(session_id, "跳过非普通文件的后台任务快照");
            return None;
        }
        if meta.len() > MAX_SNAPSHOT_BYTES {
            tracing::warn!(
                session_id,
                bytes = meta.len(),
                "后台任务快照超过上限，已忽略"
            );
            return None;
        }
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(session_id, error = %err, "读取后台任务快照失败");
                return None;
            }
        };
        let snapshot: SessionSnapshot = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(session_id, error = %err, "解析后台任务快照失败");
                return None;
            }
        };
        if snapshot.version != SNAPSHOT_VERSION || snapshot.session_id != session_id {
            tracing::warn!(
                session_id,
                version = snapshot.version,
                recorded = %snapshot.session_id,
                "后台任务快照版本或归属不匹配，已忽略"
            );
            return None;
        }
        Some(snapshot)
    }

    pub(super) fn remove_file(&self, path: &Path) {
        if let Err(err) = remove_if_exists(path) {
            tracing::warn!(path = %path.display(), error = %err, "清理失效后台任务快照失败");
        }
    }

    fn write_atomic(
        &self,
        target: &Path,
        session_id: &str,
        snapshot: &SessionSnapshot,
    ) -> io::Result<()> {
        ensure_private_dir(&self.root)?;
        let payload = serde_json::to_vec(snapshot).map_err(io::Error::other)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{session_id}.{}.{seq}.tmp", std::process::id());
        let tmp_path = self.root.join(tmp_name);
        let write_result = (|| -> io::Result<()> {
            let mut file = open_private_new(&tmp_path)?;
            file.write_all(&payload)?;
            file.flush()?;
            replace_file(&tmp_path, target)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
        restrict_dir_mode(parent);
    }
    fs::create_dir_all(dir)?;
    restrict_dir_mode(dir);
    Ok(())
}

#[cfg(unix)]
fn restrict_dir_mode(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir_mode(_dir: &Path) {}

#[cfg(unix)]
fn open_private_new(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn replace_file(tmp: &Path, target: &Path) -> io::Result<()> {
    match fs::rename(tmp, target) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) if target.exists() => {
            fs::remove_file(target)?;
            fs::rename(tmp, target)
        }
        Err(err) => Err(err),
    }
}
