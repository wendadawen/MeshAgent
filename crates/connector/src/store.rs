//! Link 本地保存的 Hub 列表与凭证：应用数据目录下仅本机用户可读写的 `hubs-v4.json`。
//!
//! 桌面端与移动端共用，不依赖具体界面框架。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::traits::{ConnectorError, HubConfig, HubEntry, HubNetworkPatch};
use mesh_protocol::{ErrorCode, ErrorPayload};

struct CachedHubs {
    stamp: Option<(Option<SystemTime>, u64)>,
    hubs: Vec<HubConfig>,
}

/// 基于本地私有文件的 Hub 列表存储（按文件时间戳+长度做内存缓存，避免高频重复读盘与 chmod）。
pub struct FileHubStore {
    path: PathBuf,
    write_lock: Mutex<Option<CachedHubs>>,
}

impl FileHubStore {
    /// 新一代 Link 不导入旧 Hub 配对。文件名只在连接层定义一次。
    pub fn in_app_dir(dir: &Path) -> Self {
        let path = dir.join("hubs-v4.json");
        cleanup_stale_tmps(&path, false);
        Self {
            path,
            write_lock: Mutex::new(None),
        }
    }

    fn file_stamp(&self) -> Option<(Option<SystemTime>, u64)> {
        let meta = std::fs::metadata(&self.path).ok()?;
        Some((meta.modified().ok(), meta.len()))
    }

    /// 读改写整份列表，同一时刻只允许一个写入者。
    fn update(&self, change: impl FnOnce(&mut Vec<HubConfig>)) -> Result<(), ConnectorError> {
        let mut cache = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let mut hubs = self.read_locked(&mut cache)?;
        change(&mut hubs);
        self.commit_locked(&mut cache, hubs)
    }

    /// 两端共用一个更新入口，避免校验、口令脱敏和本机偏好写入出现差异。
    pub fn update_network(
        &self,
        hub_id: &str,
        patch: HubNetworkPatch,
    ) -> Result<HubEntry, ErrorPayload> {
        let relay = match patch.relay_url.as_deref() {
            Some(raw) => Some(
                normalize_relay_url(raw)
                    .map_err(|e| ErrorPayload::new(ErrorCode::InvalidInput, e.to_string()))?,
            ),
            None => None,
        };
        let hub = self
            .mutate_hub(hub_id, |hub| {
                if let Some(mode) = patch.network_mode {
                    hub.network_mode = mode;
                }
                if let Some(url) = relay {
                    hub.relay_url = url;
                }
                true
            })?
            .ok_or(ErrorCode::HubNotFound)?;
        Ok(HubEntry::from(&hub))
    }

    /// 按添加顺序列出已保存的 Hub。
    pub fn list(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        let mut cache = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        self.read_locked(&mut cache)
    }

    /// 判断指定 `hub_id` 是否在已配对列表中（命中内存缓存时无需读盘）。
    pub fn has_hub(&self, hub_id: &str) -> bool {
        self.list()
            .map(|list| list.iter().any(|entry| entry.hub_id == hub_id))
            .unwrap_or(false)
    }

    /// 判断指定 `hub_id` 是否已配对且钉扎了匹配的 Hub 公钥。
    pub fn has_pinned_hub(&self, hub_id: &str, hub_pub_key: &str) -> Result<bool, ConnectorError> {
        Ok(self
            .list()?
            .into_iter()
            .any(|hub| hub.hub_id == hub_id && hub.hub_pub_key.as_deref() == Some(hub_pub_key)))
    }

    /// 新增或更新（同一 `hub_id` 原位替换）。
    pub fn save(&self, hub: &HubConfig) -> Result<(), ConnectorError> {
        self.update(|hubs| upsert_hub(hubs, hub.clone()))
    }

    pub fn remove(&self, hub_id: &str) -> Result<(), ConnectorError> {
        self.update(|hubs| hubs.retain(|hub| hub.hub_id != hub_id))
    }

    /// 当 Hub 远端名称发生变化时，原子同步刷新本地持久化名称（无变化时不写盘）。
    pub fn sync_hub_name(&self, hub_id: &str, name: &str) -> Result<bool, ConnectorError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let mut changed = false;
        let _ = self.mutate_hub(hub_id, |hub| {
            if hub.name == trimmed {
                return false;
            }
            hub.name = trimmed.to_owned();
            changed = true;
            true
        })?;
        Ok(changed)
    }

    /// 锁内原子更新单个已保存 Hub 的局部字段（闭包返回 `true` 才写盘），杜绝并发读-改-写丢失更新。
    pub fn mutate_hub(
        &self,
        hub_id: &str,
        change: impl FnOnce(&mut HubConfig) -> bool,
    ) -> Result<Option<HubConfig>, ConnectorError> {
        let mut cache = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let mut hubs = self.read_locked(&mut cache)?;
        let Some(target) = hubs.iter_mut().find(|item| item.hub_id == hub_id) else {
            return Ok(None);
        };
        let dirty = change(target);
        let updated = target.clone();
        if dirty {
            self.commit_locked(&mut cache, hubs)?;
        }
        Ok(Some(updated))
    }

    fn commit_locked(
        &self,
        cache: &mut Option<CachedHubs>,
        hubs: Vec<HubConfig>,
    ) -> Result<(), ConnectorError> {
        write_private(&self.path, &hubs)?;
        *cache = Some(CachedHubs {
            stamp: self.file_stamp(),
            hubs,
        });
        Ok(())
    }

    fn read_locked(
        &self,
        cache: &mut Option<CachedHubs>,
    ) -> Result<Vec<HubConfig>, ConnectorError> {
        let stamp = self.file_stamp();
        if let Some(hit) = cache.as_ref()
            && hit.stamp == stamp
        {
            return Ok(hit.hubs.clone());
        }
        #[cfg(unix)]
        if stamp.is_some() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        let hubs: Vec<HubConfig> = match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(store_err)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(store_err(err)),
        };
        *cache = Some(CachedHubs {
            stamp: self.file_stamp(),
            hubs: hubs.clone(),
        });
        Ok(hubs)
    }
}

/// 清洗并校验中继地址：空串或仅空白视作清空配置，非空地址须通过传输层校验。
pub(crate) fn normalize_relay_url(
    raw: &str,
) -> Result<Option<String>, mesh_transport::TransportError> {
    let clean = mesh_transport::sanitize_relay_url_for_pairing(raw);
    if clean.is_empty() {
        return Ok(None);
    }
    mesh_transport::validate_relay_url(&clean).map(Some)
}

fn upsert_hub(hubs: &mut Vec<HubConfig>, hub: HubConfig) {
    match hubs.iter_mut().find(|item| item.hub_id == hub.hub_id) {
        Some(existing) => *existing = hub,
        None => hubs.push(hub),
    }
}

/// 清理异常崩溃遗留的同目录 `.tmp` 临时文件（启动时仅清其他 PID 残留；持锁写入前可清全部陈旧残留）。
fn cleanup_stale_tmps(path: &Path, include_current_pid: bool) {
    let (Some(dir), Some(base_name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let my_pid = std::process::id().to_string();
    let prefix = format!("{base_name}.");
    let dot_prefix = format!(".{base_name}.");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tmp") {
            continue;
        }
        let rest = name
            .strip_prefix(&prefix)
            .or_else(|| name.strip_prefix(&dot_prefix));
        let Some(rest) = rest else {
            continue;
        };
        let pid_part = rest.split('.').next().unwrap_or("");
        if include_current_pid || pid_part != my_pid {
            let _ = std::fs::remove_file(entry.path());
        }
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
    cleanup_stale_tmps(path, true);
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
        let store = FileHubStore::in_app_dir(&dir);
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
            let mode = std::fs::metadata(&store.path)
                .map_err(store_err)?
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.remove("a")?;
        assert_eq!(store.list()?.len(), 1);
        assert!(store.sync_hub_name("b", "客厅主机")?);
        assert!(!store.sync_hub_name("b", "客厅主机")?);
        assert_eq!(store.list()?[0].name, "客厅主机");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
    #[test]
    fn fresh_pairing_ignores_old_file_and_reopens_current_network_modes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let old = dir.join("hubs.json");
        let bytes =
            br#"[{"hub_id":"old","name":"old","lan_urls":[],"token":"old","use_relay":false}]"#;
        std::fs::write(&old, bytes)?;
        let store = FileHubStore::in_app_dir(&dir);
        assert!(store.list()?.is_empty());
        for (i, mode) in [
            crate::NetworkMode::LanOnly,
            crate::NetworkMode::RelayOnly,
            crate::NetworkMode::Auto,
        ]
        .into_iter()
        .enumerate()
        {
            let mut entry = hub(&i.to_string(), "fresh");
            entry.network_mode = mode;
            store.save(&entry)?;
            assert_eq!(FileHubStore::in_app_dir(&dir).list()?[i], entry);
        }
        assert_eq!(std::fs::read(old)?, bytes);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
