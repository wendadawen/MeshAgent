//! 按键隔离的环回鉴权令牌簿（常量时间比对、落盘 `0600` 私有文件与吊销自动回收）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use subtle::ConstantTimeEq;
use tracing::warn;

use crate::fs_util::{remove_verified_file, write_private_atomic};

/// 常量时间令牌比对，拒绝空令牌并消除按字节短路的时序侧信道。
fn constant_time_token_eq(expected: &str, actual: &str) -> bool {
    let (a, b) = (expected.as_bytes(), actual.as_bytes());
    !a.is_empty() && bool::from(a.ct_eq(b))
}

struct TokenEntry<Meta> {
    value: String,
    file: Option<PathBuf>,
    meta: Meta,
}

/// 按键（父会话/会话编号）隔离的环回鉴权令牌簿：支持落盘 `0600` 私有文件或纯内存签发，
/// 统一采用常量时间比对，吊销与停机时自动回收凭据文件。
pub struct TokenBook<Meta> {
    entries: HashMap<String, TokenEntry<Meta>>,
}

impl<Meta> Default for TokenBook<Meta> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<Meta> TokenBook<Meta> {
    fn upsert_entry(
        &mut self,
        key: &str,
        file: Option<PathBuf>,
        replace_meta: bool,
        make_meta: impl FnOnce() -> Meta,
    ) -> Option<&TokenEntry<Meta>> {
        if let Some(entry) = self.entries.get_mut(key) {
            if let Some(path) = file {
                write_private_atomic(&path, entry.value.as_bytes()).ok()?;
                entry.file = Some(path);
            }
            if replace_meta {
                entry.meta = make_meta();
            }
            return self.entries.get(key);
        }
        let value = crate::util::random_token();
        if let Some(path) = &file {
            write_private_atomic(path, value.as_bytes()).ok()?;
        }
        self.entries.insert(
            key.to_owned(),
            TokenEntry {
                value,
                file,
                meta: make_meta(),
            },
        );
        self.entries.get(key)
    }

    /// 为 `key` 签发或复用令牌，落盘到 `dir/<prefix><sha256>.token` 并刷新绑定元数据；写盘失败返回 `None`。
    pub fn ensure(&mut self, key: &str, dir: &Path, prefix: &str, meta: Meta) -> Option<PathBuf> {
        let file = dir.join(token_file_name(prefix, key));
        self.upsert_entry(key, Some(file), true, || meta)?
            .file
            .clone()
    }

    /// 为 `key` 签发或复用落盘令牌（仅首次创建时调用 `make_meta` 构造元数据，兼容已有纯内存条目升级落盘）。
    pub fn ensure_file_with(
        &mut self,
        key: &str,
        dir: &Path,
        prefix: &str,
        make_meta: impl FnOnce() -> Meta,
    ) -> Option<PathBuf> {
        let file = dir.join(token_file_name(prefix, key));
        self.upsert_entry(key, Some(file), false, make_meta)?
            .file
            .clone()
    }

    /// 为 `key` 签发或复用纯内存令牌（不落盘）；仅首次创建时调用 `make_meta` 生成绑定元数据。
    pub fn ensure_in_memory_with(&mut self, key: &str, make_meta: impl FnOnce() -> Meta) -> String {
        self.upsert_entry(key, None, false, make_meta)
            .map(|e| e.value.clone())
            .unwrap_or_default()
    }

    /// 常量时间比对并反查令牌绑定的键与元数据（遍历全部条目，不按命中位置短路）。
    pub fn resolve(&self, candidate: &str) -> Option<(&str, &Meta)> {
        let mut matched = None;
        for (key, entry) in &self.entries {
            if constant_time_token_eq(&entry.value, candidate) {
                matched = Some((key.as_str(), &entry.meta));
            }
        }
        matched
    }

    /// 吊销单个键的令牌，回收凭据文件并返回绑定的元数据（便于通知取消通道）。
    pub fn revoke_returning_meta(&mut self, key: &str) -> Option<Meta> {
        let entry = self.entries.remove(key)?;
        if let Some(file) = &entry.file {
            remove_token_file(file);
        }
        Some(entry.meta)
    }

    /// 吊销单个键的令牌并删除凭据文件。
    pub fn revoke(&mut self, key: &str) {
        let _ = self.revoke_returning_meta(key);
    }

    /// 吊销全部令牌并回收凭据文件，同时返回所有绑定元数据（供活跃连接广播关闭通知）。
    pub fn revoke_all_returning_meta(&mut self) -> Vec<Meta> {
        let mut metas = Vec::with_capacity(self.entries.len());
        for (_, entry) in self.entries.drain() {
            if let Some(file) = &entry.file {
                remove_token_file(file);
            }
            metas.push(entry.meta);
        }
        metas
    }

    /// 吊销全部令牌并回收凭据文件。
    pub fn revoke_all(&mut self) {
        let _ = self.revoke_all_returning_meta();
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn token_file_name(prefix: &str, key: &str) -> String {
    let digest = crate::util::sha256_hex(key.as_bytes());
    format!("{prefix}{}.token", &digest[..32])
}

pub(super) fn remove_token_file(file: &Path) {
    if let Err(err) = remove_verified_file(file) {
        warn!(path = %file.display(), "回收环回令牌文件失败: {err}");
    }
}
