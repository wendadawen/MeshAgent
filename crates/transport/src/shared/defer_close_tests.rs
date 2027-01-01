//! `DeferCloseStream` 单元测试：半截 Close、HTTP 粘包帧对齐与多帧批量拼接单读交付。

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

use super::*;

#[tokio::test]
async fn partial_close_frame_does_not_set_peer_closing_until_complete() {
    let (mut tx, rx) = duplex(64);
    let mut stream = DeferCloseStream::new(rx);
    stream.activate();
    let ctrl = stream.control();
    tx.write_all(&[0x88, 0x02]).await.expect("hdr");
    let mut buf = [0u8; 16];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), stream.read(&mut buf))
            .await
            .is_err()
    );
    assert!(!ctrl.is_peer_closing() && ctrl.try_enter_send().is_some());
    tx.write_all(&[0x03, 0xE8]).await.expect("payload");
    let n = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf))
        .await
        .expect("timeout")
        .expect("ok");
    assert_eq!(&buf[..n], &[0x88, 0x02, 0x03, 0xE8]);
    assert!(ctrl.is_peer_closing() && ctrl.last_read_progress().is_some());
}

#[tokio::test]
async fn coalesced_http_101_and_early_ws_frames_stay_frame_aligned_after_activate() {
    let (mut tx, rx) = duplex(256);
    let mut stream = DeferCloseStream::new(rx);
    let ctrl = stream.control();
    let http = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
    let text_frame = [0x81u8, 0x02, b'o', b'k'];
    let close_frame = [0x88u8, 0x02, 0x03, 0xE8];
    let mut wire = [http.as_slice(), &text_frame, &close_frame].concat();
    tx.write_all(&wire).await.expect("wire");
    wire.clear();
    let mut hdr_buf = [0u8; 256];
    let n = stream.read(&mut hdr_buf).await.expect("http");
    assert_eq!(&hdr_buf[..n], http);
    stream.activate();
    let guard = ctrl.try_enter_send().expect("send");
    let mut ws_buf = [0u8; 16];
    let mut got = Vec::new();
    while got.len() < text_frame.len() {
        let k = stream.read(&mut ws_buf).await.expect("text");
        got.extend_from_slice(&ws_buf[..k]);
    }
    assert_eq!(got, text_frame);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), stream.read(&mut ws_buf))
            .await
            .is_err()
    );
    assert!(ctrl.is_peer_closing());
    drop(guard);
    let k = stream.read(&mut ws_buf).await.expect("close");
    assert_eq!(&ws_buf[..k], &close_frame);
}

#[tokio::test]
async fn batched_multi_frame_delivery_stitches_in_single_read() {
    let (mut tx, rx) = duplex(1024);
    let mut stream = DeferCloseStream::new(rx);
    stream.activate();
    let f1 = [0x82u8, 0x03, 1, 2, 3];
    let f2 = [0x81u8, 0x04, b't', b'e', b's', b't'];
    let f3 = [0x89u8, 0x00];
    let expected = [f1.as_slice(), f2.as_slice(), f3.as_slice()].concat();
    tx.write_all(&expected).await.expect("write batch");

    let mut buf = [0u8; 64];
    let n = stream.read(&mut buf).await.expect("single batched read");
    assert_eq!(&buf[..n], expected.as_slice());
}
