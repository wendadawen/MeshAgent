//! 原始 RFC 6455 回环探针辅助：严格解析服务端帧头、分片文本消息与 Close 状态码。

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// 服务端返回的单个完整 RFC 6455 帧。
pub struct WsServerFrame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

const MAX_TEST_WS_PAYLOAD: usize = 64 * 1024;
const MAX_TEXT_FRAGMENTS: usize = 64;
const MAX_EMPTY_FRAGMENTS: usize = 8;

pub fn is_peer_reset(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
    )
}

pub async fn read_http_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    const MAX_HEAD: usize = 16 * 1024;
    let (mut buf, mut chunk) = (Vec::with_capacity(1024), [0u8; 1024]);
    while buf.len() < MAX_HEAD {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(buf);
        }
    }
    None
}

/// 发起原始 WS 升级握手，并返回 `(流, HTTP 101 头后粘包尾字节)` 确保绝不丢帧。
pub async fn raw_ws_open(
    addr: SocketAddr,
    target: &str,
    auth_token: Option<&str>,
) -> Result<(TcpStream, Vec<u8>), String> {
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("连接中继 {addr} 失败: {e}"))?;
    let auth = auth_token
        .map(|tok| format!("Authorization: Bearer {tok}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET {target} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         {auth}\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送 WS 升级失败: {e}"))?;
    let mut head = timeout(Duration::from_secs(3), read_http_head(&mut stream))
        .await
        .map_err(|_| "等待 WS 升级响应超时".to_owned())?
        .ok_or_else(|| "WS 升级前连接关闭".to_owned())?;
    let end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "WS 升级响应缺少 CRLF 分隔".to_owned())?;
    let leftover = head.split_off(end + 4);
    let head_str = String::from_utf8_lossy(&head);
    if !head_str.starts_with("HTTP/1.1 101") {
        return Err(format!("期望 HTTP/1.1 101，实际: {head_str}"));
    }
    Ok((stream, leftover))
}

/// 返回 `Ok(true)` 表示超限帧完整写出，`Ok(false)` 表示对端在写出途中已拒收断开。
pub async fn send_masked_binary(
    stream: &mut TcpStream,
    payload: &[u8],
    label: &str,
) -> Result<bool, String> {
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x82);
    if payload.len() <= 125 {
        frame.push(0x80 | payload.len() as u8);
    } else if let Ok(len16) = u16::try_from(payload.len()) {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&len16.to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (idx, &byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[idx & 3]);
    }
    match stream.write_all(&frame).await {
        Ok(()) => {}
        Err(e) if is_peer_reset(&e) => return Ok(false),
        Err(e) => return Err(format!("{label} 写入超限帧失败: {e}")),
    }
    match stream.flush().await {
        Ok(()) => Ok(true),
        Err(e) if is_peer_reset(&e) => Ok(false),
        Err(e) => Err(format!("{label} 刷出超限帧失败: {e}")),
    }
}

async fn fill_at_least(
    stream: &mut TcpStream,
    acc: &mut Vec<u8>,
    need: usize,
    label: &str,
) -> Result<bool, String> {
    let mut chunk = [0u8; 512];
    while acc.len() < need {
        match stream.read(&mut chunk).await {
            Ok(0) => return Ok(false),
            Err(e) if is_peer_reset(&e) => return Ok(false),
            Err(e) => return Err(format!("{label} 读取帧字节失败: {e}")),
            Ok(n) => acc.extend_from_slice(&chunk[..n]),
        }
    }
    Ok(true)
}

/// 严格按 RFC 6455 读取一个完整服务端帧：校验 `RSV == 0`、未屏蔽、非保留 opcode、
/// 最小长度编码与控制帧 `FIN == 1 && len <= 125`，杜绝截断帧头/载荷误判为 `Ok(None)`。
pub async fn read_server_ws_frame(
    stream: &mut TcpStream,
    acc: &mut Vec<u8>,
    label: &str,
) -> Result<Option<WsServerFrame>, String> {
    if !fill_at_least(stream, acc, 2, label).await? {
        return if acc.is_empty() {
            Ok(None)
        } else {
            Err(format!("{label} 帧头被截断（仅收到 {} 字节）", acc.len()))
        };
    }
    let (b0, b1) = (acc[0], acc[1]);
    if (b0 & 0x70) != 0 {
        return Err(format!("{label} 服务端帧携带非零 RSV 位: 0x{b0:02x}"));
    }
    if (b1 & 0x80) != 0 {
        return Err(format!("{label} 服务端帧违反 RFC 6455 携带 MASK 位"));
    }
    let fin = (b0 & 0x80) != 0;
    let opcode = b0 & 0x0f;
    if matches!(opcode, 0x03..=0x07 | 0x0b..=0x0f) {
        return Err(format!("{label} 服务端帧使用保留 opcode: 0x{opcode:02x}"));
    }
    let (hdr_len, payload_len) = match b1 & 0x7f {
        len @ 0..=125 => (2usize, usize::from(len)),
        126 => {
            if !fill_at_least(stream, acc, 4, label).await? {
                return Err(format!("{label} 扩展 16 位帧长被截断"));
            }
            let len = usize::from(u16::from_be_bytes([acc[2], acc[3]]));
            if len < 126 {
                return Err(format!("{label} 非最小 16 位帧长编码: {len}"));
            }
            (4, len)
        }
        _ => {
            if !fill_at_least(stream, acc, 10, label).await? {
                return Err(format!("{label} 扩展 64 位帧长被截断"));
            }
            let len64 = u64::from_be_bytes([
                acc[2], acc[3], acc[4], acc[5], acc[6], acc[7], acc[8], acc[9],
            ]);
            if (len64 >> 63) != 0 || len64 < 65_536 {
                return Err(format!("{label} 非最小或非法 64 位帧长编码: {len64}"));
            }
            let len = usize::try_from(len64)
                .map_err(|_| format!("{label} 服务端帧长度超出平台上限: {len64}"))?;
            (10, len)
        }
    };
    if opcode >= 0x08 && (!fin || payload_len > 125) {
        return Err(format!(
            "{label} 非法控制帧: opcode=0x{opcode:02x} fin={fin} len={payload_len}"
        ));
    }
    if payload_len > MAX_TEST_WS_PAYLOAD {
        return Err(format!("{label} 服务端帧载荷超出测试上限: {payload_len}"));
    }
    let total = hdr_len + payload_len;
    if !fill_at_least(stream, acc, total, label).await? {
        return Err(format!(
            "{label} 帧载荷被截断（期望 {total} 字节，实际 {} 字节）",
            acc.len()
        ));
    }
    let payload = acc[hdr_len..total].to_vec();
    acc.drain(..total);
    Ok(Some(WsServerFrame {
        fin,
        opcode,
        payload,
    }))
}

/// 按完整 WS 帧边界读取一条文本消息（跳过 Ping/Pong，限制连续空分片与总分片数）。
pub async fn read_server_ws_text(
    stream: &mut TcpStream,
    acc: &mut Vec<u8>,
    label: &str,
) -> Result<Option<String>, String> {
    let mut message = Vec::new();
    let mut in_text = false;
    let mut total_frags = 0usize;
    let mut empty_frags = 0usize;
    loop {
        let Some(frame) = read_server_ws_frame(stream, acc, label).await? else {
            return if in_text {
                Err(format!("{label} 文本分片未完结即断连"))
            } else {
                Ok(None)
            };
        };
        match frame.opcode {
            0x09 | 0x0a => continue,
            0x08 => return Ok(None),
            0x01 if !in_text => {
                in_text = true;
                message.extend_from_slice(&frame.payload);
            }
            0x00 if in_text => message.extend_from_slice(&frame.payload),
            other => return Err(format!("{label} 收到非预期帧 opcode=0x{other:02x}")),
        }
        total_frags += 1;
        if total_frags > MAX_TEXT_FRAGMENTS {
            return Err(format!("{label} 文本分片总数超限（>{MAX_TEXT_FRAGMENTS}）"));
        }
        if frame.payload.is_empty() {
            empty_frags += 1;
            if empty_frags > MAX_EMPTY_FRAGMENTS {
                return Err(format!(
                    "{label} 连续空文本分片超限（>{MAX_EMPTY_FRAGMENTS}）"
                ));
            }
        } else {
            empty_frags = 0;
        }
        if message.len() > 8 * 1024 {
            return Err(format!("{label} 控制文本消息异常膨胀"));
        }
        if frame.fin {
            let text = String::from_utf8(message)
                .map_err(|e| format!("{label} 文本消息 UTF-8 非法: {e}"))?;
            return Ok(Some(text));
        }
    }
}

/// 校验真实拒收断链契约：携带升级粘包缓冲 `acc`，跳过前置 Ping/Pong，校验 Close 长度与原因 UTF-8，
/// 禁止 `1000` 正常关闭或业务数据帧；直接 TCP 断链（EOF/reset）视为 `FrameGate` 拦截通过。
pub async fn assert_rejected_disconnect(
    stream: &mut TcpStream,
    mut acc: Vec<u8>,
    allow_empty_close: bool,
    label: &str,
) -> Result<(), String> {
    timeout(Duration::from_secs(3), async {
        loop {
            let Some(frame) = read_server_ws_frame(stream, &mut acc, label).await? else {
                return Ok(());
            };
            match frame.opcode {
                0x09 | 0x0a => continue,
                0x08 => {
                    if frame.payload.len() == 1 {
                        return Err(format!("{label} Close 帧载荷长度非法（1 字节）"));
                    }
                    let code = if frame.payload.len() >= 2 {
                        std::str::from_utf8(&frame.payload[2..])
                            .map_err(|e| format!("{label} Close 原因文本不是合法 UTF-8: {e}"))?;
                        Some(u16::from_be_bytes([frame.payload[0], frame.payload[1]]))
                    } else {
                        None
                    };
                    return if code == Some(1009) || (allow_empty_close && code.is_none()) {
                        Ok(())
                    } else {
                        Err(format!("{label} Close 状态码不符合拒收契约: {code:?}"))
                    };
                }
                0x00..=0x02 => {
                    return Err(format!("{label} 超限帧未被拦截，收到业务数据帧"));
                }
                other => return Err(format!("{label} 收到非预期帧 opcode=0x{other:02x}")),
            }
        }
    })
    .await
    .map_err(|_| format!("{label} 发送超限帧后对端未在 3s 内断连"))?
}
