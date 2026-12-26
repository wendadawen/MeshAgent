//! `WsChannel` 并发关闭、地址竞速与未请求扩展拒绝单元测试。

use std::net::{Ipv4Addr, Ipv6Addr};

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::*;

#[test]
fn filter_dial_addresses_blocks_non_loopback_and_accepts_mapped_ipv4_loopback() {
    let public = SocketAddr::from((Ipv4Addr::new(203, 0, 113, 9), 8080));
    let v4_lo = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
    let v6_lo = SocketAddr::from((Ipv6Addr::LOCALHOST, 8080));
    let mapped_lo =
        SocketAddr::from(("::ffff:127.0.0.1".parse::<Ipv6Addr>().expect("v6"), 8080));

    let kept = filter_dial_addresses([public, mapped_lo, v4_lo, v6_lo], true)
        .expect("应仅保留回环及 IPv4-mapped 回环候选");
    assert_eq!(kept, vec![mapped_lo, v4_lo, v6_lo]);

    let only_public = filter_dial_addresses([public], true)
        .expect_err("明文回环模式下仅解析到公网地址必须在拨号前拒绝");
    assert_eq!(only_public.kind(), io::ErrorKind::PermissionDenied);

    let allow_all = filter_dial_addresses([public, v4_lo], false).expect("非强制回环应透传");
    assert_eq!(allow_all, vec![public, v4_lo]);
}

#[tokio::test]
async fn stalled_ipv6_races_ipv4_and_loser_is_cancelled() {
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 1));
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 2));
    let other_v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 3));
    let mut attempts = Vec::new();
    let pending = Arc::new(());
    let start = Instant::now();
    let race = race_addresses([v6, other_v6, v4].into_iter(), |addr| {
        attempts.push(addr);
        let token = Arc::clone(&pending);
        async move {
            if addr.is_ipv6() {
                std::future::pending::<()>().await;
            }
            drop(token);
            Ok(addr)
        }
    });
    let winner = timeout(Duration::from_secs(2), race)
        .await
        .expect("IPv4 未及时补位")
        .expect("拨号");
    assert_eq!(winner, v4);
    assert!(start.elapsed() >= DIAL_STAGGER);
    assert_eq!(attempts, [v6, v4]);
    assert_eq!(Arc::strong_count(&pending), 1, "慢拨号未被取消");
}

#[tokio::test]
async fn immediate_failure_interleaves_families_without_waiting() {
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 2));
    let other_v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 3));
    let mut attempts = Vec::new();
    let race = race_addresses([v4, other_v4, v6].into_iter(), |addr| {
        attempts.push(addr);
        std::future::ready(Err::<(), _>(io::Error::from(
            io::ErrorKind::ConnectionRefused,
        )))
    });
    assert!(matches!(
        futures_util::poll!(Box::pin(race)),
        std::task::Poll::Ready(Err(_))
    ));
    assert_eq!(attempts, [v4, v6, other_v4]);
}

async fn pair() -> (WsChannel<DuplexStream>, WebSocketStream<DuplexStream>) {
    let (local, peer) = tokio::io::duplex(256);
    let ws = WebSocketStream::from_raw_socket(local, Role::Server, None).await;
    let peer = WebSocketStream::from_raw_socket(peer, Role::Client, None).await;
    (
        WsChannel::new(
            ws,
            "测试".into(),
            Arc::new(AtomicUsize::new(usize::MAX)),
            None,
        ),
        peer,
    )
}

#[tokio::test]
async fn passive_close_flushes_reply_and_stays_closed() {
    let (channel, mut peer) = pair().await;
    peer.close(None).await.expect("对端关闭");
    assert_eq!(channel.recv().await.expect("接收关闭"), None);
    let reply = timeout(Duration::from_secs(1), peer.next())
        .await
        .expect("未刷出回执");
    assert!(matches!(reply, Some(Ok(Message::Close(_)))));
    assert!(matches!(channel.recv().await, Err(TransportError::Closed)));
}

#[tokio::test]
async fn active_close_persists_without_receivers_and_sends_close() {
    let (channel, mut peer) = pair().await;
    channel.close().await.expect("主动关闭");
    assert!(*channel.closed_tx.borrow());
    let close = timeout(Duration::from_secs(1), peer.next())
        .await
        .expect("未发送关闭帧");
    assert!(matches!(close, Some(Ok(Message::Close(_)))));
    assert!(matches!(
        channel.send(vec![1]).await,
        Err(TransportError::Closed)
    ));
}

#[tokio::test]
async fn cancelled_write_stays_closed_without_subscribers() {
    let (channel, _peer) = pair().await;
    let mut send = channel.send(vec![7; 4096]);
    assert!(futures_util::poll!(&mut send).is_pending());
    drop(send);
    assert!(*channel.closed_tx.borrow());
    assert!(matches!(channel.recv().await, Err(TransportError::Closed)));
}

#[tokio::test]
async fn passive_close_does_not_abort_concurrent_in_flight_large_send() {
    let (local, peer) = tokio::io::duplex(4096);
    let ws = WebSocketStream::from_raw_socket(local, Role::Server, Some(ws_config())).await;
    let peer_ws = WebSocketStream::from_raw_socket(peer, Role::Client, Some(ws_config())).await;
    let channel = Arc::new(WsChannel::new(
        ws,
        "并发关闭".into(),
        Arc::new(AtomicUsize::new(usize::MAX)),
        None,
    ));
    let (mut peer_tx, mut peer_rx) = peer_ws.split();

    let payload = vec![0x6Bu8; 512 * 1024];
    let expected = payload.clone();
    let ch_send = Arc::clone(&channel);
    let send_task = tokio::spawn(async move { ch_send.send(payload).await });
    let ch_recv = Arc::clone(&channel);
    let recv_task = tokio::spawn(async move { ch_recv.recv().await });

    // 边消费 peer_rx 边等待 send 写出首片（确保 send 正持锁处于分片直写中途），然后对端发起被动 Close。
    let recv_peer = tokio::spawn(async move {
        let mut got_binary = None;
        let mut saw_close = false;
        while let Some(item) = peer_rx.next().await {
            match item.expect("ok") {
                Message::Binary(b) => got_binary = Some(b.to_vec()),
                Message::Close(_) => saw_close = true,
                _ => {}
            }
            if got_binary.is_some() && saw_close {
                break;
            }
        }
        (got_binary, saw_close)
    });

    timeout(Duration::from_secs(2), async {
        while channel.last_write_progress().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待 send 写出首片超时");
    peer_tx.close().await.expect("peer passive close");

    let (got_binary, saw_close) = timeout(Duration::from_secs(5), recv_peer)
        .await
        .expect("等待接收完整大帧与 Close 回执超时")
        .expect("join peer");

    send_task
        .await
        .expect("join send")
        .expect("被动 Close 不得强杀并发进行中的出站大帧");
    assert_eq!(recv_task.await.expect("join recv").expect("recv ok"), None);
    assert_eq!(got_binary, Some(expected));
    assert!(saw_close);
    assert!(matches!(channel.recv().await, Err(TransportError::Closed)));
    assert!(matches!(
        channel.send(vec![1]).await,
        Err(TransportError::Closed)
    ));
}

#[tokio::test]
async fn connect_client_ws_rejects_unsolicited_sec_websocket_extensions() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.expect("accept");
        let mut req_buf = vec![0u8; 2048];
        let n = tcp.read(&mut req_buf).await.expect("read req");
        let req_text = String::from_utf8_lossy(&req_buf[..n]);
        let key = req_text
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_owned())
            })
            .expect("Sec-WebSocket-Key");
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\
             Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
        );
        tcp.write_all(resp.as_bytes()).await.expect("write 101");
    });

    let Err(err) = connect_client_ws(
        format!("ws://{addr}/ws"),
        ws_config(),
        None,
        PRE_AUTH_READ_LIMIT,
        true,
        "ws-ext-test",
    )
    .await
    else {
        panic!("必须拒绝未请求的 Sec-WebSocket-Extensions 响应头");
    };
    assert!(
        err.to_string().contains("Sec-WebSocket-Extensions"),
        "实际错误: {err}"
    );
    server.await.expect("server done");
}
