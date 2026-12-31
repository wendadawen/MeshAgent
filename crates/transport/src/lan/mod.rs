//! 本机与同局域网 WebSocket 直连传输（强制 Noise XX 端到端加密与局域网 IP 探测）。

mod addrs;
mod discover;
mod listener;

use std::net::{IpAddr, SocketAddr};

use tokio_tungstenite::tungstenite::http::Uri;

use crate::shared::unmap_ipv4;
use crate::traits::{Channel, TransportError};
use crate::ws::connect_encrypted_ws;

pub use addrs::detect_lan_addrs;
pub use discover::{LAN_DISCOVERY_PORT, LanDiscoveryResponder, discover_hub_lan_urls};
pub use listener::LanListener;

/// 监听地址（`host:port`）对应的直连 WebSocket 地址。
pub fn lan_url(addr: &str) -> String {
    format!("ws://{addr}/ws")
}

/// 过滤出合法的非回环局域网 `host:port` 地址（去重并保持优先级顺序，供远端 Link 同步与 UDP 发现共用）。
pub fn filter_remote_lan_addrs(addrs: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(addrs.len());
    for raw in addrs {
        let Ok(sock) = raw.trim().parse::<SocketAddr>() else {
            continue;
        };
        if !is_allowed_lan_addr(sock) || unmap_ipv4(sock.ip()).is_loopback() {
            continue;
        }
        let canonical = sock.to_string();
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

/// 判断给定局域网 WebSocket 地址是否为本机回环地址。
pub fn is_loopback_lan_url(raw: &str) -> bool {
    parse_lan_ws_socket(raw)
        .map(|sock| unmap_ipv4(sock.ip()).is_loopback())
        .unwrap_or(false)
}

/// 校验并归一化非回环局域网直连 WebSocket 地址为 `ws://<ip>:<port>/ws`。
pub fn normalize_remote_lan_ws_url(raw: &str) -> Option<String> {
    let sock = parse_lan_ws_socket(raw).ok()?;
    if unmap_ipv4(sock.ip()).is_loopback() {
        return None;
    }
    Some(lan_url(&sock.to_string()))
}

/// 判断 IP 是否属于合法局域网/回环/私网地址（拦截公网、未指定地址、组播与 `169.254.0.0/16` 云元数据段）。
pub(crate) fn is_allowed_lan_ip(ip: IpAddr) -> bool {
    match unmap_ipv4(ip) {
        IpAddr::V4(v4) => {
            if v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local() {
                return false;
            }
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// 候选生成、配对解码、直连共用同一规则。带网卡作用域的地址不能跨设备复用。
pub(crate) fn is_allowed_lan_addr(addr: SocketAddr) -> bool {
    addr.port() != 0
        && !matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0)
        && is_allowed_lan_ip(addr.ip())
}

/// 校验并解析局域网直连 WebSocket 地址中的合法 `SocketAddr`。
fn parse_lan_ws_socket(raw: &str) -> Result<SocketAddr, TransportError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('#') || trimmed.contains('?') {
        return Err(TransportError::Connect("局域网连接地址包含非法参数".into()));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|err| TransportError::Connect(format!("局域网连接地址格式非法: {err}")))?;
    if !uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("ws"))
    {
        return Err(TransportError::Connect(
            "局域网直连地址仅允许 ws:// 协议".into(),
        ));
    }
    let authority = uri
        .authority()
        .ok_or_else(|| TransportError::Connect("局域网连接地址缺少主机与端口".into()))?;
    if authority.as_str().contains('@') {
        return Err(TransportError::Connect(
            "局域网连接地址不允许包含用户信息".into(),
        ));
    }
    let sock: SocketAddr = authority
        .as_str()
        .parse()
        .map_err(|_| TransportError::Connect("局域网连接地址必须使用合法 IP:端口".into()))?;
    if !is_allowed_lan_addr(sock) {
        return Err(TransportError::Connect(
            "局域网连接地址仅允许合法端口的私网或本机回环 IP".into(),
        ));
    }
    let path = uri.path();
    if !matches!(path, "" | "/" | "/ws") {
        return Err(TransportError::Connect(
            "局域网连接地址路径仅允许 /ws".into(),
        ));
    }
    Ok(sock)
}

/// 校验局域网直连 WebSocket 地址：仅允许 `ws://<lan_ip>:<port>` 或 `/ws`，杜绝 SSRF、路径注入与凭据注入。
fn validate_lan_ws_url(raw: &str) -> Result<String, TransportError> {
    let sock = parse_lan_ws_socket(raw)?;
    let path = raw
        .trim()
        .parse::<Uri>()
        .map(|u| u.path().to_owned())
        .unwrap_or_default();
    Ok(format!("ws://{sock}{path}"))
}

/// 客户端主动建立局域网 Noise XX 加密通道（强制公钥钉扎）。
pub(crate) async fn connect_lan(
    url: &str,
    expected_pub_key: Option<&str>,
) -> Result<Box<dyn Channel>, TransportError> {
    let normalized = validate_lan_ws_url(url)?;
    connect_encrypted_ws(
        &normalized,
        &normalized,
        normalized.clone(),
        expected_pub_key,
        None,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;
    use crate::crypto::NoiseKeypair;
    use crate::traits::Listener;

    #[test]
    fn validate_lan_ws_url_blocks_ssrf_and_injection() {
        assert!(validate_lan_ws_url("ws://127.0.0.1:39771/ws").is_ok());
        assert!(validate_lan_ws_url("WS://127.0.0.2:39771/ws").is_ok());
        assert!(validate_lan_ws_url("ws://192.168.1.10:39771/ws").is_ok());
        assert!(validate_lan_ws_url("ws://[::1]:39771/ws").is_ok());
        assert!(validate_lan_ws_url("ws://[0:0:0:0:0:0:0:1]:39771/ws").is_ok());
        assert!(validate_lan_ws_url("ws://[::ffff:127.0.0.1]:39771/ws").is_ok());
        for bad in [
            "ws://169.254.169.254:80/ws",
            "ws://[::ffff:169.254.169.254]:80/ws",
            "ws://127.0.0.1:8080/internal?confirm=1",
            "ws://user:pass@127.0.0.1:8080/ws",
            "ws://8.8.8.8:80/ws",
            "ws://example.com:80/ws",
            "wss://127.0.0.1:39771/ws",
            "ws://127.0.0.1:39771/other",
        ] {
            assert!(
                validate_lan_ws_url(bad).is_err(),
                "必须拒绝非法局域网地址: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn listen_connect_exchange_and_close() {
        let hub_kp = Arc::new(NoiseKeypair::generate().expect("hub kp"));
        let hub_pub = hub_kp.public_base64();
        let listener = LanListener::bind("127.0.0.1:0", hub_kp)
            .await
            .expect("监听");
        let addr = listener.local_addr();
        assert!(addr.starts_with("127.0.0.1:"));
        assert_ne!(addr, "127.0.0.1:0");

        let url = format!("ws://{addr}");
        let client_task =
            tokio::spawn(async move { connect_lan(&url, Some(&hub_pub)).await.expect("加密连接") });
        let server = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("等待接入超时")
            .expect("接入");
        let client = timeout(Duration::from_secs(3), client_task)
            .await
            .expect("客户端任务")
            .expect("连接结果");
        assert!(!client.peer_label().is_empty());
        assert!(!server.peer_label().is_empty());
        server.unlock_large_frames().await.expect("unlock");

        let text = b"hello".to_vec();
        let binary = vec![0xff, 0xfe, 0x00];
        client.send(text.clone()).await.expect("发送文本");
        server.send(binary.clone()).await.expect("发送二进制");

        let got_text = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("收文本超时")
            .expect("收文本");
        let got_binary = timeout(Duration::from_secs(2), client.recv())
            .await
            .expect("收二进制超时")
            .expect("收二进制");
        assert_eq!(got_text, Some(text));
        assert_eq!(got_binary, Some(binary));

        client.close().await.expect("关闭");
        client.close().await.expect("重复关闭");
        let closed = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("等待关闭超时")
            .expect("关闭读取");
        assert_eq!(closed, None);
        let err = client.send(b"x".to_vec()).await.expect_err("关闭后发送");
        assert!(matches!(err, TransportError::Closed));
    }

    #[tokio::test]
    async fn encrypted_lan_verifies_hub_pub_key() {
        let hub_kp = Arc::new(NoiseKeypair::generate().expect("hub kp"));
        let hub_pub = hub_kp.public_base64();
        let listener = LanListener::bind("127.0.0.1:0", hub_kp)
            .await
            .expect("监听");
        let url = format!("ws://{}/ws", listener.local_addr());

        let client_task =
            tokio::spawn(async move { connect_lan(&url, Some(&hub_pub)).await.expect("加密连接") });
        let server = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let client = timeout(Duration::from_secs(3), client_task)
            .await
            .expect("join")
            .expect("connect");

        let payload = vec![42u8; 96 * 1024];
        server.unlock_large_frames().await.expect("unlock");
        client.send(payload.clone()).await.expect("send");
        let got = server.recv().await.expect("recv").expect("some");
        assert_eq!(got, payload);
    }

    #[tokio::test]
    async fn encrypted_lan_blocks_oversized_frame_before_unlock_and_rejects_browser_origin() {
        let hub_kp = Arc::new(NoiseKeypair::generate().expect("hub kp"));
        let hub_pub = hub_kp.public_base64();
        let listener = LanListener::bind("127.0.0.1:0", hub_kp)
            .await
            .expect("监听");
        let addr = listener.local_addr();
        let url = format!("ws://{addr}/ws");

        // 1. 浏览器 Origin 头必须被 403 拒绝（阻断网页 CSWSH）
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = url.as_str().into_client_request().expect("req");
        req.headers_mut().insert(
            tokio_tungstenite::tungstenite::http::header::ORIGIN,
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static("https://evil.example"),
        );
        let origin_res = tokio_tungstenite::connect_async(req).await;
        assert!(
            origin_res.is_err(),
            "带浏览器 Origin 头的局域网 WS 必须被拒绝"
        );

        // 2. 未调用 unlock_large_frames() 前，超过 64 KiB 的大帧必须被底层读限额拦截
        let u2 = url.clone();
        let client_task =
            tokio::spawn(async move { connect_lan(&u2, Some(&hub_pub)).await.expect("加密连接") });
        let server = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let client = timeout(Duration::from_secs(3), client_task)
            .await
            .expect("join")
            .expect("connect");

        let oversized = vec![7u8; 96 * 1024];
        let _ = client.send(oversized).await;
        let recv_res = timeout(Duration::from_secs(3), server.recv())
            .await
            .expect("recv timeout");
        assert!(recv_res.is_err(), "未解锁大帧前超过 64 KiB 必须拒绝");
    }

    #[tokio::test]
    async fn raw_tcp_probe_does_not_break_listener() {
        let hub_kp = Arc::new(NoiseKeypair::generate().expect("hub kp"));
        let hub_pub = hub_kp.public_base64();
        let listener = LanListener::bind("127.0.0.1:0", hub_kp)
            .await
            .expect("监听");
        let addr = listener.local_addr();

        for _ in 0..3 {
            let probe = tokio::net::TcpStream::connect(&addr)
                .await
                .expect("裸 TCP 探活连接");
            drop(probe);
        }

        let url = format!("ws://{addr}");
        let client_task = tokio::spawn(async move {
            connect_lan(&url, Some(&hub_pub))
                .await
                .expect("探活后的正式 WebSocket 连接")
        });
        let server = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("等待正式连接超时")
            .expect("监听仍应正常接入");
        let client = timeout(Duration::from_secs(3), client_task)
            .await
            .expect("客户端连接任务超时")
            .expect("客户端连接");

        client.send(b"after-probe".to_vec()).await.expect("发送");
        let got = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("接收超时")
            .expect("接收");
        assert_eq!(got, Some(b"after-probe".to_vec()));
    }
}
