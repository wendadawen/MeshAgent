//! 账号 API 密钥私有存储：落盘于 `~/.meshagent/secrets/accounts.json`（仅本机用户可读写 `0o600`），
//! 与 SQLite 隔离，绝不经协议下发到前端；内存模式下仅留内存，供单元测试零落盘使用。

use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::storage::traits::StoreError;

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

    pub(crate) fn open(data_dir: &std::path::Path) -> Result<Self, StoreError> {
        let path = data_dir.join("secrets").join("accounts.json");
        let map = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io_err)?,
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

    pub(crate) fn set(&self, account_id: &str, secret: Option<&str>) -> Result<(), StoreError> {
        let mut guard = self
            .cache
            .lock()
            .map_err(|_| StoreError::Query("密钥锁异常".into()))?;
        match secret.map(str::trim).filter(|s| !s.is_empty()) {
            Some(val) => {
                guard.insert(account_id.to_owned(), val.to_owned());
            }
            None => {
                guard.remove(account_id);
            }
        }
        if let Some(path) = &self.path {
            write_private(path, &guard)?;
        }
        Ok(())
    }
}

fn write_private(path: &std::path::Path, map: &HashMap<String, String>) -> Result<(), StoreError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    let bytes = serde_json::to_vec_pretty(map).map_err(io_err)?;
    let tmp = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(&tmp)
        .and_then(|mut file| file.write_all(&bytes))
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(io_err)
}

fn io_err(err: impl std::fmt::Display) -> StoreError {
    StoreError::Query(err.to_string())
}
