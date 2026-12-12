//! 后台任务与定时器的受保护持久化快照存储。
//!
//! 所有记录按会话隔离落盘于 `<data_dir>/runtime/bg-tasks/<session_id>.json`：
//! - 复用 Hub 既有受保护 `runtime/` 目录（macOS 沙盒与工作区外部文件策略均禁止会话进程和工作区接口访问）；
//! - 每步先核实真实目录与普通文件（拒绝软链，绝不对软链执行 `chmod` 或删除）；
//! - 写前与读时共用同一大小上限，通过同目录唯一临时文件原子替换，磁盘 I/O 卸载到 `spawn_blocking`。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mesh_protocol::{BgTaskKind, BgTaskStatus};
use serde::{Deserialize, Serialize};

pub(super) const SNAPSHOT_VERSION: u32 = 1;
pub(super) const MAX_PERSISTED_LOG_BYTES: usize = 64 * 1024;
pub(super) const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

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
    data_dir: PathBuf,
}

impl SnapshotStore {
    pub(super) fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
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
        let store = self.clone();
        run_blocking(move || store.write_or_remove_sync(&session_id, snapshot.as_ref())).await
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
        let _ = run_blocking(move || {
            store.remove_verified_file_sync(&path)?;
            Ok(())
        })
        .await;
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
        let payload = serde_json::to_vec(snapshot).map_err(io::Error::other)?;
        if payload.len() > MAX_SNAPSHOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "后台任务快照超出大小上限（{} > {} 字节）",
                    payload.len(),
                    MAX_SNAPSHOT_BYTES
                ),
            ));
        }
        self.ensure_protected_dirs()?;
        if let Ok(meta) = fs::symlink_metadata(&target)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "快照目标为符号链接或非普通文件",
            ));
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .root_dir()
            .join(format!(".{session_id}.{}.{seq}.tmp", std::process::id()));
        let write_res = (|| -> io::Result<()> {
            let mut file = open_private_new(&tmp_path)?;
            file.write_all(&payload)?;
            file.flush()?;
            replace_file(&tmp_path, &target)
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_res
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
        let bytes = fs::read(path).ok()?;
        if bytes.len() > MAX_SNAPSHOT_BYTES {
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

    fn ensure_protected_dirs(&self) -> io::Result<()> {
        ensure_real_dir(&self.data_dir, false)?;
        ensure_real_dir(&self.runtime_dir(), true)?;
        ensure_real_dir(&self.root_dir(), true)?;
        Ok(())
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
        match fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => fs::remove_file(path),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "拒绝删除符号链接或非普通文件",
            )),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// 仅对已核实非软链的真实目录建目录/收敛权限，新建时原子指定 `0o700`。
fn ensure_real_dir(dir: &Path, private: bool) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
            if private {
                restrict_verified_dir_mode(dir)?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("路径为符号链接或非目录: {}", dir.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => create_dir_atomic(dir, private),
        Err(err) => Err(err),
    }
}

fn create_dir_atomic(dir: &Path, private: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    #[cfg(not(unix))]
    let _ = private;
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("路径为符号链接或非目录: {}", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn restrict_verified_dir_mode(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "拒绝修改符号链接或非目录权限",
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_verified_dir_mode(_dir: &Path) -> io::Result<()> {
    Ok(())
}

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

async fn run_blocking<T, F>(op: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|err| io::Error::other(format!("后台快照工作线程异常: {err}")))?
}
