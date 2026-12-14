//! `JsonRpcClient` 单元测试。

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

#[tokio::test]
async fn lost_inbound_consumer_fails_closed() {
    let (io, _peer) = tokio::io::duplex(512);
    let (reader, writer) = tokio::io::split(io);
    let (ch, rx) = NdjsonChannel::from_streams(writer, reader);
    let (rpc, inbound) = JsonRpcClient::new(ch, rx);
    drop(inbound);
    assert!(rpc.flush_inbound().await.is_err());
    assert!(rpc.is_closed());
}

#[tokio::test]
async fn handles_call_notification_and_reverse_request() {
    let (client_io, server_io) = tokio::io::duplex(8192);
    let (client_r, client_w) = tokio::io::split(client_io);
    let (server_r, mut server_w) = tokio::io::split(server_io);

    let (ch, rx) = NdjsonChannel::from_streams(client_w, client_r);
    let (rpc, mut inbound) = JsonRpcClient::new(ch, rx);
    let rpc = Arc::new(rpc);

    let rpc_call = Arc::clone(&rpc);
    let call_task = tokio::spawn(async move {
        rpc_call
            .call("ping", json!({"n": 1}), Some(Duration::from_secs(2)))
            .await
    });

    let mut server_lines = BufReader::new(server_r).lines();
    let req_line = server_lines
        .next_line()
        .await
        .expect("read req")
        .expect("req exists");
    let req: Value = serde_json::from_str(&req_line).expect("json req");
    assert_eq!(req["method"], "ping");

    // 服务端先推送一条通知与一条反向审批请求，再返回原调用结果。
    let frames = [
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"ok": 1}}),
        json!({"jsonrpc": "2.0", "id": 99, "method": "session/request_permission", "params": {"x": 2}}),
        json!({"jsonrpc": "2.0", "id": req["id"], "result": {"pong": true}}),
    ];
    for frame in frames {
        let text = format!("{}\n", serde_json::to_string(&frame).expect("ser"));
        server_w.write_all(text.as_bytes()).await.expect("write");
    }
    server_w.flush().await.expect("flush");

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

    let reply_line = server_lines
        .next_line()
        .await
        .expect("read reply")
        .expect("reply exists");
    let reply: Value = serde_json::from_str(&reply_line).expect("json reply");
    assert_eq!(reply["id"], 99);
    assert_eq!(reply["result"]["outcome"], "selected");

    let res = call_task.await.expect("join").expect("rpc result");
    assert_eq!(res["pong"], true);
    rpc.shutdown().await;
}

#[tokio::test]
async fn dropped_call_and_local_timeout_do_not_leave_pending_entries() {
    let (io, _peer) = tokio::io::duplex(1024);
    let (r, w) = tokio::io::split(io);
    let (ch, rx) = NdjsonChannel::from_streams(w, r);
    let (rpc, _inbound) = JsonRpcClient::new(ch, rx);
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
    let (io, _peer) = tokio::io::duplex(1024);
    let (r, w) = tokio::io::split(io);
    let (ch, rx) = NdjsonChannel::from_streams(w, r);
    let (rpc, mut inbound) = JsonRpcClient::new(ch, rx);
    let rpc = Arc::new(rpc);
    drop(ShutdownGuard(Some(Arc::clone(&rpc))));
    let event = tokio::time::timeout(Duration::from_secs(1), inbound.recv())
        .await
        .unwrap();
    assert!(matches!(event, Some(RpcInbound::Closed { .. })));
    assert!(rpc.is_closed());
}

#[tokio::test]
async fn only_valid_error_responses_are_remote_rejections() {
    let (io, peer) = tokio::io::duplex(1024);
    let (r, w) = tokio::io::split(io);
    let (ch, rx) = NdjsonChannel::from_streams(w, r);
    let (rpc, _inbound) = JsonRpcClient::new(ch, rx);
    let mut peer = BufReader::new(peer);
    for (error, remote) in [
        (json!({"code":-32000, "message":"session not found"}), true),
        (json!({"message":"缺少错误码"}), false),
    ] {
        let server = async {
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let res = json!({"id":req["id"], "error":error});
            peer.get_mut()
                .write_all(format!("{res}\n").as_bytes())
                .await
                .unwrap();
        };
        let call = rpc.call_detailed("thread/resume", Value::Null, Some(Duration::from_secs(1)));
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(call, server) })
                .await
                .unwrap();
        assert_eq!(matches!(result.unwrap_err(), RpcFailure::Remote(_)), remote);
    }
}
