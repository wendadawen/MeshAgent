//! `browser-mcp` 监督式 JSON-RPC 行桥接：
//!
//! 1. **大返回体自动落盘**：单条 MCP 响应超过阈值时，将超大文本/媒体内容原子写入当前会话专属
//!    `browser-output/<hash16>/`，仅向 Agent CLI 返回前段预览与文件路径，彻底避免撑断 Agent stdio 连接；
//! 2. **子进程断连自愈**：下游 `@playwright/mcp` 因桌面重启或异常退出时，不关闭对 Agent CLI 的 stdio，
//!    先向在途调用返回明确错误，下次调用自动拉起新实例并静默重放 `initialize` 握手。

use std::collections::HashMap;
use std::io::BufRead as _;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc;

use crate::fs_util::write_private_atomic;
use crate::workspace::external_files::strip_verbatim_prefix;

pub(super) const MAX_INLINE_MCP_LINE_BYTES: usize = 512 * 1024;
const SPILL_TEXT_THRESHOLD_BYTES: usize = 128 * 1024;
const SPILL_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_CHILD_LINE_BYTES: usize = 64 * 1024 * 1024;
const REPLAY_INIT_TIMEOUT: Duration = Duration::from_secs(15);
const MIN_RESPAWN_INTERVAL: Duration = Duration::from_millis(500);

fn json_id_key(id: &Value) -> Option<String> {
    if id.is_null() {
        return None;
    }
    serde_json::to_string(id).ok()
}

fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn save_spill_file(output_dir: &Path, prefix: &str, ext: &str, data: &[u8]) -> Option<String> {
    let name = format!("{prefix}-{}.{ext}", uuid::Uuid::new_v4().simple());
    let path = output_dir.join(name);
    write_private_atomic(&path, data).ok()?;
    Some(strip_verbatim_prefix(&path.to_string_lossy()))
}

fn spill_text_notice(preview: &str, total_bytes: usize, saved_path: Option<&str>) -> String {
    match saved_path {
        Some(path) => format!(
            "{preview}\n\n[MeshAgent 浏览器 MCP：完整返回体共 {total_bytes} 字节，已自动保存至 {path} 以防撑断 MCP 连接；请直接读取或用脚本解析该文件]"
        ),
        None => format!(
            "{preview}\n\n[MeshAgent 浏览器 MCP：返回体共 {total_bytes} 字节已截断以防撑断 MCP 连接，请缩小查询范围或只返回关键字段]"
        ),
    }
}

/// 压缩超大 JSON-RPC 响应行：正常行零拷贝直通，超限响应将大块正文落盘至 `output_dir` 并改写为轻量预览。
pub(super) fn compact_oversized_mcp_line(line: &[u8], output_dir: &Path) -> Vec<u8> {
    if line.len() <= MAX_INLINE_MCP_LINE_BYTES {
        return line.to_vec();
    }
    let Ok(mut val) = serde_json::from_slice::<Value>(line) else {
        return line.to_vec();
    };
    let mut changed = false;
    if let Some(items) = val
        .get_mut("result")
        .and_then(|r| r.get_mut("content"))
        .and_then(Value::as_array_mut)
    {
        for item in items.iter_mut() {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "text"
                && let Some(text) = item.get("text").and_then(Value::as_str)
                && text.len() > SPILL_TEXT_THRESHOLD_BYTES
            {
                let total = text.len();
                let saved = save_spill_file(output_dir, "mcp-output", "txt", text.as_bytes());
                let preview = utf8_prefix(text, SPILL_PREVIEW_BYTES);
                item["text"] = Value::String(spill_text_notice(preview, total, saved.as_deref()));
                changed = true;
            }
        }
    }
    if changed
        && let Ok(encoded) = serde_json::to_vec(&val)
        && encoded.len() <= MAX_INLINE_MCP_LINE_BYTES
    {
        return encoded;
    }
    // 兜底：若改写后（如含超大图片或其它字段）仍超过单行上限，则整份 result 落盘并回传轻量文本指针。
    let Some(id) = val.get("id").cloned() else {
        return line.to_vec();
    };
    let saved = save_spill_file(output_dir, "mcp-result", "json", line);
    let notice = match saved.as_deref() {
        Some(path) => format!(
            "[MeshAgent 浏览器 MCP：完整 JSON-RPC 响应共 {} 字节，已自动保存至 {path} 以防撑断 MCP 连接；请直接读取或用脚本解析该文件]",
            line.len()
        ),
        None => format!(
            "[MeshAgent 浏览器 MCP：响应共 {} 字节超过单条上限，请缩小查询范围后重试]",
            line.len()
        ),
    };
    let fallback = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": notice }]
        }
    });
    serde_json::to_vec(&fallback).unwrap_or_else(|_| line.to_vec())
}

fn spawn_stdin_reader() -> std::io::Result<mpsc::Receiver<std::io::Result<Vec<u8>>>> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::Builder::new()
        .name("browser-mcp-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            loop {
                let mut buf = Vec::new();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.blocking_send(Ok(buf)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.blocking_send(Err(err));
                        break;
                    }
                }
            }
        })?;
    Ok(rx)
}

enum ReadLineOutcome {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

async fn read_bounded_line(
    reader: &mut BufReader<ChildStdout>,
    max_bytes: usize,
) -> std::io::Result<ReadLineOutcome> {
    let mut line = Vec::new();
    let mut overflow = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if overflow {
                ReadLineOutcome::TooLong
            } else if line.is_empty() {
                ReadLineOutcome::Eof
            } else {
                ReadLineOutcome::Line(line)
            });
        }
        let nl_pos = available.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(available.len(), |i| i + 1);
        if !overflow {
            if line.len().saturating_add(take) <= max_bytes {
                line.extend_from_slice(&available[..take]);
            } else {
                overflow = true;
                line.clear();
            }
        }
        reader.consume(take);
        if nl_pos.is_some() {
            return Ok(if overflow {
                ReadLineOutcome::TooLong
            } else {
                ReadLineOutcome::Line(line)
            });
        }
    }
}

struct RunningChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

async fn write_line(out: &mut (impl AsyncWrite + Unpin), payload: &[u8]) -> std::io::Result<()> {
    out.write_all(payload).await?;
    if !payload.ends_with(b"\n") {
        out.write_all(b"\n").await?;
    }
    out.flush().await
}

fn trim_line_end(raw: &[u8]) -> &[u8] {
    let mut end = raw.len();
    while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
        end -= 1;
    }
    &raw[..end]
}

fn error_frame_for_id(id: &Value, message: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32000, "message": message }
    }))
    .unwrap_or_default()
}

async fn fail_inflight(
    out: &mut (impl AsyncWrite + Unpin),
    inflight: &mut HashMap<String, Value>,
    message: &str,
) -> std::io::Result<()> {
    for (_, id) in inflight.drain() {
        let frame = error_frame_for_id(&id, message);
        if !frame.is_empty() {
            write_line(out, &frame).await?;
        }
    }
    Ok(())
}

async fn respawn_and_handshake(
    spawn_child: &mut impl FnMut() -> Result<Child, String>,
    init_req: Option<&[u8]>,
    init_id_key: Option<&str>,
    initialized_notif: Option<&[u8]>,
) -> Result<RunningChild, String> {
    let mut child = spawn_child()?;
    let mut group_guard = mesh_execution::ProcessGroupGuard::new(child.id());
    let res = handshake_child(&mut child, init_req, init_id_key, initialized_notif).await;
    match res {
        Ok((stdin, stdout)) => {
            group_guard.disarm();
            Ok(RunningChild {
                child,
                stdin,
                stdout,
            })
        }
        Err(err) => {
            mesh_execution::terminate(&mut child).await;
            group_guard.disarm();
            Err(err)
        }
    }
}

async fn handshake_child(
    child: &mut Child,
    init_req: Option<&[u8]>,
    init_id_key: Option<&str>,
    initialized_notif: Option<&[u8]>,
) -> Result<(ChildStdin, BufReader<ChildStdout>), String> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "获取 @playwright/mcp stdin 失败".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "获取 @playwright/mcp stdout 失败".to_owned())?;
    let mut reader = BufReader::new(stdout);

    if let Some(req) = init_req {
        write_line(&mut stdin, req)
            .await
            .map_err(|e| format!("重放 initialize 请求失败: {e}"))?;
        let deadline = tokio::time::Instant::now() + REPLAY_INIT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("重放 @playwright/mcp initialize 握手超时".to_owned());
            }
            let outcome = tokio::time::timeout(
                remaining,
                read_bounded_line(&mut reader, MAX_CHILD_LINE_BYTES),
            )
            .await
            .map_err(|_| "重放 @playwright/mcp initialize 握手超时".to_owned())?
            .map_err(|e| format!("读取重放 initialize 响应失败: {e}"))?;
            match outcome {
                ReadLineOutcome::Eof => {
                    return Err("@playwright/mcp 重启握手期间意外退出".to_owned());
                }
                ReadLineOutcome::TooLong => continue,
                ReadLineOutcome::Line(line) => {
                    let trimmed = trim_line_end(&line);
                    let matched = serde_json::from_slice::<Value>(trimmed)
                        .ok()
                        .and_then(|v| v.get("id").and_then(json_id_key))
                        .as_deref()
                        == init_id_key;
                    if matched {
                        break;
                    }
                }
            }
        }
        if let Some(notif) = initialized_notif {
            write_line(&mut stdin, notif)
                .await
                .map_err(|e| format!("重放 notifications/initialized 失败: {e}"))?;
        }
    }

    Ok((stdin, reader))
}

/// 运行监督式浏览器 MCP 桥接循环：转发 Agent stdio，自动落盘大返回体并在子进程意外退出后自动恢复。
pub(super) async fn run_supervised_bridge(
    output_dir: &Path,
    mut spawn_child: impl FnMut() -> Result<Child, String>,
    term_sig: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    tokio::pin!(term_sig);
    let mut stdin_rx = spawn_stdin_reader().map_err(|e| format!("启动 stdin 读取线程失败: {e}"))?;
    let mut out = tokio::io::stdout();
    let mut running = tokio::select! {
        biased;
        _ = &mut term_sig => return Ok(()),
        res = respawn_and_handshake(&mut spawn_child, None, None, None) => Some(res?),
    };
    let mut init_req: Option<Vec<u8>> = None;
    let mut init_id_key: Option<String> = None;
    let mut initialized_notif: Option<Vec<u8>> = None;
    let mut inflight: HashMap<String, Value> = HashMap::new();
    let mut last_respawn = Instant::now();

    let mut exit_err: Option<String> = None;

    loop {
        tokio::select! {
            _ = &mut term_sig => break,
            inbound = stdin_rx.recv() => {
                let Some(chunk) = inbound else { break; };
                let raw = match chunk {
                    Ok(v) => v,
                    Err(err) => {
                        exit_err = Some(format!("读取浏览器 MCP stdin 失败: {err}"));
                        break;
                    }
                };
                let trimmed = trim_line_end(&raw);
                let parsed = serde_json::from_slice::<Value>(trimmed).ok();
                let req_id = parsed.as_ref().and_then(|v| v.get("id")).cloned();
                let method = parsed.as_ref().and_then(|v| v.get("method")).and_then(Value::as_str);
                let is_init_req = method == Some("initialize");
                if is_init_req {
                    init_req = Some(trimmed.to_vec());
                    init_id_key = req_id.as_ref().and_then(json_id_key);
                } else if method == Some("notifications/initialized") {
                    initialized_notif = Some(trimmed.to_vec());
                }

                if running.is_none() {
                    if req_id.as_ref().is_none_or(Value::is_null) {
                        continue;
                    }
                    let elapsed = last_respawn.elapsed();
                    if elapsed < MIN_RESPAWN_INTERVAL {
                        tokio::select! {
                            biased;
                            _ = &mut term_sig => break,
                            _ = tokio::time::sleep(MIN_RESPAWN_INTERVAL - elapsed) => {}
                        }
                    }
                    last_respawn = Instant::now();
                    // 当前报文自身就是 `initialize` 时不再重放，避免向新子进程双发 `initialize`。
                    let (replay_req, replay_id, replay_notif) = if is_init_req {
                        (None, None, None)
                    } else {
                        (
                            init_req.as_deref(),
                            init_id_key.as_deref(),
                            initialized_notif.as_deref(),
                        )
                    };
                    let respawn_res = tokio::select! {
                        biased;
                        _ = &mut term_sig => break,
                        res = respawn_and_handshake(
                            &mut spawn_child,
                            replay_req,
                            replay_id,
                            replay_notif,
                        ) => res,
                    };
                    match respawn_res {
                        Ok(next) => running = Some(next),
                        Err(err) => {
                            if let Some(id) = req_id.as_ref().filter(|v| !v.is_null()) {
                                let frame = error_frame_for_id(id, &format!("内置浏览器 MCP 重连失败：{err}"));
                                if !frame.is_empty() && write_line(&mut out, &frame).await.is_err() {
                                    break;
                                }
                            }
                            continue;
                        }
                    }
                }

                if let Some(ref mut proc) = running {
                    if let Some(id) = req_id.as_ref()
                        && let Some(key) = json_id_key(id)
                    {
                        inflight.insert(key, id.clone());
                    }
                    if write_line(&mut proc.stdin, trimmed).await.is_err() {
                        if let Some(mut dead) = running.take() {
                            mesh_execution::terminate(&mut dead.child).await;
                        }
                        if fail_inflight(&mut out, &mut inflight, "内置浏览器 MCP 连接中断，已重置，请直接重试").await.is_err() {
                            break;
                        }
                    }
                }
            }
            outbound = async {
                match running.as_mut() {
                    Some(proc) => read_bounded_line(&mut proc.stdout, MAX_CHILD_LINE_BYTES).await,
                    None => std::future::pending().await,
                }
            } => {
                match outbound {
                    Ok(ReadLineOutcome::Line(raw)) => {
                        let trimmed = trim_line_end(&raw);
                        if trimmed.is_empty() {
                            continue;
                        }
                        let compact = compact_oversized_mcp_line(trimmed, output_dir);
                        if let Ok(v) = serde_json::from_slice::<Value>(&compact)
                            && let Some(id) = v.get("id")
                            && let Some(key) = json_id_key(id)
                        {
                            inflight.remove(&key);
                        }
                        if write_line(&mut out, &compact).await.is_err() {
                            break;
                        }
                    }
                    Ok(ReadLineOutcome::TooLong) => {
                        if let Some(mut dead) = running.take() {
                            mesh_execution::terminate(&mut dead.child).await;
                        }
                        if fail_inflight(
                            &mut out,
                            &mut inflight,
                            "浏览器返回单条响应超过 64 MiB 安全上限，已重置连接；请缩小页面查询范围或分段读取",
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Ok(ReadLineOutcome::Eof) | Err(_) => {
                        if let Some(mut dead) = running.take() {
                            mesh_execution::terminate(&mut dead.child).await;
                        }
                        if fail_inflight(
                            &mut out,
                            &mut inflight,
                            "内置浏览器 MCP 子进程意外中断，已准备自动恢复，请直接重试",
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    }

    if let Some(mut proc) = running.take() {
        mesh_execution::terminate(&mut proc.child).await;
    }
    if let Some(err) = exit_err {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_mcp_line_passes_through_verbatim() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-br-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let line =
            br#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"ok"}]}}"#;
        assert_eq!(compact_oversized_mcp_line(line, &dir), line);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_text_result_spills_full_body_to_file_and_keeps_valid_compact_jsonrpc() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-spill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let huge = "中".repeat(220_000); // ~660 KiB UTF-8 multi-byte payload
        let raw = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "content": [{ "type": "text", "text": huge }]
            }
        }))
        .expect("serialize");
        assert!(raw.len() > MAX_INLINE_MCP_LINE_BYTES);

        let compacted = compact_oversized_mcp_line(&raw, &dir);
        assert!(compacted.len() <= MAX_INLINE_MCP_LINE_BYTES);
        let parsed: Value = serde_json::from_slice(&compacted).expect("valid json");
        assert_eq!(parsed["id"], 42);
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("已自动保存至"));

        let saved_files: Vec<_> = std::fs::read_dir(&dir)
            .expect("readdir")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(saved_files.len(), 1);
        let saved_body = std::fs::read_to_string(saved_files[0].path()).expect("read spill");
        assert_eq!(saved_body, huge);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_non_text_result_falls_back_to_full_json_spill() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-fb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let huge_blob = "A".repeat(MAX_INLINE_MCP_LINE_BYTES + 10_000);
        let raw = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": "req-9",
            "result": {
                "content": [{ "type": "image", "data": huge_blob, "mimeType": "image/png" }]
            }
        }))
        .expect("serialize");

        let compacted = compact_oversized_mcp_line(&raw, &dir);
        assert!(compacted.len() <= MAX_INLINE_MCP_LINE_BYTES);
        let parsed: Value = serde_json::from_slice(&compacted).expect("valid json");
        assert_eq!(parsed["id"], "req-9");
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("已自动保存至"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
