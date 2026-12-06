//! Link 本地保存的 Hub 列表与凭证：应用数据目录下仅本机用户可读写的 `hubs.json`。
//!
//! 桌面端与移动端共用，不依赖具体界面框架。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::traits::{ConnectorError, HubConfig, HubStore, upsert_hub};

/// 基于本地私有文件的 `HubStore` 实现。
pub struct FileHubStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl FileHubStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
        }
    }

    /// 读改写整份列表，同一时刻只允许一个写入者。
    fn update(&self, change: impl FnOnce(&mut Vec<HubConfig>)) -> Result<(), ConnectorError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let mut hubs = self.list()?;
        change(&mut hubs);
        write_private(&self.path, &hubs)
    }
}

impl HubStore for FileHubStore {
    fn list(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(store_err),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(store_err(err)),
        }
    }

    fn save(&self, hub: &HubConfig) -> Result<(), ConnectorError> {
        self.update(|hubs| upsert_hub(hubs, hub.clone()))
    }

    fn remove(&self, hub_id: &str) -> Result<(), ConnectorError> {
        self.update(|hubs| hubs.retain(|hub| hub.hub_id != hub_id))
    }
}

/// 先写同目录临时文件（创建时即为仅本机用户可读写）再原子替换，避免中途崩溃留下半份列表。
fn write_private(path: &Path, hubs: &[HubConfig]) -> Result<(), ConnectorError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(store_err)?;
    }
    let bytes = serde_json::to_vec_pretty(hubs).map_err(store_err)?;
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
        .map_err(store_err)
}

fn store_err(err: impl std::fmt::Display) -> ConnectorError {
    ConnectorError::Store(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub(id: &str, token: &str) -> HubConfig {
        HubConfig {
            hub_id: id.into(),
            name: format!("Hub {id}"),
            lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
            relay_url: None,
            hub_pub_key: None,
            token: Some(token.into()),
            lan_first: true,
            use_relay: true,
        }
    }

    #[test]
    fn saves_replaces_and_removes_hubs_in_a_private_file() -> Result<(), ConnectorError> {
        let dir = std::env::temp_dir().join(format!("mesh-hubs-{}", std::process::id()));
        let store = FileHubStore::new(dir.join("hubs.json"));
        assert!(store.list()?.is_empty());
        store.save(&hub("a", "t1"))?;
        store.save(&hub("b", "t2"))?;
        store.save(&hub("a", "t3"))?;
        let hubs = store.list()?;
        assert_eq!(hubs.len(), 2);
        assert_eq!(hubs[0].token.as_deref(), Some("t3"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("hubs.json"))
                .map_err(store_err)?
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.remove("a")?;
        assert_eq!(store.list()?.len(), 1);
        assert!(crate::sync_hub_name(&store, "b", "客厅主机")?);
        assert!(!crate::sync_hub_name(&store, "b", "客厅主机")?);
        assert_eq!(store.list()?[0].name, "客厅主机");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
