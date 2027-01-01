//! `loopback_mcp` 共享支撑原语：行边界读写与 JSON-RPC 容错解析、分层并发配额、按键隔离的常量时间令牌簿。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::warn;

use crate::fs_util::{remove_verified_file, write_private_atomic};
use crate::util::lock_unpoisoned;

pub(super) const MAX_CONCURRENT_CONNS: usize = 128;
pub(super) const MAX_UNAUTH_CONNS: usize = 16;
pub(super) const MAX_EXEC_PER_SESSION: usize = 64;

#[derive(Debug)]
pub(super) enum BoundedLineError {
    Eof,
    TooLarge,
    InvalidUtf8,
    Io(std::io::Error),
}

/// 按字节上限读入单行：正文上限为 `max_bytes`（不将行尾 `\n` 或 `\r\n` 计入正文长度），
/// 先判定长度超限再执行 UTF-8 解码，防止多字节字符跨上限截断被误报为编码错误。
pub(super) async fn read_bounded_utf8_line<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_bytes: usize,
) -> Result<String, BoundedLineError> {
    let mut limited = BufReader::new(reader.take((max_bytes + 2) as u64));
    let mut buf = Vec::new();
    let n = limited
        .read_until(b'\n', &mut buf)
        .await
        .map_err(BoundedLineError::Io)?;
    if n == 0 {
        return Err(BoundedLineError::Eof);
    }
    let payload_len = if buf.ends_with(b"\r\n") {
        buf.len() - 2
    } else if buf.ends_with(b"\n") {
        buf.len() - 1
    } else {
        buf.len()
    };
    if payload_len > max_bytes {
        return Err(BoundedLineError::TooLarge);
    }
    String::from_utf8(buf).map_err(|_| BoundedLineError::InvalidUtf8)
}

pub(super) enum StdioAction {
    Skip,
    Reply(Value),
    Call {
        id: Value,
        method: String,
        msg: Value,
    },
}

/// 容错解析单行 stdio JSON-RPC：非 UTF-8 返回 `-32700`，非对象/批量数组与显式 `id: null` 返回 `-32600`（BUG-467）。
pub(super) fn parse_stdio_message(buf: &[u8]) -> StdioAction {
    let Ok(line) = std::str::from_utf8(buf) else {
        return StdioAction::Reply(jsonrpc_err(
            Value::Null,
            -32700,
            "Parse error: invalid UTF-8".into(),
        ));
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return StdioAction::Skip;
    }
    let msg = match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => v,
        Err(err) => {
            return StdioAction::Reply(jsonrpc_err(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            ));
        }
    };
    if !msg.is_object() {
        return StdioAction::Reply(jsonrpc_err(Value::Null, -32600, "Invalid Request".into()));
    }
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return StdioAction::Reply(jsonrpc_err(
            Value::Null,
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"".into(),
        ));
    }
    let id = match msg.get("id") {
        None => return StdioAction::Skip,
        Some(v) if v.is_string() || v.is_number() => v.clone(),
        Some(_) => {
            return StdioAction::Reply(jsonrpc_err(
                Value::Null,
                -32600,
                "Invalid Request: id must be string or number".into(),
            ));
        }
    };
    let Some(method) = msg
        .get("method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return StdioAction::Reply(jsonrpc_err(
            id,
            -32600,
            "Invalid Request: method must be a non-empty string".into(),
        ));
    };
    StdioAction::Call { id, method, msg }
}

pub(super) fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub(super) fn jsonrpc_err(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// 从任意异步缓冲流读取单行（按内容长度校验 `max_bytes` 并排除 `\n` 前的 `\r`；超限时丢弃整行直到 `\n` 并返回 `Ok(Some(true))`）。
pub(super) async fn read_bounded_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<bool>, std::io::Error> {
    buf.clear();
    let mut chunk = [0u8; 8192];
    let mut overflow = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            if !overflow && buf.len() > max_bytes {
                overflow = true;
            }
            return if buf.is_empty() && !overflow {
                Ok(None)
            } else {
                Ok(Some(overflow))
            };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            let ends_with_cr = if pos > 0 {
                avail[pos - 1] == b'\r'
            } else {
                buf.last() == Some(&b'\r')
            };
            let content_len = buf.len() + pos - usize::from(ends_with_cr);
            if !overflow && content_len <= max_bytes {
                buf.extend_from_slice(&avail[..take]);
            } else {
                overflow = true;
            }
            reader.consume(take);
            return Ok(Some(overflow));
        }
        let n = avail.len().min(chunk.len());
        chunk[..n].copy_from_slice(&avail[..n]);
        reader.consume(n);
        if !overflow && buf.len() + n <= max_bytes + 1 {
            buf.extend_from_slice(&chunk[..n]);
        } else {
            overflow = true;
        }
    }
}

/// 从 stdio 缓冲流读取单行（超过 `max_bytes` 时丢弃整行直到 `\n` 并返回 `Ok(Some(true))`）。
pub(super) async fn read_stdio_bounded_line(
    reader: &mut BufReader<tokio::io::Stdin>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<bool>, std::io::Error> {
    read_bounded_line(reader, buf, max_bytes).await
}

/// 按会话（令牌 SHA-256 摘要）跟踪并发工具执行数的 RAII 守卫。
pub(super) struct SessionExecPermit {
    limiter: Arc<StdMutex<HashMap<String, usize>>>,
    key: String,
}

impl Drop for SessionExecPermit {
    fn drop(&mut self) {
        let mut counts = lock_unpoisoned(&self.limiter);
        if let Some(count) = counts.get_mut(&self.key) {
            if *count <= 1 {
                counts.remove(&self.key);
            } else {
                *count -= 1;
            }
        }
    }
}

/// 环回 RPC 共享并发配额账本（杜绝未鉴权连接占满全部许可及单会话打满饿死其他会话）。
pub(super) struct LoopbackQuota {
    global: Arc<Semaphore>,
    unauth: Arc<Semaphore>,
    per_session: Arc<StdMutex<HashMap<String, usize>>>,
    max_per_session: usize,
}

impl LoopbackQuota {
    pub(super) fn new(max_global: usize, max_unauth: usize, max_per_session: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(max_global)),
            unauth: Arc::new(Semaphore::new(max_unauth)),
            per_session: Arc::new(StdMutex::new(HashMap::new())),
            max_per_session,
        }
    }

    pub(super) fn default_limits() -> Self {
        Self::new(MAX_CONCURRENT_CONNS, MAX_UNAUTH_CONNS, MAX_EXEC_PER_SESSION)
    }

    pub(super) fn try_acquire_global(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.global).try_acquire_owned().ok()
    }

    pub(super) fn try_acquire_unauth(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.unauth).try_acquire_owned().ok()
    }

    pub(super) fn try_acquire_session(&self, token: &str) -> Option<SessionExecPermit> {
        let key = crate::util::sha256_hex(token.as_bytes());
        let mut counts = lock_unpoisoned(&self.per_session);
        let cur = counts.get(&key).copied().unwrap_or(0);
        if cur >= self.max_per_session {
            return None;
        }
        counts.insert(key.clone(), cur + 1);
        Some(SessionExecPermit {
            limiter: Arc::clone(&self.per_session),
            key,
        })
    }
}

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

/// 每代令牌独立文件，旧写入迟到也无法覆盖或删除重签的文件。
pub(crate) struct TokenFile {
    path: PathBuf,
    value: String,
    gate: Arc<StdMutex<()>>,
}

impl TokenFile {
    pub(crate) fn is_current(&self, book: &TokenBook<Arc<StdMutex<()>>>, key: &str) -> bool {
        book.entries
            .get(key)
            .is_some_and(|e| Arc::ptr_eq(&self.gate, &e.meta))
    }
    pub(crate) fn write_if_current(&self, current: impl Fn() -> bool) -> Option<PathBuf> {
        let _gate = lock_unpoisoned(&self.gate);
        if !current() {
            return None;
        }
        write_private_atomic(&self.path, self.value.as_bytes()).ok()?;
        if !current() {
            remove_token_file(&self.path);
            return None;
        }
        Some(self.path.clone())
    }
}

impl TokenBook<Arc<StdMutex<()>>> {
    pub(crate) fn prepare_file(
        &mut self,
        key: &str,
        dir: &Path,
        prefix: &str,
    ) -> Option<TokenFile> {
        let entry = self.entries.entry(key.to_owned()).or_insert_with(|| {
            let value = crate::util::random_token();
            let file = Some(dir.join(token_file_name(prefix, &value)));
            TokenEntry {
                value,
                file,
                meta: Arc::default(),
            }
        });
        Some(TokenFile {
            value: entry.value.clone(),
            gate: entry.meta.clone(),
            path: entry.file.clone()?,
        })
    }
}

impl<Meta> TokenBook<Meta> {
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }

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
