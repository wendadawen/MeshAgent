//! 私有文件权限工具与账号 API 密钥存储：
//! - 落盘于 `~/.meshagent/secrets/accounts.json`（仅本机用户可读写 `0o600`），与 SQLite 隔离；
//! - 所有私密文件写入均采用「唯一 `0o600` 临时文件 + `sync_all` + 原子 `rename` + 目录 fsync」。

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use uuid::Uuid;

use crate::storage::traits::StoreError;

/// 创建目录并强制收紧为仅本机用户可访问（Unix `0o700`），失败直接报错。
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    std::fs::create_dir_all(dir).map_err(io_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(io_err)?;
    }
    Ok(())
}

/// 若文件存在则将其权限收紧为 `0o600`（用于 `mesh.db` / `-wal` / `-shm` 等敏感落盘文件）。
pub(crate) fn tighten_private_file(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_err(err)),
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 若数据库文件尚不存在，则以 `0o600` 预先创建空文件，消除首次打开 SQLite 时的宽松权限窗口。
pub(crate) fn precreate_private_file(path: &Path) -> Result<(), StoreError> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    if path.exists() {
        return tighten_private_file(path);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => tighten_private_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => tighten_private_file(path),
        Err(err) => Err(io_err(err)),
    }
}

/// 以仅本机用户可读写的权限原子落盘（唯一临时文件 + 显式 `0o600` + `sync_all` + `rename` + 父目录 fsync）。
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let write_res = options.open(&tmp).and_then(|mut file| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_err(err));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_err(err));
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

pub(crate) struct AccountSecrets {
    path: Option<PathBuf>,
    cache: Mutex<HashMap<String, String>>,
}

impl AccountSecrets {
    pub(crate) fn in_memory() -> Self {
        Self {
            path: None,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn open(data_dir: &Path) -> Result<Self, StoreError> {
        let path = data_dir.join("secrets").join("accounts.json");
        let map = match std::fs::read(&path) {
            Ok(bytes) => {
                tighten_private_file(&path)?;
                serde_json::from_slice(&bytes).map_err(io_err)?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => return Err(io_err(err)),
        };
        Ok(Self {
            path: Some(path),
            cache: Mutex::new(map),
        })
    }

    pub(crate) fn get(&self, account_id: &str) -> Result<Option<String>, StoreError> {
        let guard = self
            .cache
            .lock()
            .map_err(|_| StoreError::Query("密钥锁异常".into()))?;
        Ok(guard.get(account_id).cloned())
    }

    /// 先原子落盘再更新内存缓存，确保磁盘写入失败时内存与磁盘状态严格一致。
    pub(crate) fn set(&self, account_id: &str, secret: Option<&str>) -> Result<(), StoreError> {
        let mut guard = self
            .cache
            .lock()
            .map_err(|_| StoreError::Query("密钥锁异常".into()))?;
        let mut next = guard.clone();
        match secret.map(str::trim).filter(|s| !s.is_empty()) {
            Some(val) => {
                next.insert(account_id.to_owned(), val.to_owned());
            }
            None => {
                next.remove(account_id);
            }
        }
        if let Some(path) = &self.path {
            let bytes = serde_json::to_vec_pretty(&next).map_err(io_err)?;
            write_private_atomic(path, &bytes)?;
        }
        *guard = next;
        Ok(())
    }
}

fn io_err(err: impl std::fmt::Display) -> StoreError {
    StoreError::Query(err.to_string())
}
