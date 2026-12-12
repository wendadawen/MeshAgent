//! Link 本地保存的 Hub 列表与凭证：应用数据目录下仅本机用户可读写的 `hubs.json`。
//!
//! 桌面端与移动端共用，不依赖具体界面框架。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::traits::{ConnectorError, HubConfig, HubEntry, HubNetworkPatch, HubStore, upsert_hub};
use mesh_protocol::{ErrorCode, ErrorPayload};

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
        let mut hubs = self.read_locked()?;
        change(&mut hubs);
        write_private(&self.path, &hubs)
    }

    /// 两端共用一个更新入口，避免校验、口令脱敏和本机偏好写入出现差异。
    pub fn update_network(
        &self,
        hub_id: &str,
        patch: HubNetworkPatch,
    ) -> Result<HubEntry, ErrorPayload> {
        let relay =
            match patch.relay_url.as_deref() {
                Some(raw) => {
                    let clean = mesh_transport::sanitize_relay_url_for_pairing(raw);
                    Some(if clean.is_empty() {
                        None
                    } else {
                        Some(mesh_transport::validate_relay_url(&clean).map_err(|e| {
                            ErrorPayload::new(ErrorCode::InvalidInput, e.to_string())
                        })?)
                    })
                }
                None => None,
            };
        let hub = self
            .mutate_hub(
                hub_id,
                Box::new(move |hub| {
                    if let Some(mode) = patch.network_mode {
                        hub.network_mode = mode;
                    }
                    if let Some(url) = relay {
                        hub.relay_url = url;
                    }
                    true
                }),
            )?
            .ok_or(ErrorCode::HubNotFound)?;
        Ok(HubEntry::from(&hub))
    }

    fn read_locked(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        #[cfg(unix)]
        if self.path.exists() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                // 首次读取旧偏好时一次转换并原子换文件，之后不再保留两套状态。
                let mut records: Vec<serde_json::Value> =
                    serde_json::from_slice(&bytes).map_err(store_err)?;
                let mut changed = false;
                for record in &mut records {
                    let Some(fields) = record.as_object_mut() else {
                        return Err(store_err("Hub 记录格式无效"));
                    };
                    let direct = fields.remove("lan_first");
                    let relay = fields.remove("use_relay");
                    if direct.is_none() && relay.is_none() {
                        continue;
                    }
                    changed = true;
                    // 旧版明确禁用中继时绝不自动启用。只在中继已配置时迁移中继优先。
                    let mode = if relay == Some(false.into()) {
                        "lan_only"
                    } else if direct == Some(false.into())
                        && fields
                            .get("relay_url")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.trim().is_empty())
                    {
                        "relay_only"
                    } else {
                        "auto"
                    };
                    fields.entry("network_mode").or_insert_with(|| mode.into());
                }
                let hubs: Vec<HubConfig> = records
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(store_err)?;
                if changed {
                    write_private(&self.path, &hubs)?;
                }
                Ok(hubs)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(store_err(err)),
        }
    }
}

impl HubStore for FileHubStore {
    fn list(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        self.read_locked()
    }

    fn save(&self, hub: &HubConfig) -> Result<(), ConnectorError> {
        self.update(|hubs| upsert_hub(hubs, hub.clone()))
    }

    fn remove(&self, hub_id: &str) -> Result<(), ConnectorError> {
        self.update(|hubs| hubs.retain(|hub| hub.hub_id != hub_id))
    }

    fn mutate_hub(
        &self,
        hub_id: &str,
        change: Box<dyn FnOnce(&mut HubConfig) -> bool + Send>,
    ) -> Result<Option<HubConfig>, ConnectorError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let mut hubs = self.read_locked()?;
        let Some(target) = hubs.iter_mut().find(|item| item.hub_id == hub_id) else {
            return Ok(None);
        };
        let dirty = change(target);
        let updated = target.clone();
        if dirty {
            write_private(&self.path, &hubs)?;
        }
        Ok(Some(updated))
    }
}

/// 先写唯一 `0o600` 临时文件 + `sync_all` 再原子替换并 fsync 目录，避免异常掉电损坏本地凭证表。
fn write_private(path: &Path, hubs: &[HubConfig]) -> Result<(), ConnectorError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(store_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(store_err)?;
        }
    }
    let bytes = serde_json::to_vec_pretty(hubs).map_err(store_err)?;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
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
        file.write_all(&bytes)?;
        file.sync_all()
    });
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(store_err(err));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(store_err(err));
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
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
            network_mode: Default::default(),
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
    #[test]
    fn migrates_old_network_modes_once_without_losing_link_credentials()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("hubs.json");
        let rows = serde_json::json!([
            {"hub_id":"a","name":"A","lan_urls":[],"relay_url":null,"token":"only-local","lan_first":true,"use_relay":false},
            {"hub_id":"b","name":"B","lan_urls":[],"relay_url":"wss://relay.example.org","token":"remote","lan_first":false,"use_relay":true},
            {"hub_id":"c","name":"C","lan_urls":[],"relay_url":null,"token":null,"lan_first":false,"use_relay":true}
        ]);
        std::fs::write(&path, serde_json::to_vec(&rows)?)?;
        let store = FileHubStore::new(path.clone());
        let saved = store.list()?;
        assert_eq!(saved[0].network_mode, crate::NetworkMode::LanOnly);
        assert_eq!(saved[0].token.as_deref(), Some("only-local"));
        assert_eq!(saved[1].network_mode, crate::NetworkMode::RelayOnly);
        assert_eq!(saved[2].network_mode, crate::NetworkMode::Auto);
        let bytes = std::fs::read_to_string(&path)?;
        assert!(!bytes.contains("use_relay") && !bytes.contains("lan_first"));
        assert_eq!(store.list()?, saved);
        assert_eq!(std::fs::read_to_string(&path)?, bytes);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
