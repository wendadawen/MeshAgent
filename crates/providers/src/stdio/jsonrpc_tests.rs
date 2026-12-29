//! `JsonRpcClient` 单元测试。

use tokio::io::AsyncWriteExt;

use super::*;
use crate::stdio::jsonrpc_guard::ShutdownGuard;
use crate::test_support::{duplex_ndjson_raw, duplex_rpc};

#[tokio::test]
async fn lost_inbound_consumer_fails_closed() {
    let (rpc, inbound, _peer) = duplex_rpc(512);
    drop(inbound);
    assert!(rpc.flush_inbound().await.is_err());
    assert!(rpc.is_closed());
}

#[tokio::test]
async fn handles_call_notification_and_reverse_request() {
    let (rpc, mut inbound, mut peer) = duplex_rpc(8192);

    let rpc_call = Arc::clone(&rpc);
    let call_task = tokio::spawn(async move {
        rpc_call
            .call("ping", json!({"n": 1}), Some(Duration::from_secs(2)))
            .await
    });

    let req = peer.recv().await;
    assert_eq!(req["method"], "ping");

    // 服务端先推送一条通知与一条反向审批请求，再返回原调用结果。
    for frame in [
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"ok": 1}}),
        json!({"jsonrpc": "2.0", "id": 99, "method": "session/request_permission", "params": {"x": 2}}),
        json!({"jsonrpc": "2.0", "id": req["id"], "result": {"pong": true}}),
    ] {
        peer.send(&frame).await;
    }

    assert!(matches!(
        inbound.recv().await,
        Some(RpcInbound::Notification { method, .. }) if method == "session/update"
    ));
    let rev_id = match inbound.recv().await {
        Some(RpcInbound::Request { id, method, .. }) if method == "session/request_permission" => {
            id
        }
        other => panic!("unexpected inbound: {other:?}"),
    };
    rpc.reply_ok(rev_id, json!({"outcome": "selected"}))
        .await
        .expect("reply ok");

    let reply = peer.recv().await;
    assert_eq!(reply["id"], 99);
    assert_eq!(reply["result"]["outcome"], "selected");

    let res = call_task.await.expect("join").expect("rpc result");
    assert_eq!(res["pong"], true);
    rpc.shutdown().await;
}

#[tokio::test]
async fn dropped_call_and_local_timeout_do_not_leave_pending_entries() {
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    {
        let mut call = Box::pin(rpc.call("turn/steer", Value::Null, None));
        tokio::select! { biased;
            _ = &mut call => panic!("不应收到回包"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(rpc.pending.lock().unwrap().len(), 1);
    }
    assert!(rpc.pending.lock().unwrap().is_empty());
    let result = rpc
        .call_detailed("session/load", Value::Null, Some(Duration::ZERO))
        .await;
    assert!(matches!(result, Err(RpcFailure::Local(_))));
    assert!(rpc.pending.lock().unwrap().is_empty());
    assert!(!rpc.is_closed());
}

#[tokio::test]
async fn cancelled_handshake_closes_rpc_even_while_pump_owns_it() {
    let (rpc, mut inbound, _peer) = duplex_rpc(1024);
    drop(ShutdownGuard(Some(Arc::clone(&rpc))));
    let event = tokio::time::timeout(Duration::from_secs(1), inbound.recv())
        .await
        .unwrap();
    assert!(matches!(event, Some(RpcInbound::Closed { .. })));
    assert!(rpc.is_closed());
}

#[tokio::test]
async fn only_valid_error_responses_are_remote_rejections() {
    let (rpc, _inbound, mut peer) = duplex_rpc(1024);
    for (error, remote) in [
        (json!({"code":-32000, "message":"session not found"}), true),
        (json!({"message":"缺少错误码"}), false),
    ] {
        let server = async {
            let req = peer.recv().await;
            peer.send(&json!({"id":req["id"], "error":error})).await;
        };
        let call = rpc.call_detailed("thread/resume", Value::Null, Some(Duration::from_secs(1)));
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(call, server) })
                .await
                .unwrap();
        assert_eq!(matches!(result.unwrap_err(), RpcFailure::Remote(_)), remote);
    }
}

#[tokio::test]
async fn inbound_queue_overflow_shuts_down_channel_and_fails_pending() {
    let (rpc, inbound, peer) = duplex_rpc(64 * 1024);
    let (_server_r, mut server_w) = peer.split();

    let pending_call = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("slow", json!({}), Some(Duration::from_secs(5)))
                .await
        }
    });
    // 持续写入超过 INBOUND_CHANNEL_CAP + MAX_BUFFERED_INBOUND 的通知帧，且不消费 inbound。
    let writer = tokio::spawn(async move {
        let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"spam\",\"params\":{}}\n";
        for _ in 0..5000 {
            if server_w.write_all(line).await.is_err() {
                break;
            }
        }
        let _ = server_w.flush().await;
    });

    let err = tokio::time::timeout(Duration::from_secs(5), pending_call)
        .await
        .expect("溢出应在超时前断开")
        .expect("call task 无 panic")
        .expect_err("积压超限必须失败");
    assert!(err.to_string().contains("积压超限"));
    assert!(rpc.is_closed(), "积压超限必须主动关停底层通道");
    writer.abort();
    drop(inbound);
}

#[tokio::test]
async fn dead_consumer_triggers_shutdown_and_flush_fails_fast() {
    let (rpc, inbound, mut peer) = duplex_rpc(4096);
    drop(inbound);

    peer.send(&json!({"jsonrpc":"2.0","method":"ping","params":{}}))
        .await;

    // 消费端已关闭：flush_inbound 应快速失败（远小于 2s 超时）且底层通道已关停。
    let started = std::time::Instant::now();
    assert!(rpc.flush_inbound().await.is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(rpc.is_closed());
}

#[tokio::test]
async fn redactor_strips_secrets_from_rpc_errors_and_close_reason() {
    let servers = vec![mesh_protocol::ExternalMcpServer {
        name: "s1".into(),
        command: "/bin/true".into(),
        args: Vec::new(),
        env: vec![("TOKEN".into(), "top-secret-token-999".into())],
    }];
    let (ch, rx, mut peer) = duplex_ndjson_raw(4096);
    let (rpc, _inbound) =
        JsonRpcClient::with_redactor(ch, rx, Some(crate::redact::build_mcp_redactor(&servers)));

    let server = async {
        let req = peer.recv().await;
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "error": { "code": -32000, "message": "failed with top-secret-token-999" }
        }))
        .await;
    };
    let (res, ()) = tokio::join!(
        rpc.call("check", json!({}), Some(Duration::from_secs(2))),
        server
    );
    let err = res.expect_err("应返回脱敏后的远端错误").to_string();
    assert!(!err.contains("top-secret-token-999"));
    assert!(err.contains("***"));
}

#[tokio::test]
async fn drain_inbound_on_turn_end_rejects_overflow_and_dead_consumer_fast() {
    // 1) 消费端丢弃后，drain_inbound_on_turn_end 必须快速失败关闭，不得误返 Ok 或干等 2s。
    let (rpc, inbound, mut peer) = duplex_rpc(4096);
    drop(inbound);
    peer.send(&json!({"jsonrpc":"2.0","method":"ping","params":{}}))
        .await;
    let started = std::time::Instant::now();
    assert!(rpc.drain_inbound_on_turn_end().await.is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(rpc.is_closed());

    // 2) 入站队列积压溢出后，drain_inbound_on_turn_end 立即报错且不再追加栅栏。
    let (rpc2, _inbound2, peer2) = duplex_rpc(64 * 1024);
    let (_r2, mut w2) = peer2.split();
    let writer = tokio::spawn(async move {
        let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"spam\",\"params\":{}}\n";
        for _ in 0..5000 {
            if w2.write_all(line).await.is_err() {
                break;
            }
        }
        let _ = w2.flush().await;
    });
    tokio::time::timeout(Duration::from_secs(5), rpc2.wait_closed())
        .await
        .expect("溢出应关闭连接");
    let err = rpc2
        .drain_inbound_on_turn_end()
        .await
        .expect_err("溢出后 drain 必须报错");
    assert!(err.to_string().contains("积压超限"), "got: {err}");
    writer.abort();

    // 3) 溢出且存在非空 stderr 时，Closed.stderr 必须同时保留溢出原因与 stderr 诊断。
    let (ch3, rx3, peer3) = duplex_ndjson_raw(64 * 1024);
    ch3.stderr_handle()
        .lock()
        .await
        .extend_from_slice(b"upstream burst stderr");
    let (rpc3, mut inbound3) = JsonRpcClient::new(ch3, rx3);
    let (_r3, mut w3) = peer3.split();
    let spammer = tokio::spawn(async move {
        let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"spam\",\"params\":{}}\n";
        for _ in 0..5000 {
            if w3.write_all(line).await.is_err() {
                break;
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(5), rpc3.wait_closed())
        .await
        .expect("溢出应关闭");
    spammer.abort();
    let mut close_stderr = None;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), inbound3.recv()).await {
        if let RpcInbound::Closed { stderr } = ev {
            close_stderr = Some(stderr);
            break;
        }
    }
    let detail = close_stderr.expect("应收到 Closed");
    assert!(detail.contains("积压超限"), "got: {detail}");
    assert!(detail.contains("upstream burst stderr"), "got: {detail}");
}

#[tokio::test]
async fn matches_integral_float_id_fails_id_null_error_and_rejects_malformed_frames() {
    let (rpc, _inbound, mut peer) = duplex_rpc(4096);

    // 1) 浮点整型 id (e.g. 1.0) 须命中 pending 等待者。
    let call1 = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("ping", json!({}), Some(Duration::from_secs(2)))
                .await
        }
    });
    let req1 = peer.recv().await;
    let id1 = req1["id"].as_u64().expect("u64 id") as f64;
    peer.send(&json!({"jsonrpc": "2.0", "id": id1, "result": {"ok": 1}}))
        .await;
    assert_eq!(call1.await.expect("join").expect("ok")["ok"], 1);

    // 2) 非字符串 method 撞在途 id 不得误判为 Ok(null)；随后缺 result 且缺 error 必须报错。
    let call2 = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("bad", json!({}), Some(Duration::from_secs(2)))
                .await
        }
    });
    let req2 = peer.recv().await;
    peer.send(&json!({"jsonrpc": "2.0", "id": req2["id"], "method": 123}))
        .await;
    peer.send(&json!({"jsonrpc": "2.0", "id": req2["id"]}))
        .await;
    let err2 = call2
        .await
        .expect("join")
        .expect_err("缺 result/error 必须失败");
    assert!(err2.to_string().contains("缺少 result 和 error"));

    // 3) JSON-RPC 2.0 id: null 错误帧必须失败在途请求而非永久挂死。
    let call3 = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("parse", json!({}), Some(Duration::from_secs(2)))
                .await
        }
    });
    let _req3 = peer.recv().await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": { "code": -32700, "message": "Parse error" }
    }))
    .await;
    let err3 = call3
        .await
        .expect("join")
        .expect_err("id:null 错误必须失败");
    assert!(err3.to_string().contains("Parse error"));
    rpc.shutdown().await;
}

#[tokio::test]
async fn inbound_byte_budget_overflow_closes_channel_clears_queue_and_fails_pending() {
    let (ch, raw_rx, peer) = duplex_ndjson_raw(64 * 1024);
    let (rpc, mut inbound) = JsonRpcClient::with_redactor_and_budget(ch, raw_rx, None, 2048);
    let rpc = Arc::new(rpc);
    let pending_call = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move {
            rpc.call("slow", json!({}), Some(Duration::from_secs(5)))
                .await
        }
    });
    let (mut server_r, mut server_w) = peer.split();
    let mut req_line = String::new();
    let _ = tokio::io::AsyncBufReadExt::read_line(&mut server_r, &mut req_line)
        .await
        .expect("等待 slow 请求落槽");
    let payload = "x".repeat(1200);
    let line =
        format!("{{\"jsonrpc\":\"2.0\",\"method\":\"spam\",\"params\":{{\"d\":\"{payload}\"}}}}\n");
    for _ in 0..8 {
        if server_w.write_all(line.as_bytes()).await.is_err() {
            break;
        }
    }
    let _ = server_w.flush().await;
    let err = tokio::time::timeout(Duration::from_secs(2), pending_call)
        .await
        .expect("字节预算溢出应迅速断开")
        .expect("join")
        .expect_err("字节预算溢出必须失败");
    assert!(err.to_string().contains("积压超限"), "got: {err}");
    assert!(rpc.is_closed());
    let mut saw_closed = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), inbound.recv()).await {
        if let RpcInbound::Closed { stderr } = ev {
            assert!(stderr.contains("积压超限"), "got: {stderr}");
            saw_closed = true;
            break;
        }
    }
    assert!(saw_closed, "必须收到 Closed 事件");
}
