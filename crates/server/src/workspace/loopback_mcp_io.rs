//! `loopback_mcp` 行边界读取辅助（TCP 与 stdio 共享，正文上限不计入行尾 `\n`/`\r\n`）。

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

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

/// 从 stdio 缓冲流读取单行（超过 `max_bytes` 时丢弃整行直到 `\n` 并返回 `Ok(Some(true))`）。
pub(super) async fn read_stdio_bounded_line(
    reader: &mut BufReader<tokio::io::Stdin>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<bool>, std::io::Error> {
    buf.clear();
    let mut chunk = [0u8; 8192];
    let mut overflow = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if buf.is_empty() && !overflow {
                Ok(None)
            } else {
                Ok(Some(overflow))
            };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !overflow && buf.len() + pos <= max_bytes {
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
