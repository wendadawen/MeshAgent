//! 驱动单测共享夹具：内存双工通道、JSON 行帧读写、事件接收与测试模型构造。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::ModelInfo;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::{BoundedRx, NdjsonChannel};
use crate::traits::DriverEvent;

const TEST_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// 内存双工对端包装：提供统一的 JSON 行帧收发、带超时读取与半关闭能力。
pub(crate) struct TestPeer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl TestPeer {
    pub(crate) fn new(stream: DuplexStream) -> Self {
        let (r, w) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(r),
            writer: w,
        }
    }

    pub(crate) async fn send(&mut self, value: &Value) {
        let line = format!("{}\n", serde_json::to_string(value).expect("序列化测试帧"));
        self.send_raw(&line).await;
    }

    pub(crate) async fn send_raw(&mut self, raw: &str) {
        tokio::time::timeout(TEST_IO_TIMEOUT, async {
            self.writer.write_all(raw.as_bytes()).await?;
            self.writer.flush().await
        })
        .await
        .expect("写入测试帧超时")
        .expect("写入测试帧失败");
    }

    pub(crate) async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(TEST_IO_TIMEOUT, self.reader.read_line(&mut line))
            .await
            .expect("读取测试帧超时")
            .expect("读取测试帧失败");
        assert!(n > 0, "测试通道意外 EOF");
        serde_json::from_str(&line).expect("解析测试帧 JSON 失败")
    }

    pub(crate) async fn recv_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = tokio::time::timeout(TEST_IO_TIMEOUT, self.reader.read_line(&mut line))
            .await
            .expect("读取测试行超时")
            .expect("读取测试行失败");
        (n > 0).then_some(line)
    }

    pub(crate) async fn shutdown_write(&mut self) {
        let _ = self.writer.shutdown().await;
    }

    pub(crate) fn split(self) -> (BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>) {
        (self.reader, self.writer)
    }
}

/// 创建内存双工原始 `NdjsonChannel` 与对端 `TestPeer`。
pub(crate) fn duplex_ndjson_raw(buf: usize) -> (NdjsonChannel, BoundedRx<Value>, TestPeer) {
    let (client, server) = tokio::io::duplex(buf);
    let (cr, cw) = tokio::io::split(client);
    let (ch, rx) = NdjsonChannel::from_streams(cw, cr);
    (ch, rx, TestPeer::new(server))
}

/// 创建内存双工 `Arc<NdjsonChannel>` 与对端 `TestPeer`。
pub(crate) fn duplex_ndjson(buf: usize) -> (Arc<NdjsonChannel>, BoundedRx<Value>, TestPeer) {
    let (ch, rx, peer) = duplex_ndjson_raw(buf);
    (Arc::new(ch), rx, peer)
}

/// 创建内存双工 `Arc<JsonRpcClient>` 与对端 `TestPeer`。
pub(crate) fn duplex_rpc(buf: usize) -> (Arc<JsonRpcClient>, BoundedRx<RpcInbound>, TestPeer) {
    let (ch, raw_rx, peer) = duplex_ndjson_raw(buf);
    let (rpc, inbound) = JsonRpcClient::new(ch, raw_rx);
    (Arc::new(rpc), inbound, peer)
}

/// 带超时接收下一条 `DriverEvent`。
pub(crate) async fn recv_event(rx: &mut mpsc::UnboundedReceiver<DriverEvent>) -> DriverEvent {
    tokio::time::timeout(TEST_IO_TIMEOUT, rx.recv())
        .await
        .expect("等待驱动事件超时")
        .expect("驱动事件通道已关闭")
}

/// 断言 `PendingMap` 中匹配谓词的条目数恰好为 `expected`（同时排空匹配项验证隔离性）。
pub(crate) async fn assert_drained_count<T, F>(
    map: &crate::session_kit::PendingMap<T>,
    expected: usize,
    pred: F,
    msg: &str,
) where
    F: FnMut(&T) -> bool,
{
    assert_eq!(map.drain_if(pred).await.len(), expected, "{msg}");
}

/// 构造默认字段齐全的测试用 `ModelInfo`。
pub(crate) fn test_model_info(id: &str, label: &str) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        label: label.into(),
        efforts: Vec::new(),
        default_effort: None,
        supports_fast: false,
        supports_thinking: false,
        default_thinking: false,
        supports_image: false,
        context_tiers: Vec::new(),
        default_context_tier: None,
    }
}

/// 动态内容只作为数据，执行入口始终指向只读夹具。
#[cfg(unix)]
pub(crate) fn install_shell_script(bin: &std::path::Path, script: &str) {
    let runner = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/run-script.sh"
    );
    std::fs::write(bin.with_extension("sh"), script).expect("写入测试脚本");
    std::os::unix::fs::symlink(runner, bin).expect("链接固定入口");
}
