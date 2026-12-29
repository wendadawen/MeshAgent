//! `loopback_mcp` 行边界读取辅助（TCP 与 stdio 共享，正文上限不计入行尾 `\n`/`\r\n`）。

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};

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
