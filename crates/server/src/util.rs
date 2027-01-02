//! crate 根级零业务基础工具函数，供各层共享以消除重复微型轮子。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use sha2::{Digest, Sha256};
use uuid::Uuid;

/// 忽略 poison 状态获取互斥锁守卫（服务内部状态在异常后仍保持自洽，避免级联崩溃）。
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// 当前 UTC 毫秒时间戳（`bg_tasks/clock.rs` 保留独立测试暂停时钟，不由此替代）。
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 生成 256-bit 十六进制随机令牌（两个 UUID v4 拼接）。
pub(crate) fn random_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// 计算字节切片的 SHA-256 小写十六进制摘要。
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// 零堆分配字节计数写入器，供 JSON 序列化体量统计与历史分页预算共用。
pub(crate) struct CountingWriter(pub(crate) usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 统计紧凑 JSON 序列化后的字节数（零堆分配；序列化失败返回 0）。
pub(crate) fn json_serialized_len<T: serde::Serialize>(val: &T) -> usize {
    let mut writer = CountingWriter(0);
    if serde_json::to_writer(&mut writer, val).is_ok() {
        writer.0
    } else {
        0
    }
}

/// 统计带缩进格式化 JSON 序列化后的字节数（零堆分配；序列化失败返回 0）。
pub(crate) fn pretty_json_len<T: serde::Serialize>(val: &T) -> usize {
    let mut writer = CountingWriter(0);
    if serde_json::to_writer_pretty(&mut writer, val).is_ok() {
        writer.0
    } else {
        0
    }
}

/// 去除首尾空白并按 Unicode 字符上限截断，超出时末尾附加 `…`。
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// 按完整 UTF-8 字符边界截取字节前缀，绝不在多字节字符中间切分。
pub(crate) fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 按完整 UTF-8 字符边界截取前缀，返回 `(子串, 是否发生截断)`。
pub fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> (&str, bool) {
    let prefix = truncate_utf8(text, max_bytes);
    (prefix, prefix.len() < text.len())
}

/// 按完整 UTF-8 字符边界截取末尾，返回 `(子串, 是否发生截断)`。
pub fn truncate_utf8_tail(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (&text[start..], true)
}

/// 读取当前用户主目录（依次检查 `HOME` 与 `USERPROFILE`，忽略空字符串）。
pub fn home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(key)
            && !home.trim().is_empty()
        {
            return Some(PathBuf::from(home));
        }
    }
    None
}

/// 按字符串键隔离的弱引用异步互斥锁表：所有持有者释放后自动回收，不留永久墓碑。
#[derive(Default)]
pub struct KeyedLocks {
    locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl KeyedLocks {
    /// 获取或新建指定键对应的异步互斥锁，并清理已无强引用的陈旧表项。
    pub fn get_or_create(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock_unpoisoned(&self.locks);
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// 仅在指定键当前存在活跃锁时返回该锁（不创建新表项）。
    pub fn get_existing(&self, key: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        lock_unpoisoned(&self.locks)
            .get(key)
            .and_then(Weak::upgrade)
    }

    /// 若指定键已无活跃强引用则立即移除其弱引用槽位。
    pub fn prune(&self, key: &str) {
        let mut locks = lock_unpoisoned(&self.locks);
        if locks.get(key).is_some_and(|weak| weak.strong_count() == 0) {
            locks.remove(key);
        }
    }
}

/// 读取可选的正整数参数（缺省或 `null` 返回 `None`，非正整数报错）。
pub(crate) fn optional_positive_usize(
    args: &serde_json::Value,
    key: &str,
) -> Result<Option<usize>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(n) = val.as_u64().filter(|&n| n >= 1) else {
        return Err(format!("参数 {key} 必须为 >= 1 的正整数"));
    };
    Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_prefix_and_tail_respect_char_boundaries() {
        let sample = "你好世界🚀测试";
        assert_eq!(truncate_utf8_prefix(sample, 10), ("你好世", true));
        assert_eq!(truncate_utf8_prefix(sample, 22), (sample, false));
        assert_eq!(truncate_utf8_tail(sample, 8), ("测试", true));
        assert_eq!(truncate_utf8_tail(sample, 10), ("🚀测试", true));
        assert_eq!(truncate_utf8_tail(sample, 100), (sample, false));
        assert_eq!(truncate_utf8_tail(sample, 0), ("", true));
    }

    #[test]
    fn keyed_locks_reuses_live_lock_and_reclaims_released_entries() {
        let locks = KeyedLocks::default();
        assert!(locks.get_existing("s1").is_none());
        let first = locks.get_or_create("s1");
        let second = locks.get_or_create("s1");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(locks.get_existing("s1").is_some());
        drop(first);
        drop(second);
        assert!(locks.get_existing("s1").is_none());
        locks.prune("s1");
        assert!(lock_unpoisoned(&locks.locks).is_empty());
    }

    #[test]
    fn json_len_helpers_match_serialized_bytes() {
        let val = serde_json::json!({
            "name": "中文测试",
            "items": [1, 2, 3],
            "nested": { "ok": true }
        });
        assert_eq!(
            json_serialized_len(&val),
            serde_json::to_vec(&val).unwrap().len()
        );
        assert_eq!(
            pretty_json_len(&val),
            serde_json::to_vec_pretty(&val).unwrap().len()
        );
    }
}
