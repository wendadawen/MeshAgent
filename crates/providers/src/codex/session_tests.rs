use super::*;
use crate::codex::conn::LiveCodex;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

async fn setup() -> (
    CodexSession,
    mpsc::UnboundedReceiver<DriverEvent>,
    BufReader<DuplexStream>,
) {
    let (state, events) = CodexState::for_test();
    let (io, peer) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(io);
    let (ch, frames) = NdjsonChannel::from_streams(w, r);
    let (rpc, _inbound) = JsonRpcClient::new(ch, frames);
    state
        .conn
        .set(Arc::new(LiveCodex {
            rpc: Arc::new(rpc),
            thread_id: "t".into(),
        }))
        .await;
    (
        CodexSession {
            state: Arc::new(state),
        },
        events,
        BufReader::new(peer),
    )
}

async fn receive(peer: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(1), peer.read_line(&mut line))
        .await
        .expect("等待请求超时")
        .expect("读取请求");
    serde_json::from_str(&line).expect("请求格式")
}

#[tokio::test]
async fn compact_cancelled_during_handshake_cannot_send_into_next_turn() {
    let (session, mut events, mut peer) = setup().await;
    let ready = session.state.ready_gate.lock().await;
    let first = session.begin_turn_state(true).await.expect("压缩");
    let task = run_compact(Arc::clone(&session.state), first);
    tokio::pin!(task);
    // 首次轮询必须阻塞在握手锁上，随后打断并开新轮。
    tokio::select! { biased;
        _ = &mut task => panic!("压缩未等待握手"),
        _ = std::future::ready(()) => {}
    }
    session.interrupt().await.expect("打断");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
    let next = session.begin_turn_state(false).await.expect("下一轮");
    drop(ready);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("过期任务退出");
    let live = session.state.conn.get_alive().await.expect("连接");
    live.rpc.notify("marker", json!({})).await.expect("标记");
    assert_eq!(receive(&mut peer).await["method"], "marker");
    assert!(session.state.flags.running(next));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn late_compact_failure_cannot_finish_new_turn() {
    let (session, mut events, mut peer) = setup().await;
    let first = session.begin_turn_state(true).await.expect("压缩");
    let task = tokio::spawn(run_compact(Arc::clone(&session.state), first));
    let req = receive(&mut peer).await;
    assert_eq!(req["method"], "thread/compact/start");
    session.interrupt().await.expect("打断");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
    let next = session.begin_turn_state(false).await.expect("下一轮");
    let err = json!({"id":req["id"], "error":{"code":-32000,"message":"压缩失败"}});
    peer.get_mut()
        .write_all(format!("{err}\n").as_bytes())
        .await
        .expect("错误回包");
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("旧任务退出")
        .expect("正常退出");
    session.state.finish_turn(first, false, false, None).await;
    assert!(session.state.flags.running(next));
    assert!(events.try_recv().is_err());
}
