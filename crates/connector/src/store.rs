//! Link 本地保存的 Hub 列表与凭证：应用数据目录下仅本机用户可读写的 `hubs-v4.json`。
//!
//! 桌面端与移动端共用，不依赖具体界面框架。

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::traits::{ConnectorError, HubConfig, HubEntry, HubNetworkPatch};
use mesh_protocol::{ErrorCode, ErrorPayload};

/// 进程内全局单调递增的 Hub 名称同步修订号，用于串行裁决 `run_event_forwarder` 与 `send_command` 的并发改名。
pub(crate) fn next_name_rev() -> u64 {
    static NAME_REV: AtomicU64 = AtomicU64::new(1);
    NAME_REV.fetch_add(1, Ordering::Relaxed)
}

struct CachedHubs {
    stamp: Option<FileStamp>,
    hubs: Vec<HubConfig>,
}

/// 本地凭证文件元数据指纹：覆盖时间戳、长度与 Unix inode/ctime/权限位，
/// 确保同时间戳等长原子替换与外部 `chmod` 均能立即击穿缓存并自愈收紧权限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(unix)]
    mode: u32,
}

fn stamp_from_metadata(meta: &std::fs::Metadata) -> FileStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            mode: meta.mode() & 0o7777,
        }
    }
    #[cfg(not(unix))]
    {
        FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }
}

#[derive(Default)]
struct StoreState {
    cache: Option<CachedHubs>,
    name_revs: HashMap<String, u64>,
}

/// 基于本地私有文件的 Hub 列表存储（按文件元数据指纹做内存缓存，避免高频重复读盘与 chmod）。
pub struct FileHubStore {
    path: PathBuf,
    write_lock: Mutex<StoreState>,
}

impl FileHubStore {
    /// 新一代 Link 不导入旧 Hub 配对。文件名只在连接层定义一次。
    pub fn in_app_dir(dir: &Path) -> Self {
        let path = dir.join("hubs-v4.json");
        cleanup_stale_tmps(&path, false);
        Self {
            path,
            write_lock: Mutex::new(StoreState::default()),
        }
    }

    fn file_stamp(&self) -> Result<Option<FileStamp>, ConnectorError> {
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(store_err(err)),
        };
        if meta.file_type().is_symlink() {
            return Err(store_err("Hub 列表文件不得为符号链接"));
        }
        if !meta.file_type().is_file() {
            return Err(store_err("Hub 列表路径必须是普通文件"));
        }
        Ok(Some(stamp_from_metadata(&meta)))
    }

    /// 读改写整份列表，同一时刻只允许一个写入者。
    fn update(
        &self,
        change: impl FnOnce(&mut StoreState, &mut Vec<HubConfig>),
    ) -> Result<(), ConnectorError> {
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let mut hubs = self.read_locked(&mut state.cache)?;
        change(&mut state, &mut hubs);
        self.commit_locked(&mut state.cache, hubs)
    }

    /// 两端共用一个更新入口，避免校验、口令脱敏和本机偏好写入出现差异。
    pub(crate) fn update_network(
        &self,
        hub_id: &str,
        patch: HubNetworkPatch,
    ) -> Result<HubEntry, ErrorPayload> {
        let relay = match patch.relay_url {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => Some(
                normalize_relay_url(&raw)
                    .map_err(|e| ErrorPayload::new(ErrorCode::InvalidInput, e.to_string()))?,
            ),
        };
        let hub = self
            .mutate_hub(hub_id, |hub| {
                let mut dirty = false;
                if let Some(mode) = patch.network_mode
                    && hub.network_mode != mode
                {
                    hub.network_mode = mode;
                    dirty = true;
                }
                if let Some(url) = relay
                    && hub.relay_url != url
                {
                    hub.relay_url = url;
                    dirty = true;
                }
                dirty
            })?
            .ok_or(ErrorCode::HubNotFound)?;
        Ok(HubEntry::from(&hub))
    }

    /// 按添加顺序列出已保存的 Hub。
    pub(crate) fn list(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        self.read_locked(&mut state.cache)
    }

    /// 判断指定 `hub_id` 是否在已配对列表中（命中内存缓存时无需读盘）。
    pub fn has_hub(&self, hub_id: &str) -> bool {
        self.list()
            .map(|list| list.iter().any(|entry| entry.hub_id == hub_id))
            .unwrap_or(false)
    }

    /// 判断指定 `hub_id` 是否已配对且钉扎了匹配的 Hub 公钥。
    pub(crate) fn has_pinned_hub(
        &self,
        hub_id: &str,
        hub_pub_key: &str,
    ) -> Result<bool, ConnectorError> {
        Ok(self
            .list()?
            .into_iter()
            .any(|hub| hub.hub_id == hub_id && hub.hub_pub_key.as_deref() == Some(hub_pub_key)))
    }

    /// 新增或更新（同一 `hub_id` 原位替换），并推进该 Hub 的名称修订号以屏蔽在途旧改名任务。
    pub(crate) fn save(&self, hub: &HubConfig) -> Result<(), ConnectorError> {
        self.update(|state, hubs| {
            state.name_revs.insert(hub.hub_id.clone(), next_name_rev());
            upsert_hub(hubs, hub.clone());
        })
    }

    pub(crate) fn remove(&self, hub_id: &str) -> Result<(), ConnectorError> {
        self.update(|state, hubs| {
            state.name_revs.insert(hub_id.to_owned(), next_name_rev());
            hubs.retain(|hub| hub.hub_id != hub_id);
        })
    }

    /// 当 Hub 远端名称发生变化时，原子同步刷新本地持久化名称（无变化时不写盘）。
    #[cfg(test)]
    pub(crate) fn sync_hub_name(&self, hub_id: &str, name: &str) -> Result<bool, ConnectorError> {
        self.sync_hub_name_rev(hub_id, name, next_name_rev())
    }

    /// 带单调修订号守卫的原子改名：拒绝晚到的低修订号旧名称覆盖新名称，杜绝并发乱序。
    pub(crate) fn sync_hub_name_rev(
        &self,
        hub_id: &str,
        name: &str,
        rev: u64,
    ) -> Result<bool, ConnectorError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        if state.name_revs.get(hub_id).is_some_and(|&prev| rev < prev) {
            return Ok(false);
        }
        state.name_revs.insert(hub_id.to_owned(), rev);
        let mut hubs = self.read_locked(&mut state.cache)?;
        let Some(target) = hubs.iter_mut().find(|item| item.hub_id == hub_id) else {
            return Ok(false);
        };
        if target.name == trimmed {
            return Ok(false);
        }
        target.name = trimmed.to_owned();
        self.commit_locked(&mut state.cache, hubs)?;
        Ok(true)
    }

    /// 锁内原子更新单个已保存 Hub 的局部字段（闭包返回 `true` 才写盘），杜绝并发读-改-写丢失更新。
    fn mutate_hub(
        &self,
        hub_id: &str,
        change: impl FnOnce(&mut HubConfig) -> bool,
    ) -> Result<Option<HubConfig>, ConnectorError> {
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let mut hubs = self.read_locked(&mut state.cache)?;
        let Some(target) = hubs.iter_mut().find(|item| item.hub_id == hub_id) else {
            return Ok(None);
        };
        let dirty = change(target);
        let updated = target.clone();
        if dirty {
            self.commit_locked(&mut state.cache, hubs)?;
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
            stamp: self.file_stamp()?,
            hubs,
        });
        Ok(())
    }

    fn read_locked(
        &self,
        cache: &mut Option<CachedHubs>,
    ) -> Result<Vec<HubConfig>, ConnectorError> {
        use std::io::Read as _;

        let stamp = self.file_stamp()?;
        if let Some(hit) = cache.as_ref()
            && hit.stamp == stamp
        {
            return Ok(hit.hubs.clone());
        }
        let Some(expected) = stamp else {
            *cache = Some(CachedHubs {
                stamp: None,
                hubs: Vec::new(),
            });
            return Ok(Vec::new());
        };
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                *cache = Some(CachedHubs {
                    stamp: None,
                    hubs: Vec::new(),
                });
                return Ok(Vec::new());
            }
            Err(err) => return Err(store_err(err)),
        };
        // 以已打开文件描述符核对元数据并执行权限收紧，阻断符号链接替换与路径竞态。
        let opened_meta = file.metadata().map_err(store_err)?;
        if !opened_meta.file_type().is_file() {
            return Err(store_err("Hub 列表路径必须是普通文件"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if opened_meta.dev() != expected.dev || opened_meta.ino() != expected.ino {
                return Err(store_err("Hub 列表文件在读取期间被替换"));
            }
            if (opened_meta.mode() & 0o777) != 0o600 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(store_err)?;
            }
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(store_err)?;
        let hubs: Vec<HubConfig> = serde_json::from_slice(&bytes).map_err(store_err)?;
        let final_stamp = file
            .metadata()
            .ok()
            .map(|meta| stamp_from_metadata(&meta))
            .or(Some(expected));
        *cache = Some(CachedHubs {
            stamp: final_stamp,
            hubs: hubs.clone(),
        });
        Ok(hubs)
    }
}

/// 先校验再脱敏中继地址：仅原始空串或纯空白视作清空配置，非空输入须先通过传输层校验再剥离口令查询参数。
pub(crate) fn normalize_relay_url(
    raw: &str,
) -> Result<Option<String>, mesh_transport::TransportError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let validated = mesh_transport::validate_relay_url(raw)?;
    Ok(Some(mesh_transport::sanitize_relay_url_for_pairing(
        &validated,
    )))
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
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tmp") {
            continue;
        }
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let pid_part = rest.split('.').next().unwrap_or("");
        if include_current_pid || pid_part != my_pid {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 先写唯一 `0o600` 临时文件 + `sync_all` 再原子替换并 fsync 目录，避免异常掉电损坏本地凭证表。
/// 不在写入前清理当前 PID 的 `.tmp` 文件，防止同进程多 `FileHubStore` 实例并发写盘互相删除活跃临时文件。
fn write_private(path: &Path, hubs: &[HubConfig]) -> Result<(), ConnectorError> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(store_err("Hub 列表文件不得为符号链接"));
        }
        if !meta.file_type().is_file() {
            return Err(store_err("Hub 列表路径必须是普通文件"));
        }
    }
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
            crate::traits::NetworkMode::LanOnly,
            crate::traits::NetworkMode::RelayOnly,
            crate::traits::NetworkMode::Auto,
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

    #[test]
    fn network_patch_distinguishes_missing_null_and_url_and_name_rev_blocks_stale_overwrite()
    -> Result<(), Box<dyn std::error::Error>> {
        let missing: HubNetworkPatch = serde_json::from_value(serde_json::json!({}))?;
        assert_eq!(missing.relay_url, None);

        let cleared: HubNetworkPatch =
            serde_json::from_value(serde_json::json!({ "relayUrl": null }))?;
        assert_eq!(cleared.relay_url, Some(None));

        let dir = std::env::temp_dir().join(format!("mesh-patch-rev-{}", std::process::id()));
        let store = FileHubStore::in_app_dir(&dir);
        let mut h = hub("h1", "tok");
        h.relay_url = Some("wss://old.example.com".into());
        store.save(&h)?;

        // 省略字段保持既有 relay_url 不变。
        let kept = store.update_network("h1", missing)?;
        assert_eq!(kept.relay_url.as_deref(), Some("wss://old.example.com"));

        // 非法协议、含凭据 user:pass@、#片段、控制字符查询参数与仅路径/查询/片段输入均须返回 InvalidInput 且不破坏已存配置。
        for bad_raw in [
            "https://relay.example.com",
            "wss://user:pass@relay.example.com",
            "wss://relay.example.com#frag",
            "wss://relay.example.com?token=bad\r\nX-Inject:1",
            "/",
            "?token=abc",
            "#frag",
        ] {
            let patch: HubNetworkPatch =
                serde_json::from_value(serde_json::json!({ "relayUrl": bad_raw }))?;
            let bad = store
                .update_network("h1", patch)
                .expect_err("应拒绝非法中继地址");
            assert_eq!(bad.code, ErrorCode::InvalidInput, "输入 {bad_raw:?}");
            assert_eq!(
                store.list()?[0].relay_url.as_deref(),
                Some("wss://old.example.com")
            );
        }

        // 合法含 ?token= 的中继地址先通过校验，落盘时脱敏剥离查询参数。
        let with_token: HubNetworkPatch = serde_json::from_value(
            serde_json::json!({ "relayUrl": "wss://token.example.com/?token=secret" }),
        )?;
        assert_eq!(
            store.update_network("h1", with_token)?.relay_url.as_deref(),
            Some("wss://token.example.com")
        );

        // 纯空白字符串允许清空 relay_url。
        let blank_patch: HubNetworkPatch =
            serde_json::from_value(serde_json::json!({ "relayUrl": "   " }))?;
        assert_eq!(store.update_network("h1", blank_patch)?.relay_url, None);

        // 先恢复一个地址再验证显式 null 同样清空 relay_url。
        let restore: HubNetworkPatch =
            serde_json::from_value(serde_json::json!({ "relayUrl": "wss://old.example.com" }))?;
        assert_eq!(
            store.update_network("h1", restore)?.relay_url.as_deref(),
            Some("wss://old.example.com")
        );
        let wiped = store.update_network("h1", cleared)?;
        assert_eq!(wiped.relay_url, None);

        // 合法 wss:// 更新成功。
        let updated: HubNetworkPatch =
            serde_json::from_value(serde_json::json!({ "relayUrl": "wss://new.example.com" }))?;
        let saved = store.update_network("h1", updated)?;
        assert_eq!(saved.relay_url.as_deref(), Some("wss://new.example.com"));

        // 高修订号改名落盘后，迟到的低修订号旧改名必须被拒绝。
        let rev_old = next_name_rev();
        let rev_new = next_name_rev();
        assert!(store.sync_hub_name_rev("h1", "新主机名", rev_new)?);
        assert!(!store.sync_hub_name_rev("h1", "旧主机名", rev_old)?);
        assert_eq!(store.list()?[0].name, "新主机名");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
