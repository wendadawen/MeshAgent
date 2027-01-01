//! Link 本地保存的 Hub 列表与凭证：应用数据目录下仅本机用户可读写的 `hubs-v4.json`。
//!
//! 桌面端与移动端共用，不依赖具体界面框架。

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::notify::target::{MAX_TITLE_CHARS, sanitize_notice_text};
#[cfg(unix)]
use crate::store_fs::tighten_file_mode_0600;
use crate::store_fs::{
    MAX_STORE_BYTES, cleanup_stale_tmps, ensure_regular_single_link, ensure_safe_parent_dir,
    lock_store_exclusive, open_read_no_follow, quarantine_corrupt_file, store_err, write_private,
};
use crate::traits::{ConnectorError, HubConfig, HubEntry, HubNetworkPatch};
use mesh_protocol::{ErrorCode, ErrorPayload};

/// 动态同步保存的局域网历史地址数量上限（优先保留最新探测到的地址）。
pub(crate) const MAX_SYNCED_LAN_URLS: usize = 8;

/// 回环地址只能作为候选，无法判断是否同机。
pub(crate) fn allows_lan_discovery(cfg: &HubConfig) -> bool {
    cfg.network_mode != crate::traits::NetworkMode::RelayOnly && !cfg.hub_id.trim().is_empty()
}

/// 将 Hub 实时上报或局域网发现的新非回环地址合并到既有 `lan_urls`（有变化时返回 `Some(merged)`）。
pub(crate) fn merge_synced_lan_urls(
    current: &[String],
    fresh_remote: &[String],
) -> Option<Vec<String>> {
    let mut normalized = Vec::with_capacity(fresh_remote.len());
    for raw in fresh_remote {
        if let Some(url) = mesh_transport::normalize_remote_lan_ws_url(raw)
            && !normalized.contains(&url)
        {
            normalized.push(url);
        }
    }
    if normalized.is_empty() {
        return None;
    }
    let mut merged = merge_lan_urls(normalized, current);
    merged.truncate(MAX_SYNCED_LAN_URLS);
    (merged != current).then_some(merged)
}

/// 合并运行态同步地址与配置列表（优先保留最新同步地址并去重截断）。
pub(crate) fn combine_lan_urls(
    primary: Option<&[String]>,
    a: &[String],
    b: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    for slice in primary.into_iter().chain([a, b]) {
        for raw in slice {
            if !out.contains(raw) {
                out.push(raw.clone());
            }
        }
    }
    out.truncate(MAX_SYNCED_LAN_URLS);
    out
}

/// 判断传入配置与运行态槽位是否为同一目标连接（允许 `lan_urls` 因异步落盘滞后而为已同步地址的子集）。
pub(crate) fn is_same_live_target(
    existing: &HubConfig,
    synced_lan: Option<&[String]>,
    incoming: &HubConfig,
) -> bool {
    if existing.same_connection_target(incoming) {
        return true;
    }
    if existing.hub_id != incoming.hub_id
        || existing.relay_url != incoming.relay_url
        || existing.hub_pub_key != incoming.hub_pub_key
        || existing.token != incoming.token
        || existing.network_mode != incoming.network_mode
    {
        return false;
    }
    if incoming.lan_urls.is_empty() && !existing.lan_urls.is_empty() {
        return false;
    }
    incoming
        .lan_urls
        .iter()
        .all(|u| existing.lan_urls.contains(u) || synced_lan.is_some_and(|s| s.contains(u)))
}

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

/// 基于本地私有文件的 Hub 列表存储（按文件元数据指纹做内存缓存，并经 `hubs-v4.json.lock` 跨实例串行化写操作）。
pub struct FileHubStore {
    path: PathBuf,
    write_lock: Mutex<StoreState>,
}

impl FileHubStore {
    /// 新一代 Link 不导入旧 Hub 配对。文件名只在连接层定义一次。
    pub fn in_app_dir(dir: &Path) -> Self {
        let path = dir.join("hubs-v4.json");
        cleanup_stale_tmps(&path);
        Self {
            path,
            write_lock: Mutex::new(StoreState::default()),
        }
    }

    fn file_stamp(&self) -> Result<Option<FileStamp>, ConnectorError> {
        ensure_safe_parent_dir(&self.path, false)?;
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(store_err(err)),
        };
        ensure_regular_single_link(&meta)?;
        Ok(Some(stamp_from_metadata(&meta)))
    }

    /// 跨实例独占锁保护下读改写整份列表，同一时刻只允许一个写入者。
    fn update<R>(
        &self,
        change: impl FnOnce(&mut StoreState, &mut Vec<HubConfig>) -> R,
    ) -> Result<R, ConnectorError> {
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let _flock = lock_store_exclusive(&self.path)?;
        #[cfg(not(unix))]
        {
            state.cache = None;
        }
        let mut hubs = self.read_locked(&mut state.cache, true)?;
        let out = change(&mut state, &mut hubs);
        self.commit_locked(&mut state.cache, hubs)?;
        Ok(out)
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

    /// 按添加顺序列出已保存的 Hub（已按 `hub_id` 去重）。
    pub(crate) fn list(&self) -> Result<Vec<HubConfig>, ConnectorError> {
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        self.read_locked(&mut state.cache, false)
    }

    /// 判断指定 `hub_id` 是否在已配对列表中（命中内存缓存时无需读盘）。
    pub fn has_hub(&self, hub_id: &str) -> bool {
        self.list()
            .map(|list| list.iter().any(|entry| entry.hub_id == hub_id))
            .unwrap_or(false)
    }

    /// 判断指定 `hub_id` 是否已配对且钉扎了匹配的 Hub 公钥（仅核对去重后的权威条目）。
    pub(crate) fn has_pinned_hub(
        &self,
        hub_id: &str,
        hub_pub_key: &str,
    ) -> Result<bool, ConnectorError> {
        Ok(self
            .list()?
            .into_iter()
            .find(|hub| hub.hub_id == hub_id)
            .is_some_and(|hub| hub.hub_pub_key.as_deref() == Some(hub_pub_key)))
    }

    /// 新增或更新（同一 `hub_id` 保留已配置中继/网络模式并去重合并局域网地址，推进名称修订号屏蔽在途旧改名任务）。
    pub(crate) fn save(
        &self,
        hub: &HubConfig,
    ) -> Result<(HubConfig, Option<String>), ConnectorError> {
        self.update(|state, hubs| {
            state.name_revs.insert(hub.hub_id.clone(), next_name_rev());
            // 仅向同节点、同固定公钥的 Hub 确认旧凭证替换。
            let previous = hubs
                .iter()
                .find(|old| {
                    old.hub_id == hub.hub_id
                        && hub.hub_pub_key.is_some()
                        && old.hub_pub_key == hub.hub_pub_key
                })
                .and_then(|old| old.token.clone());
            (upsert_hub(hubs, hub.clone()), previous)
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

    /// 带单调修订号守卫的原子改名：净化控制符/ANSI/BiDi 并拒绝低修订号旧名称覆盖新名称。
    pub(crate) fn sync_hub_name_rev(
        &self,
        hub_id: &str,
        name: &str,
        rev: u64,
    ) -> Result<bool, ConnectorError> {
        let cleaned = sanitize_notice_text(name, MAX_TITLE_CHARS);
        if cleaned.is_empty() {
            return Ok(false);
        }
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let _flock = lock_store_exclusive(&self.path)?;
        if state.name_revs.get(hub_id).is_some_and(|&prev| rev < prev) {
            return Ok(false);
        }
        #[cfg(not(unix))]
        {
            state.cache = None;
        }
        let mut hubs = self.read_locked(&mut state.cache, true)?;
        let Some(target) = hubs.iter_mut().find(|item| item.hub_id == hub_id) else {
            state.name_revs.insert(hub_id.to_owned(), rev);
            return Ok(false);
        };
        if target.name == cleaned {
            state.name_revs.insert(hub_id.to_owned(), rev);
            return Ok(false);
        }
        target.name = cleaned;
        self.commit_locked(&mut state.cache, hubs)?;
        state.name_revs.insert(hub_id.to_owned(), rev);
        Ok(true)
    }

    /// 将 Hub 实时上报或局域网发现的非回环局域网地址原子合并落盘（无变化时不写盘）。
    pub(crate) fn sync_hub_lan_urls(
        &self,
        hub_id: &str,
        fresh_remote: &[String],
    ) -> Result<bool, ConnectorError> {
        let mut changed = false;
        let _ = self.mutate_hub(hub_id, |hub| {
            if let Some(merged) = merge_synced_lan_urls(&hub.lan_urls, fresh_remote) {
                hub.lan_urls = merged;
                changed = true;
                true
            } else {
                false
            }
        })?;
        Ok(changed)
    }

    /// 跨实例锁内原子更新单个已保存 Hub 的局部字段（闭包返回 `true` 才写盘），杜绝丢失更新。
    fn mutate_hub(
        &self,
        hub_id: &str,
        change: impl FnOnce(&mut HubConfig) -> bool,
    ) -> Result<Option<HubConfig>, ConnectorError> {
        let mut state = self
            .write_lock
            .lock()
            .map_err(|_| ConnectorError::Store("Hub 列表锁异常".into()))?;
        let _flock = lock_store_exclusive(&self.path)?;
        #[cfg(not(unix))]
        {
            state.cache = None;
        }
        let mut hubs = self.read_locked(&mut state.cache, true)?;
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
        let deduped = dedup_hubs(hubs);
        write_private(&self.path, &deduped)?;
        *cache = Some(CachedHubs {
            stamp: self.file_stamp()?,
            hubs: deduped,
        });
        Ok(())
    }

    fn read_locked(
        &self,
        cache: &mut Option<CachedHubs>,
        flock_held: bool,
    ) -> Result<Vec<HubConfig>, ConnectorError> {
        for attempt in 0..2 {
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
            let file = match open_read_no_follow(&self.path) {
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
            let opened_meta = file.metadata().map_err(store_err)?;
            ensure_regular_single_link(&opened_meta)?;
            if opened_meta.len() > MAX_STORE_BYTES {
                return Err(store_err("Hub 列表文件超出大小上限"));
            }
            #[cfg(unix)]
            let opened_meta = {
                use std::os::unix::fs::MetadataExt;
                if opened_meta.dev() != expected.dev || opened_meta.ino() != expected.ino {
                    if attempt == 0 {
                        *cache = None;
                        continue;
                    }
                    return Err(store_err("Hub 列表文件在读取期间被替换"));
                }
                // 自愈剥离非 0o600 权限位并刷新元数据快照，确保后续缓存指纹与落盘文件一致。
                tighten_file_mode_0600(&file, opened_meta)?
            };
            let mut bytes = Vec::new();
            file.take(MAX_STORE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(store_err)?;
            if bytes.len() as u64 > MAX_STORE_BYTES {
                return Err(store_err("Hub 列表文件超出大小上限"));
            }
            let parsed: Vec<HubConfig> = match serde_json::from_slice(&bytes) {
                Ok(list) => list,
                Err(err) => {
                    // 仅在持有跨实例独占锁且复核仍为原 (dev, ino) 时才允许隔离，防误删并发写入的新文件。
                    let _guard = if flock_held {
                        None
                    } else {
                        Some(lock_store_exclusive(&self.path)?)
                    };
                    let still_same =
                        std::fs::symlink_metadata(&self.path)
                            .ok()
                            .is_some_and(|cur| {
                                if ensure_regular_single_link(&cur).is_err() {
                                    return false;
                                }
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::MetadataExt as _;
                                    cur.dev() == opened_meta.dev()
                                        && cur.ino() == opened_meta.ino()
                                        && cur.len() == opened_meta.len()
                                }
                                #[cfg(not(unix))]
                                {
                                    cur.len() == opened_meta.len()
                                        && cur.modified().ok() == opened_meta.modified().ok()
                                }
                            });
                    if !still_same {
                        *cache = None;
                        if attempt == 0 {
                            continue;
                        }
                        return Err(store_err("Hub 列表文件在读取期间被替换"));
                    }
                    tracing::warn!("Hub 列表文件已损坏，已隔离备份并恢复为空列表: {err}");
                    quarantine_corrupt_file(&self.path, &opened_meta);
                    *cache = Some(CachedHubs {
                        stamp: None,
                        hubs: Vec::new(),
                    });
                    return Ok(Vec::new());
                }
            };
            let hubs = dedup_hubs(parsed);
            // 仅当落盘后 metadata 指纹仍与 opened_meta 一致时才写入缓存，彻底消除并发替换导致缓存投毒。
            let opened_stamp = stamp_from_metadata(&opened_meta);
            let final_matches =
                std::fs::symlink_metadata(&self.path)
                    .ok()
                    .is_some_and(|final_meta| {
                        ensure_regular_single_link(&final_meta).is_ok()
                            && stamp_from_metadata(&final_meta) == opened_stamp
                    });
            if final_matches {
                *cache = Some(CachedHubs {
                    stamp: Some(opened_stamp),
                    hubs: hubs.clone(),
                });
                return Ok(hubs);
            }
            *cache = None;
            if attempt == 0 {
                continue;
            }
            return Ok(hubs);
        }
        Err(store_err("Hub 列表文件在读取期间被替换"))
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

/// 按 `hub_id` 去重（保留首条权威记录），防止重复项致 `has_pinned_hub` 信任已废弃旧公钥。
fn dedup_hubs(hubs: Vec<HubConfig>) -> Vec<HubConfig> {
    let mut seen = HashSet::with_capacity(hubs.len());
    hubs.into_iter()
        .filter(|hub| seen.insert(hub.hub_id.clone()))
        .collect()
}

fn merge_lan_urls(primary: Vec<String>, existing: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(primary.len() + existing.len());
    let mut merged = Vec::with_capacity(primary.len() + existing.len());
    for url in primary.into_iter().chain(existing.iter().cloned()) {
        let trimmed = url.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            merged.push(trimmed.to_owned());
        }
    }
    merged
}

fn upsert_hub(hubs: &mut Vec<HubConfig>, mut hub: HubConfig) -> HubConfig {
    let id = hub.hub_id.clone();
    if let Some(pos) = hubs.iter().position(|item| item.hub_id == id) {
        let prev = &hubs[pos];
        hub.lan_urls = merge_lan_urls(hub.lan_urls, &prev.lan_urls);
        hub.relay_url = hub.relay_url.or_else(|| prev.relay_url.clone());
        hub.network_mode = prev.network_mode;
        hubs[pos] = hub.clone();
        let mut idx = 0;
        hubs.retain(|item| {
            let keep = idx == pos || item.hub_id != id;
            idx += 1;
            keep
        });
    } else {
        hub.lan_urls = merge_lan_urls(hub.lan_urls, &[]);
        hubs.push(hub.clone());
    }
    hub
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
