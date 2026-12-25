//! 通用本机环回 MCP 宿主与标准 stdio 桥接底座。
//!
//! 统一提供并发限流 NDJSON 环回短连接服务、标准 JSON-RPC 2.0 stdio MCP 桥接循环、
//! 以及常量时间令牌校验原语，供 `workspace::bg_mcp` 与上层 `team` 直接复用。

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::{debug, warn};

use crate::fs_util::{remove_verified_file, write_private_atomic};

const MAX_REQ_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESP_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const WRITE_RESP_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_TIMEOUT_SLACK: Duration = Duration::from_secs(5);

/// 桥接子进程发往 Hub 环回服务的单次工具调用请求。
#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeRequest {
    pub token: String,
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Hub 环回服务返回给桥接子进程的调用结果。
#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeResponse {
    pub ok: bool,
    pub text: String,
}

impl BridgeResponse {
    fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
        }
    }
}

/// stdio MCP 桥接进程静态元信息配置。
pub struct StdioBridgeConfig {
    pub server_name: &'static str,
    pub instructions: &'static str,
    pub tools: Value,
    pub timeout: Duration,
    pub service_label: &'static str,
}

/// 常量时间令牌比对，拒绝空令牌并消除按字节短路的时序侧信道。
fn constant_time_token_eq(expected: &str, actual: &str) -> bool {
    let (a, b) = (expected.as_bytes(), actual.as_bytes());
    !a.is_empty() && bool::from(a.ct_eq(b))
}

/// 在派生服务协程**之前**预注册停机通知：之后任意时刻的 `notify_waiters` 都不会丢失。
pub fn arm_shutdown(notify: &Arc<Notify>) -> impl Future<Output = ()> + Send + Unpin + 'static {
    let mut fut = Box::pin(Arc::clone(notify).notified_owned());
    fut.as_mut().enable();
    fut
}

/// 令牌簿条目。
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
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn token_file_name(prefix: &str, key: &str) -> String {
    let digest = crate::util::sha256_hex(key.as_bytes());
    format!("{prefix}{}.token", &digest[..32])
}

fn remove_token_file(file: &Path) {
    if let Err(err) = remove_verified_file(file) {
        warn!(path = %file.display(), "回收环回令牌文件失败: {err}");
    }
}

/// 启动时清扫上次崩溃遗留的运行时普通文件（按前缀与后缀筛选，跳过软链）。
pub fn sweep_orphan_files(dir: &Path, prefix: &str, suffix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(prefix) && name.ends_with(suffix) {
            remove_token_file(&entry.path());
        }
    }
}

/// 启动时清扫上次崩溃遗留的 `.token` 凭据文件。
pub fn sweep_orphan_tokens(dir: &Path, prefix: &str) {
    sweep_orphan_files(dir, prefix, ".token");
}

/// 通用停机感知、并发限流、50ms 瞬时错误退避的回环 `accept` 循环（供 RPC 与 CDP 代理复用）。
pub(crate) async fn run_bounded_accept<S, T, F, A>(
    shutdown: S,
    max_conns: usize,
    label: &str,
    mut accept: A,
    on_accept: impl Fn(T, OwnedSemaphorePermit),
) where
    S: Future<Output = ()>,
    F: Future<Output = std::io::Result<T>>,
    A: FnMut() -> F,
{
    let limiter = Arc::new(Semaphore::new(max_conns));
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            res = async { accept().await } => match res {
                Ok(conn) => {
                    if let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() {
                        on_accept(conn, permit);
                    }
                }
                Err(err) => {
                    warn!("{label} accept 失败，50ms 后重试: {err}");
                    tokio::select! {
                        _ = &mut shutdown => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            },
        }
    }
}

/// 启动本机环回 NDJSON 监听循环，限制并发连接数、请求体积与单连接超时。
/// `shutdown` 为循环外一次性预注册的停机信号（见 [`arm_shutdown`]），循环内不会再出现丢通知窗口。
pub async fn serve_loopback_rpc<F, Fut>(
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send,
    conn_timeout: Duration,
    handler: Arc<F>,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BridgeResponse> + Send + 'static,
{
    run_bounded_accept(
        shutdown,
        MAX_CONCURRENT_CONNS,
        "环回 RPC",
        || listener.accept(),
        |(stream, _), permit| {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                handle_conn(stream, conn_timeout, handler, permit).await;
            });
        },
    )
    .await;
}

enum BoundedLineError {
    Eof,
    TooLarge,
    InvalidUtf8,
    Io(std::io::Error),
}

/// 按字节上限读入单行：先判定长度超限再执行 UTF-8 解码，防止多字节字符跨上限截断被误报为编码错误。
async fn read_bounded_utf8_line<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_bytes: usize,
) -> Result<String, BoundedLineError> {
    let mut limited = BufReader::new(reader.take((max_bytes + 1) as u64));
    let mut buf = Vec::new();
    let n = limited
        .read_until(b'\n', &mut buf)
        .await
        .map_err(BoundedLineError::Io)?;
    if n == 0 {
        return Err(BoundedLineError::Eof);
    }
    if buf.len() > max_bytes {
        return Err(BoundedLineError::TooLarge);
    }
    String::from_utf8(buf).map_err(|_| BoundedLineError::InvalidUtf8)
}

async fn handle_conn<F, Fut>(
    stream: TcpStream,
    conn_timeout: Duration,
    handler: Arc<F>,
    permit: OwnedSemaphorePermit,
) where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BridgeResponse> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + conn_timeout;
    let (reader, mut writer) = stream.into_split();
    let Ok(read_res) =
        tokio::time::timeout_at(deadline, read_bounded_utf8_line(reader, MAX_REQ_BYTES)).await
    else {
        return;
    };
    let line = match read_res {
        Ok(line) => line,
        Err(BoundedLineError::TooLarge) => {
            return write_resp(&mut writer, BridgeResponse::err("请求载荷超出上限")).await;
        }
        Err(BoundedLineError::InvalidUtf8) => {
            let err = BridgeResponse::err("请求格式无效: 非法 UTF-8 编码");
            return write_resp(&mut writer, err).await;
        }
        Err(BoundedLineError::Eof | BoundedLineError::Io(_)) => return,
    };

    let resp = match serde_json::from_str::<BridgeRequest>(&line) {
        // 工具执行放入独立任务并转移并发 permit：超时仅放弃回包不强杀工具，同时守住 MAX_CONCURRENT_CONNS 上限。
        Ok(req) => {
            let mut exec = tokio::spawn(async move {
                let _permit = permit;
                handler(req).await
            });
            match tokio::time::timeout_at(deadline, &mut exec).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => {
                    warn!("环回 MCP 工具执行异常中断: {err}");
                    BridgeResponse::err("工具执行异常中断")
                }
                Err(_) => BridgeResponse::err(
                    "等待工具结果超时；工具仍在 Hub 后台继续执行，请先查询状态再决定是否重试",
                ),
            }
        }
        Err(err) => {
            debug!("解析环回 MCP 请求失败: {err}");
            BridgeResponse::err(format!("请求格式无效: {err}"))
        }
    };
    // 写响应使用独立短超时，防止 exec 刚触及 deadline 时超时提示被已过期 deadline 立即中断。
    write_resp(&mut writer, resp).await;
}

async fn write_resp(writer: &mut tokio::net::tcp::OwnedWriteHalf, resp: BridgeResponse) {
    let Ok(mut payload) = serde_json::to_string(&resp) else {
        return;
    };
    payload.push('\n');
    let _ = tokio::time::timeout(WRITE_RESP_TIMEOUT, async {
        let _ = writer.write_all(payload.as_bytes()).await;
        let _ = writer.flush().await;
    })
    .await;
}

/// 桥接客户端等待超时（`conn_timeout + 5s`），确保客户端晚于服务端超时并收到明确回包。
fn client_rpc_timeout(conn_timeout: Duration) -> Duration {
    conn_timeout.saturating_add(CLIENT_TIMEOUT_SLACK)
}

/// 构造 MCP `initialize` 标准响应载荷。
pub fn initialize_result(server_name: &str, instructions: &str) -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": server_name,
            "version": crate::server_version()
        },
        "instructions": instructions
    })
}

/// 运行标准 stdio JSON-RPC 2.0 MCP 桥接循环，直到父 Agent 关闭 stdin。
pub async fn run_stdio_mcp_bridge(
    addr: &str,
    token: &str,
    config: StdioBridgeConfig,
) -> Result<(), String> {
    let loopback: SocketAddr = addr
        .parse()
        .map_err(|err| format!("无效的{}环回地址 {addr}: {err}", config.service_label))?;
    if !loopback.ip().is_loopback() {
        return Err(format!("安全策略拒绝连接非本机环回地址: {addr}"));
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);

    // 独立写协程串行刷新 stdout，允许多个 `tools/call` 并发转发不发生队头阻塞。
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(reply) = out_rx.recv().await {
            let Ok(mut encoded) = serde_json::to_string(&reply) else {
                continue;
            };
            encoded.push('\n');
            if stdout.write_all(encoded.as_bytes()).await.is_err() || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    let token = Arc::new(token.to_owned());
    let init_payload = initialize_result(config.server_name, config.instructions);
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("读取 MCP stdin 失败: {err}"))?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let _ = out_tx
                    .send(jsonrpc_err(
                        Value::Null,
                        -32700,
                        format!("Parse error: {err}"),
                    ))
                    .await;
                continue;
            }
        };
        let Some(id) = msg.get("id").filter(|v| !v.is_null()).cloned() else {
            // 通知类消息（如 notifications/initialized）无需回包。
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "tools/call" {
            let tool = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let arguments = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let tx = out_tx.clone();
            let tok = Arc::clone(&token);
            let timeout = client_rpc_timeout(config.timeout);
            let label = config.service_label;
            tokio::spawn(async move {
                let resp = forward_tool_call(loopback, &tok, tool, arguments, timeout, label).await;
                let _ = tx
                    .send(jsonrpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": resp.text }],
                            "isError": !resp.ok
                        }),
                    ))
                    .await;
            });
            continue;
        }
        let reply = match method {
            "initialize" => jsonrpc_ok(id, init_payload.clone()),
            "ping" => jsonrpc_ok(id, json!({})),
            "tools/list" => jsonrpc_ok(id, json!({ "tools": config.tools })),
            "resources/list" => jsonrpc_ok(id, json!({ "resources": [] })),
            "resources/templates/list" => jsonrpc_ok(id, json!({ "resourceTemplates": [] })),
            "prompts/list" => jsonrpc_ok(id, json!({ "prompts": [] })),
            _ => jsonrpc_err(id, -32601, format!("Method not found: {method}")),
        };
        let _ = out_tx.send(reply).await;
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn jsonrpc_err(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// 向 Hub 本机环回 RPC 转发单次工具调用（显式限制响应体积与超时）。
pub async fn forward_tool_call(
    addr: SocketAddr,
    token: &str,
    tool: String,
    arguments: Value,
    timeout: Duration,
    label: &str,
) -> BridgeResponse {
    let task = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|err| format!("连接 Hub {label}环回服务失败: {err}"))?;
        let mut encoded = serde_json::to_string(&BridgeRequest {
            token: token.to_owned(),
            tool,
            arguments,
        })
        .map_err(|err| err.to_string())?;
        encoded.push('\n');
        stream
            .write_all(encoded.as_bytes())
            .await
            .map_err(|err| format!("发送{label}请求失败: {err}"))?;
        stream
            .flush()
            .await
            .map_err(|err| format!("刷新{label}请求失败: {err}"))?;
        let resp_line = match read_bounded_utf8_line(stream, MAX_RESP_BYTES).await {
            Ok(line) => line,
            Err(BoundedLineError::TooLarge) => return Err(format!("{label}响应体积超出上限")),
            Err(BoundedLineError::Eof) => return Err(format!("读取{label}响应失败: 连接提前关闭")),
            Err(BoundedLineError::InvalidUtf8) => {
                return Err(format!("读取{label}响应失败: 非法 UTF-8 编码"));
            }
            Err(BoundedLineError::Io(err)) => return Err(format!("读取{label}响应失败: {err}")),
        };
        serde_json::from_str::<BridgeResponse>(&resp_line)
            .map_err(|err| format!("解析{label}响应失败: {err}"))
    };
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(text)) => BridgeResponse::err(text),
        Err(_) => BridgeResponse::err(format!("调用 Hub {label}服务超时")),
    }
}

#[cfg(test)]
#[path = "loopback_mcp_tests.rs"]
mod tests;
