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
use tokio::sync::{Notify, Semaphore, mpsc};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::workspace::private_fs::{remove_verified_file, write_private_atomic};

const MAX_REQ_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESP_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;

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

/// stdio MCP 桥接进程静态元信息配置。
pub struct StdioBridgeConfig {
    pub server_name: &'static str,
    pub instructions: &'static str,
    pub tools: Value,
    pub timeout: Duration,
    pub service_label: &'static str,
}

/// 常量时间令牌比对，拒绝空令牌并消除按字节短路的时序侧信道。
pub fn constant_time_token_eq(expected: &str, actual: &str) -> bool {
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
    /// 为 `key` 签发或复用令牌，落盘到 `dir/<prefix><sha256>.token` 并刷新绑定元数据；写盘失败返回 `None`。
    pub fn ensure(&mut self, key: &str, dir: &Path, prefix: &str, meta: Meta) -> Option<PathBuf> {
        if let Some(entry) = self.entries.get_mut(key)
            && let Some(file) = entry.file.as_ref()
            && write_private_atomic(file, entry.value.as_bytes()).is_ok()
        {
            entry.meta = meta;
            return Some(file.clone());
        }
        let value = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let file = dir.join(token_file_name(prefix, key));
        write_private_atomic(&file, value.as_bytes()).ok()?;
        self.entries.insert(
            key.to_owned(),
            TokenEntry {
                value,
                file: Some(file.clone()),
                meta,
            },
        );
        Some(file)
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
        if let Some(entry) = self.entries.get_mut(key) {
            write_private_atomic(&file, entry.value.as_bytes()).ok()?;
            entry.file = Some(file.clone());
            return Some(file);
        }
        let value = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        write_private_atomic(&file, value.as_bytes()).ok()?;
        self.entries.insert(
            key.to_owned(),
            TokenEntry {
                value,
                file: Some(file.clone()),
                meta: make_meta(),
            },
        );
        Some(file)
    }

    /// 为 `key` 签发或复用纯内存令牌（不落盘）；仅首次创建时调用 `make_meta` 生成绑定元数据。
    pub fn ensure_in_memory_with(&mut self, key: &str, make_meta: impl FnOnce() -> Meta) -> String {
        if let Some(entry) = self.entries.get(key) {
            return entry.value.clone();
        }
        let value = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.entries.insert(
            key.to_owned(),
            TokenEntry {
                value: value.clone(),
                file: None,
                meta: make_meta(),
            },
        );
        value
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

    /// 吊销全部令牌并回收凭据文件。
    pub fn revoke_all(&mut self) {
        for (_, entry) in self.entries.drain() {
            if let Some(file) = &entry.file {
                remove_token_file(file);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn token_file_name(prefix: &str, key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    format!("{prefix}{}.token", &digest[..32])
}

fn remove_token_file(file: &Path) {
    if let Err(err) = remove_verified_file(file) {
        warn!(path = %file.display(), "回收环回令牌文件失败: {err}");
    }
}

/// 启动时清扫上次崩溃遗留的令牌文件：令牌只存在于进程内存，旧文件必然已失效。
/// 仅处理 `dir` 下以 `prefix` 开头、`.token` 结尾的普通文件，目录不存在视为无遗留。
pub fn sweep_orphan_tokens(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(prefix) && name.ends_with(".token") {
            remove_token_file(&entry.path());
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
    let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            _ = &mut shutdown => break,
            res = listener.accept() => res,
        };
        let (stream, _) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                warn!("环回 RPC accept 失败，50ms 后重试: {err}");
                tokio::select! {
                    _ = &mut shutdown => break,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                }
            }
        };
        let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let _permit = permit;
            handle_conn(stream, conn_timeout, handler).await;
        });
    }
}

async fn handle_conn<F, Fut>(stream: TcpStream, conn_timeout: Duration, handler: Arc<F>)
where
    F: Fn(BridgeRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BridgeResponse> + Send + 'static,
{
    let deadline = tokio::time::Instant::now() + conn_timeout;
    let (reader, mut writer) = stream.into_split();
    // 先套用字节上限再读行，彻底杜绝无换行大数据流在检查前触发 OOM。
    let mut limited = BufReader::new(reader.take((MAX_REQ_BYTES + 1) as u64));
    let mut line = String::new();
    let Ok(read) = tokio::time::timeout_at(deadline, limited.read_line(&mut line)).await else {
        return;
    };
    match read {
        Ok(0) | Err(_) => return,
        Ok(n) if n > MAX_REQ_BYTES => {
            let _ = write_resp(
                &mut writer,
                BridgeResponse {
                    ok: false,
                    text: "请求载荷超出上限".into(),
                },
            )
            .await;
            return;
        }
        Ok(_) => {}
    }

    let resp = match serde_json::from_str::<BridgeRequest>(&line) {
        // 工具执行放入独立任务：等待超时只放弃回包，绝不 drop 正在执行的工具（避免副作用执行到一半被强杀）。
        Ok(req) => {
            let mut exec = tokio::spawn(handler(req));
            match tokio::time::timeout_at(deadline, &mut exec).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(err)) => {
                    warn!("环回 MCP 工具执行异常中断: {err}");
                    BridgeResponse {
                        ok: false,
                        text: "工具执行异常中断".into(),
                    }
                }
                Err(_) => BridgeResponse {
                    ok: false,
                    text: "等待工具结果超时；工具仍在 Hub 后台继续执行，请先查询状态再决定是否重试"
                        .into(),
                },
            }
        }
        Err(err) => {
            debug!("解析环回 MCP 请求失败: {err}");
            BridgeResponse {
                ok: false,
                text: format!("请求格式无效: {err}"),
            }
        }
    };
    let _ = tokio::time::timeout_at(deadline, write_resp(&mut writer, resp)).await;
}

async fn write_resp(writer: &mut tokio::net::tcp::OwnedWriteHalf, resp: BridgeResponse) {
    let Ok(mut payload) = serde_json::to_string(&resp) else {
        return;
    };
    payload.push('\n');
    let _ = writer.write_all(payload.as_bytes()).await;
    let _ = writer.flush().await;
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
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {err}") }
                    }))
                    .await;
                continue;
            }
        };
        let Some(id) = msg.get("id").filter(|v| !v.is_null()).cloned() else {
            // 通知类消息（如 notifications/initialized）无需回包。
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": init_payload }))
                    .await;
            }
            "ping" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
                    .await;
            }
            "tools/list" => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": config.tools }
                    }))
                    .await;
            }
            "resources/list" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } }))
                    .await;
            }
            "resources/templates/list" => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "resourceTemplates": [] }
                    }))
                    .await;
            }
            "prompts/list" => {
                let _ = out_tx
                    .send(json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } }))
                    .await;
            }
            "tools/call" => {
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
                let timeout = config.timeout;
                let label = config.service_label;
                tokio::spawn(async move {
                    let resp =
                        forward_tool_call(loopback, &tok, tool, arguments, timeout, label).await;
                    let _ = tx
                        .send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": resp.text }],
                                "isError": !resp.ok
                            }
                        }))
                        .await;
                });
            }
            _ => {
                let _ = out_tx
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32601,
                            "message": format!("Method not found: {method}")
                        }
                    }))
                    .await;
            }
        }
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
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
        let mut reader = BufReader::new(stream.take((MAX_RESP_BYTES + 1) as u64));
        let mut resp_line = String::new();
        let n = reader
            .read_line(&mut resp_line)
            .await
            .map_err(|err| format!("读取{label}响应失败: {err}"))?;
        if n > MAX_RESP_BYTES {
            return Err(format!("{label}响应体积超出上限"));
        }
        serde_json::from_str::<BridgeResponse>(&resp_line)
            .map_err(|err| format!("解析{label}响应失败: {err}"))
    };
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(text)) => BridgeResponse { ok: false, text },
        Err(_) => BridgeResponse {
            ok: false,
            text: format!("调用 Hub {label}服务超时"),
        },
    }
}

#[cfg(test)]
#[path = "loopback_mcp_tests.rs"]
mod tests;
