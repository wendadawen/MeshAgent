//! crate 根级零业务基础工具函数，供各层共享以消除重复微型轮子。

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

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

/// 读取当前用户主目录（依次检查 `HOME` 与 `USERPROFILE`，忽略空字符串）。
pub(crate) fn home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(key)
            && !home.trim().is_empty()
        {
            return Some(PathBuf::from(home));
        }
    }
    None
}
