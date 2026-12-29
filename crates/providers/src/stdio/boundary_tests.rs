//! `stdio` 层边界回归测试（孤立代理转义、非法 UTF-8、BrokenPipe 二次写、JSON-RPC 畸形帧与栅栏锚定）。

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, watch};

use super::jsonrpc::RpcInbound;
use super::jsonrpc_guard::{PendingMap, dispatch_frame};
use super::ndjson::NdjsonChannel;
use super::ndjson_io::{
    STDERR_CAP, read_stderr_snapshot, sanitize_lone_surrogates, trim_stderr_front,
};
use crate::test_support::duplex_rpc;

#[test]
fn sanitize_lone_surrogates_fixes_unpaired_and_preserves_valid_pairs() {
    // 孤立高/低代理替换为 \uFFFD，合法代理对与双重转义 `\\uD800` 原样保留。
    let raw = r#"{"a":"\uD800","b":"\uDC00","c":"\uD83D\uDE00","d":"\\uD800","e":"\ud800x"}"#;
    let fixed = sanitize_lone_surrogates(raw);
    let parsed: Value = serde_json::from_str(fixed.as_ref()).expect("清洗后应为合法 JSON");
    assert_eq!(parsed["a"], "\u{FFFD}");
    assert_eq!(parsed["b"], "\u{FFFD}");
    assert_eq!(parsed["c"], "😀");
    assert_eq!(parsed["d"], r"\uD800");
    assert_eq!(parsed["e"], "\u{FFFD}x");
    // 无 `\u` 时零拷贝借用。
    let plain = r#"{"ok":true}"#;
    assert!(matches!(
        sanitize_lone_surrogates(plain),
        std::borrow::Cow::Borrowed(_)
    ));
}

#[tokio::test]
async fn ndjson_channel_recovers_lone_surrogate_and_leading_invalid_utf8() {
    let ((w, _r), (mut peer_w, r)) = (tokio::io::duplex(256), tokio::io::duplex(1024));
    let (ch, mut rx) = NdjsonChannel::from_streams(w, r);
    // V50-981：孤立代理转义的 result 帧不得被静默丢弃。
    peer_w
        .write_all(br#"{"type":"result","text":"bad:\uD800"}"#)
        .await
        .expect("write surrogate");
    peer_w.write_all(b"\n").await.expect("write nl");
    // V50-631：行首非法 UTF-8 字节（0xFF）不得吞掉后续合法 JSON 帧。
    peer_w
        .write_all(b"\xff{\"type\":\"result\",\"ok\":true}\n")
        .await
        .expect("write leading 0xff");
    // BOM + 0xFF 组合行首。
    peer_w
        .write_all("\u{feff}".as_bytes())
        .await
        .expect("write bom");
    peer_w
        .write_all(b"\xff\xfe{\"type\":\"done\",\"n\":2}\n")
        .await
        .expect("write bom+invalid");

    let f1 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("f1 timeout")
        .expect("f1 frame");
    assert_eq!(f1["type"], "result");
    assert_eq!(f1["text"], "bad:\u{FFFD}");

    let f2 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("f2 timeout")
        .expect("f2 frame");
    assert_eq!(f2["ok"], true);

    let f3 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("f3 timeout")
        .expect("f3 frame");
    assert_eq!(f3["n"], 2);

    ch.shutdown().await;
}

#[tokio::test]
async fn broken_pipe_second_send_preserves_stdout_draining() {
    let ((w, r), (mut peer_w, peer_r)) = (tokio::io::duplex(64), tokio::io::duplex(256));
    // 立即关闭子进程 stdin 读端，制造 BrokenPipe；保持 stdout 打开以投递尾帧。
    drop(r);
    let (ch, mut rx) = NdjsonChannel::from_streams(w, peer_r);
    assert!(ch.send(&json!({"first": 1})).await.is_err());
    assert!(!ch.is_closed());
    assert!(!ch.is_writable());

    // 二次 send() 绝不可立即 shutdown() 断掉 stdout 尾帧排空。
    assert!(ch.send(&json!({"second": 2})).await.is_err());
    assert!(!ch.is_closed());

    peer_w
        .write_all(b"{\"type\":\"result\",\"status\":\"rate_limited\"}\n")
        .await
        .expect("write tail frame");
    let tail = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("tail timeout")
        .expect("tail frame");
    assert_eq!(tail["status"], "rate_limited");
    ch.shutdown().await;
}

#[test]
fn trim_stderr_front_handles_continuous_0x80_and_snapshot_clamps_to_cap() {
    let mut buf = vec![0x80u8; STDERR_CAP + 512];
    let tail = b"No conversation found";
    buf.extend_from_slice(tail);
    trim_stderr_front(&mut buf, STDERR_CAP);
    // V50-741：不得将整个缓冲排空到 0B，且须保留尾部错误信息。
    assert!(buf.len() >= STDERR_CAP - 3);
    assert!(buf.ends_with(tail));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build rt");
    rt.block_on(async {
        let stderr = Mutex::new(buf);
        let (_tx, mut rx) = watch::channel(true);
        let text = read_stderr_snapshot(&stderr, &mut rx, false).await;
        assert!(text.len() <= STDERR_CAP, "len={}", text.len());
        assert!(text.ends_with("No conversation found"));
    });
}

#[test]
fn dispatch_frame_accepts_response_with_null_or_non_string_method() {
    use std::collections::HashMap;
    use tokio::sync::oneshot;

    let pending: PendingMap = Arc::new(StdMutex::new(HashMap::new()));
    let queue = StdMutex::new(super::jsonrpc_guard::InboundQueueState::default());
    let (tx1, mut rx1) = oneshot::channel();
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("n:1".into(), (tx1, false));
    // V50-630：携带 `"method": null` 的合法响应不得被丢弃。
    let ev = dispatch_frame(
        json!({"jsonrpc":"2.0","id":1,"method":null,"result":{"ok":true}}),
        &pending,
        None,
        7,
        &queue,
    );
    assert!(ev.is_none());
    let (res, seq) = rx1.try_recv().expect("response delivered");
    assert_eq!(res.expect("ok")["ok"], true);
    assert_eq!(seq, 7);

    let (tx2, mut rx2) = oneshot::channel();
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("n:2".into(), (tx2, false));
    // 非字符串 method 但包含 error 时同样按响应交付。
    let _ = dispatch_frame(
        json!({"jsonrpc":"2.0","id":2,"method":42,"error":{"code":-32000,"message":"boom"}}),
        &pending,
        None,
        8,
        &queue,
    );
    let (res2, seq2) = rx2.try_recv().expect("error response delivered");
    assert!(res2.is_err());
    assert_eq!(seq2, 8);
}

#[tokio::test]
async fn orphan_id_null_error_does_not_abort_unrelated_in_flight_requests() {
    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let c1 = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("session/prompt", json!({}), Some(Duration::from_secs(2)))
                .await
        }
    });
    let c2 = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("other/call", json!({}), Some(Duration::from_secs(2)))
                .await
        }
    });
    let r1 = peer.recv().await;
    let r2 = peer.recv().await;
    // V50-635：多个在途请求时孤立 `id: null` 错误不得无差别打断健康请求。
    peer.send(&json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"stray"}}))
        .await;
    // 单纯非协议级错误码（-32000）同样不打断无关请求。
    peer.send(&json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"noise"}}))
        .await;
    peer.send(&json!({"jsonrpc":"2.0","id":r1["id"],"result":{"done":1}}))
        .await;
    peer.send(&json!({"jsonrpc":"2.0","id":r2["id"],"result":{"done":2}}))
        .await;
    assert_eq!(c1.await.expect("join1").expect("ok1")["done"], 1);
    assert_eq!(c2.await.expect("join2").expect("ok2")["done"], 2);
    rpc.shutdown().await;
}

#[tokio::test]
async fn drain_inbound_anchors_barrier_before_late_notifications() {
    // 直接验证 `InboundQueueState` 锚点：resp_seq=1 时 Barrier 必须插在 seq=2 迟到通知之前。
    let (rpc, mut inbound, mut peer) = duplex_rpc(4096);
    let waiter = rpc
        .start_call("session/prompt", json!({}))
        .await
        .expect("start_call");
    let req = peer.recv().await;
    // 响应前有一条正常通知。
    peer.send(&json!({"jsonrpc":"2.0","method":"session/update","params":{"n":1}}))
        .await;
    // 响应紧随其后，再跟一条迟到通知。
    peer.send(&json!({"jsonrpc":"2.0","id":req["id"],"result":{"stopReason":"end_turn"}}))
        .await;
    peer.send(&json!({"jsonrpc":"2.0","method":"session/update","params":{"n":2}}))
        .await;
    let _ = waiter.wait().await.expect("prompt response");

    // 显式验证响应前通知 n=1 被排空，同时不会错误阻塞或丢帧。
    let drain_task = tokio::spawn(async move {
        let mut seen = Vec::new();
        let mut barrier_at = None;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), inbound.recv()).await
        {
            match ev {
                RpcInbound::Notification { params, .. } => {
                    seen.push(params["n"].as_u64().unwrap_or(0));
                }
                RpcInbound::Barrier(tx) => {
                    barrier_at = Some(seen.len());
                    let _ = tx.send(());
                    break;
                }
                RpcInbound::Closed { .. } => break,
                RpcInbound::Request { .. } => {}
            }
        }
        (seen, barrier_at)
    });
    let _ = rpc.drain_inbound_on_turn_end().await;
    let (seen, barrier_at) = drain_task.await.expect("drain join");
    assert!(seen.contains(&1), "seen={seen:?}");
    assert!(barrier_at.is_some());
    rpc.shutdown().await;
}

#[test]
fn reap_child_sync_reaps_short_lived_child_without_zombie() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build rt");
    let (child, pid) = rt.block_on(async {
        let child = mesh_execution::agent_command(
            std::path::Path::new("/bin/sh"),
            std::path::Path::new("."),
        )
        .args(["-c", "sleep 30"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn sleeper");
        let pid = child.id().expect("pid");
        (child, pid)
    });
    // 模拟 Tokio runtime 销毁后 Drop 同步回收子进程（V50-242）。
    drop(rt);
    super::ndjson_io::reap_child_sync(child);
    #[cfg(unix)]
    {
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build rt2");
        let still_exists = rt2.block_on(mesh_execution::process_identity(pid));
        assert!(still_exists.is_none(), "pid {pid} 应已被杀掉并回收");
        let ps = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps stat");
        let stat = String::from_utf8_lossy(&ps.stdout);
        assert!(stat.trim().is_empty(), "pid {pid} 不得滞留僵尸态: {stat:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reap_child_sync_delegates_to_live_runtime_and_reaps_without_zombie() {
    let child =
        mesh_execution::agent_command(std::path::Path::new("/bin/sh"), std::path::Path::new("."))
            .args(["-c", "trap '' TERM; while :; do sleep 30; done"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
    let pid = child.id().expect("pid");
    let started = std::time::Instant::now();
    super::ndjson_io::reap_child_sync(child);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "runtime 存活时不应同步忙等 200ms"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while mesh_execution::process_identity(pid).await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("异步 wait 必须完成子进程回收");
}
