//! `JsonRpcClient` 单元测试。

use tokio::io::AsyncWriteExt;

use super::*;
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
