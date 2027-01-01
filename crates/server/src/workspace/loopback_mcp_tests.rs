use std::sync::Mutex as StdMutex;

use tokio::sync::oneshot;
use tokio::time::timeout;
use uuid::Uuid;

use super::*;
use std::path::PathBuf;

const WAIT: Duration = Duration::from_secs(5);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("mesh-loopback-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            warn!("清理测试临时目录失败: {err}");
        }
    }
}

async fn bind() -> Result<(TcpListener, SocketAddr), std::io::Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    Ok((listener, addr))
}

#[test]
fn token_book_issues_reuses_resolves_and_revokes() -> Result<(), std::io::Error> {
    let dir = TempDir::new()?;
    let mut book: TokenBook<u32> = TokenBook::default();
    let a = book
        .ensure("a/1", &dir.0, "team-", 1)
        .ok_or(std::io::ErrorKind::Other)?;
    let a_name = a
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(std::io::ErrorKind::Other)?;
    assert!(a_name.starts_with("team-") && a_name.ends_with(".token"));
    let a_underscore = book
        .ensure("a_1", &dir.0, "team-", 3)
        .ok_or(std::io::ErrorKind::Other)?;
    assert_ne!(a, a_underscore, "不同键不得因字符折叠发生文件名碰撞");
    let token = std::fs::read_to_string(&a)?;
    let b = book
        .ensure("b", &dir.0, "team-", 2)
        .ok_or(std::io::ErrorKind::Other)?;

    assert_eq!(book.resolve(&token), Some(("a/1", &1)));
    assert!(book.resolve("").is_none() && book.resolve("wrong").is_none());
    // 复用同一令牌并刷新元数据，文件内容不变。
    assert_eq!(book.ensure("a/1", &dir.0, "team-", 9).as_ref(), Some(&a));
    assert_eq!(std::fs::read_to_string(&a)?, token);
    assert_eq!(book.resolve(&token), Some(("a/1", &9)));

    book.revoke("a/1");
    assert!(book.resolve(&token).is_none() && !a.exists() && b.exists());
    book.revoke_all();
    assert!(book.is_empty() && !b.exists());

    let mut book = TokenBook::default();
    let lease = book
        .prepare_file("parent", &dir.0, "team-")
        .ok_or(std::io::ErrorKind::Other)?;
    let path = lease
        .write_if_current(|| lease.is_current(&book, "parent"))
        .ok_or(std::io::ErrorKind::Other)?;
    std::fs::remove_file(&path)?;
    assert_eq!(
        lease.write_if_current(|| lease.is_current(&book, "parent")),
        Some(path.clone())
    );
    book.revoke("parent");
    let replacement = book
        .prepare_file("parent", &dir.0, "team-")
        .ok_or(std::io::ErrorKind::Other)?;
    assert!(
        lease
            .write_if_current(|| lease.is_current(&book, "parent"))
            .is_none()
    );
    assert!(!path.exists());
    assert!(
        replacement
            .write_if_current(|| replacement.is_current(&book, "parent"))
            .is_some()
    );
    book.revoke_all();
    Ok(())
}

#[test]
fn sweep_orphan_tokens_only_removes_matching_token_files() -> Result<(), std::io::Error> {
    let dir = TempDir::new()?;
    for name in ["team-x.token", "other.token", "team-y.txt"] {
        std::fs::write(dir.0.join(name), "stale")?;
    }
    sweep_orphan_tokens(&dir.0, "team-");
    assert!(!dir.0.join("team-x.token").exists());
    assert!(dir.0.join("other.token").exists() && dir.0.join("team-y.txt").exists());
    // 目录不存在视为无遗留，不得报错或创建目录。
    sweep_orphan_tokens(&dir.0.join("missing"), "");
    assert!(!dir.0.join("missing").exists());
    Ok(())
}

#[tokio::test]
async fn rpc_timeout_stops_waiting_without_killing_running_tool() -> Result<(), std::io::Error> {
    let (listener, addr) = bind().await?;
    let shutdown = Arc::new(Notify::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let slot = Arc::new(StdMutex::new(Some((release_rx, done_tx))));
    let handler = Arc::new(move |_req: BridgeRequest| {
        let slot = Arc::clone(&slot);
        async move {
            let taken = slot.lock().ok().and_then(|mut guard| guard.take());
            if let Some((release, done)) = taken {
                let _ = release.await;
                let _ = done.send(());
            }
            BridgeResponse {
                ok: true,
                text: "完成".into(),
            }
        }
    });
    tokio::spawn(serve_loopback_rpc(
        listener,
        arm_shutdown(&shutdown),
        Duration::from_millis(100),
        handler,
    ));

    let resp = forward_tool_call(addr, "t", "slow".into(), json!({}), WAIT, "测试").await;
    assert!(
        !resp.ok && resp.text.contains("仍在 Hub 后台继续执行"),
        "{resp:?}"
    );
    // 等待响应已超时，但工具任务必须仍存活：放行后能够跑完并发出完成信号。
    assert!(release_tx.send(()).is_ok(), "工具执行任务不应被超时 drop");
    assert!(timeout(WAIT, done_rx).await.is_ok_and(|r| r.is_ok()));
    shutdown.notify_waiters();
    Ok(())
}

#[tokio::test]
async fn shutdown_armed_before_serve_starts_is_never_lost() -> Result<(), std::io::Error> {
    let (listener, _) = bind().await?;
    let shutdown = Arc::new(Notify::new());
    let stop = arm_shutdown(&shutdown);
    // 服务协程尚未运行时就发出停机：预注册保证通知不丢。
    shutdown.notify_waiters();
    let handler = Arc::new(|_req: BridgeRequest| async {
        BridgeResponse {
            ok: true,
            text: String::new(),
        }
    });
    let served = timeout(
        WAIT,
        serve_loopback_rpc(listener, stop, Duration::from_secs(1), handler),
    )
    .await;
    assert!(served.is_ok(), "预注册的停机通知必须让服务循环立即退出");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn transient_accept_error_retries_and_allows_shutdown() {
    let stop = Notify::new();
    let mut attempts = 0;
    let accept = || {
        attempts += 1;
        std::future::ready(if attempts == 1 {
            Err(std::io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        })
    };
    timeout(
        Duration::from_secs(1),
        run_bounded_accept(stop.notified(), 8, "test", accept, |(), _permit| {
            stop.notify_one();
        }),
    )
    .await
    .unwrap();
    assert_eq!(attempts, 2);
}

#[tokio::test]
async fn timed_out_exec_retains_concurrency_permit_and_client_timeout_exceeds_server()
-> Result<(), std::io::Error> {
    assert_eq!(
        client_rpc_timeout(Duration::from_secs(30)),
        Duration::from_secs(35)
    );
    let (listener, addr) = bind().await?;
    let sem = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&sem)
        .try_acquire_owned()
        .map_err(|_| std::io::Error::other("acquire permit"))?;
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let slot = Arc::new(StdMutex::new(Some(release_rx)));
    let handler = Arc::new(move |_req: BridgeRequest| {
        let slot = Arc::clone(&slot);
        async move {
            if let Some(rx) = slot.lock().ok().and_then(|mut g| g.take()) {
                let _ = rx.await;
            }
            BridgeResponse {
                ok: true,
                text: "done".into(),
            }
        }
    });
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            handle_conn(stream, Duration::from_millis(50), handler, permit).await;
        }
    });

    let resp = forward_tool_call(
        addr,
        "tok",
        "slow".into(),
        json!({}),
        client_rpc_timeout(Duration::from_millis(50)),
        "测试",
    )
    .await;
    assert!(!resp.ok && resp.text.contains("仍在 Hub 后台继续执行"));
    // 连接已返回超时响应，但后台 exec 未结束前并发 permit 必须持续占用。
    assert!(Arc::clone(&sem).try_acquire_owned().is_err());

    let _ = release_tx.send(());
    assert!(
        timeout(WAIT, Arc::clone(&sem).acquire_owned())
            .await
            .is_ok_and(|r| r.is_ok())
    );
    let _ = timeout(WAIT, server).await;
    Ok(())
}

#[tokio::test]
async fn bounded_utf8_line_reports_too_large_before_utf8_check_on_multibyte_split()
-> Result<(), std::io::Error> {
    // 10 字节上限 + 1 字节探测窗口会恰好把 4 个 3 字节中文字符（12 字节）劈在多字节中间；必须准确报 TooLarge。
    let multibyte = "你好世界\n";
    assert!(matches!(
        read_bounded_utf8_line(multibyte.as_bytes(), 10).await,
        Err(BoundedLineError::TooLarge)
    ));
    assert_eq!(
        read_bounded_utf8_line(multibyte.as_bytes(), 16).await.ok(),
        Some(multibyte.to_owned())
    );
    assert!(matches!(
        read_bounded_utf8_line(&[0xff, 0xfe, b'\n'][..], 16).await,
        Err(BoundedLineError::InvalidUtf8)
    ));

    // 端到端验证：超过 MAX_REQ_BYTES 的多字节 UTF-8 请求必须收到明确的“请求载荷超出上限”响应，而非静默断连。
    let (listener, addr) = bind().await?;
    let shutdown = Arc::new(Notify::new());
    let handler = Arc::new(|_req: BridgeRequest| async {
        BridgeResponse {
            ok: true,
            text: "ok".into(),
        }
    });
    tokio::spawn(serve_loopback_rpc(
        listener,
        arm_shutdown(&shutdown),
        WAIT,
        handler,
    ));

    let mut stream = TcpStream::connect(addr).await?;
    let huge_zh = "中".repeat(MAX_REQ_BYTES / 3 + 2);
    assert!(huge_zh.len() > MAX_REQ_BYTES);
    let mut payload = format!("{{\"token\":\"t\",\"tool\":\"x\",\"arguments\":\"{huge_zh}\"}}\n");
    if payload.len() <= MAX_REQ_BYTES {
        payload.push_str("中\n");
    }
    let _ = stream.write_all(payload.as_bytes()).await;
    let _ = stream.flush().await;
    let reply_line = timeout(WAIT, read_bounded_utf8_line(stream, MAX_RESP_BYTES))
        .await
        .map_err(|_| std::io::Error::other("读取超限回包超时"))?
        .map_err(|_| std::io::Error::other("超限回包读取失败"))?;
    let resp: BridgeResponse =
        serde_json::from_str(&reply_line).map_err(|e| std::io::Error::other(e.to_string()))?;
    assert!(
        !resp.ok && resp.text.contains("请求载荷超出上限"),
        "{resp:?}"
    );
    shutdown.notify_waiters();
    Ok(())
}

#[tokio::test]
async fn forward_tool_call_surfaces_payload_too_large_error_on_broken_pipe() -> std::io::Result<()>
{
    // BUG-082: server replies with payload-too-large and closes before client finishes >2MiB write.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let shutdown = Arc::new(Notify::new());
    let handler = Arc::new(|_req: BridgeRequest| async {
        BridgeResponse {
            ok: true,
            text: "ok".into(),
        }
    });
    tokio::spawn(serve_loopback_rpc(
        listener,
        arm_shutdown(&shutdown),
        WAIT,
        handler,
    ));

    let resp = forward_tool_call(
        addr,
        "tok",
        "tool".into(),
        serde_json::json!({ "blob": "a".repeat(MAX_REQ_BYTES + 128) }),
        WAIT,
        "测试",
    )
    .await;
    assert!(
        !resp.ok && resp.text.contains("请求载荷超出上限"),
        "应保留服务端超限错误而非 Broken pipe: {resp:?}"
    );
    shutdown.notify_waiters();
    Ok(())
}

#[test]
fn parse_stdio_message_rejects_invalid_utf8_arrays_and_null_id() {
    // BUG-467: invalid UTF-8 -> -32700, batch array / non-object / explicit id:null -> -32600.
    match parse_stdio_message(&[0xff, 0xfe, b'\n']) {
        StdioAction::Reply(v) => assert_eq!(v["error"]["code"], -32700),
        _ => panic!("非法 UTF-8 应返回 -32700"),
    }
    match parse_stdio_message(br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#) {
        StdioAction::Reply(v) => assert_eq!(v["error"]["code"], -32600),
        _ => panic!("批量数组应返回 -32600"),
    }
    match parse_stdio_message(br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#) {
        StdioAction::Reply(v) => assert_eq!(v["error"]["code"], -32600),
        _ => panic!("id:null 请求应返回 -32600"),
    }
    assert!(matches!(
        parse_stdio_message(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        StdioAction::Skip
    ));
}

#[tokio::test]
async fn strict_jsonrpc_validation_and_exact_bounded_line_newline() {
    for bad in [
        br#"{"id":1,"method":"ping"}"#.as_slice(),
        br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":123}"#.as_slice(),
    ] {
        match parse_stdio_message(bad) {
            StdioAction::Reply(v) => assert_eq!(v["error"]["code"], -32600),
            _ => panic!("必须拒绝非法 JSON-RPC 2.0 报文"),
        }
    }
    let exact = format!("{}\n", "a".repeat(16));
    let line = read_bounded_utf8_line(exact.as_bytes(), 16)
        .await
        .expect("恰好等于上限加换行应通过");
    assert_eq!(line.len(), 17);
    let over = format!("{}\n", "a".repeat(17));
    assert!(matches!(
        read_bounded_utf8_line(over.as_bytes(), 16).await,
        Err(BoundedLineError::TooLarge)
    ));
}

#[tokio::test]
async fn read_bounded_line_excludes_cr_before_lf_for_crlf_limit() {
    let mut buf = Vec::new();
    // 1) 同块满额 CRLF 行：16 字节正文 + "\r\n" 应合法通过。
    let exact_crlf = format!("{}\r\n", "a".repeat(16));
    let mut r1 = tokio::io::BufReader::new(exact_crlf.as_bytes());
    assert_eq!(
        support::read_bounded_line(&mut r1, &mut buf, 16).await.ok(),
        Some(Some(false))
    );
    assert_eq!(buf, exact_crlf.as_bytes());

    // 2) 跨块切在 "\r" | "\n" 边界的满额 CRLF 行也应通过。
    let part1 = format!("{}\r", "b".repeat(16));
    let (mut writer, reader) = tokio::io::duplex(64);
    let task = tokio::spawn(async move {
        let mut r = tokio::io::BufReader::new(reader);
        let mut b = Vec::new();
        let res = support::read_bounded_line(&mut r, &mut b, 16).await.ok();
        (res, b)
    });
    let _ = writer.write_all(part1.as_bytes()).await;
    let _ = writer.flush().await;
    let _ = writer.write_all(b"\n").await;
    let _ = writer.flush().await;
    drop(writer);
    let (res, split_buf) = task.await.expect("join");
    assert_eq!(res, Some(Some(false)));
    assert_eq!(split_buf.len(), 18);

    // 3) 超出 1 字节的 CRLF 行必须标记 overflow。
    let over_crlf = format!("{}\r\n", "c".repeat(17));
    let mut r3 = tokio::io::BufReader::new(over_crlf.as_bytes());
    assert_eq!(
        support::read_bounded_line(&mut r3, &mut buf, 16).await.ok(),
        Some(Some(true))
    );

    // 4) 无 "\n" 直接 EOF 且长度为 max_bytes + 1（含末尾 "\r"）必须标记 overflow。
    let eof_over = "d".repeat(17);
    let mut r4 = tokio::io::BufReader::new(eof_over.as_bytes());
    assert_eq!(
        support::read_bounded_line(&mut r4, &mut buf, 16).await.ok(),
        Some(Some(true))
    );
    let eof_cr = format!("{}\r", "e".repeat(16));
    let mut r5 = tokio::io::BufReader::new(eof_cr.as_bytes());
    assert_eq!(
        support::read_bounded_line(&mut r5, &mut buf, 16).await.ok(),
        Some(Some(true))
    );
    let eof_exact = "f".repeat(16);
    let mut r6 = tokio::io::BufReader::new(eof_exact.as_bytes());
    assert_eq!(
        support::read_bounded_line(&mut r6, &mut buf, 16).await.ok(),
        Some(Some(false))
    );
}

#[tokio::test]
async fn quotas_return_error_frames_and_watchdog_reclaims_stuck_exec_permit()
-> Result<(), std::io::Error> {
    let (listener, addr) = bind().await?;
    let shutdown = Arc::new(Notify::new());
    let quota = Arc::new(LoopbackQuota::new(2, 1, 1));
    let (entered_tx, entered_rx) = oneshot::channel::<()>();
    let entered_tx = Arc::new(StdMutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_rx = Arc::new(StdMutex::new(Some(release_rx)));
    let handler = Arc::new(move |req: BridgeRequest| {
        let entered_tx = Arc::clone(&entered_tx);
        let release_rx = Arc::clone(&release_rx);
        async move {
            if req.tool == "hang" {
                if let Some(tx) = entered_tx.lock().ok().and_then(|mut g| g.take()) {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().ok().and_then(|mut g| g.take()) {
                    let _ = rx.await;
                }
            }
            BridgeResponse {
                ok: true,
                text: req.tool,
            }
        }
    });
    tokio::spawn(serve_loopback_rpc_with_quota(
        listener,
        arm_shutdown(&shutdown),
        Duration::from_millis(60),
        Duration::from_millis(120),
        Arc::clone(&quota),
        handler,
    ));

    // 1) tok-a 启动一个 hang 请求占满单会话配额（1），同会话并发调用必须收到明确错误帧。
    let hang_call = tokio::spawn(forward_tool_call(
        addr,
        "tok-a",
        "hang".into(),
        json!({}),
        WAIT,
        "测试",
    ));
    assert!(timeout(WAIT, entered_rx).await.is_ok_and(|r| r.is_ok()));

    let same_sess_err =
        forward_tool_call(addr, "tok-a", "fast".into(), json!({}), WAIT, "测试").await;
    assert!(
        !same_sess_err.ok && same_sess_err.text.contains("并发工具调用已达上限"),
        "{same_sess_err:?}"
    );

    // 2) 不同会话 tok-b 不受 tok-a 影响，仍可正常执行。
    let other_ok = forward_tool_call(addr, "tok-b", "fast".into(), json!({}), WAIT, "测试").await;
    assert!(other_ok.ok && other_ok.text == "fast", "{other_ok:?}");

    // 3) 占满未鉴权连接配额（1）后，新连接必须收到错误帧而非静默断连。
    let unauth_hold = quota.try_acquire_unauth();
    assert!(unauth_hold.is_some());
    let unauth_err = forward_tool_call(addr, "tok-b", "fast".into(), json!({}), WAIT, "测试").await;
    assert!(
        !unauth_err.ok && unauth_err.text.contains("待鉴权连接已达上限"),
        "{unauth_err:?}"
    );
    drop(unauth_hold);

    // 4) hang 调用超过 conn_timeout + exec_abort_grace 后会被强制中止并回收许可。
    let hang_resp = timeout(WAIT, hang_call)
        .await
        .map_err(|_| std::io::Error::other("hang call timeout"))?
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    assert!(!hang_resp.ok && hang_resp.text.contains("仍在 Hub 后台继续执行"));

    let deadline = tokio::time::Instant::now() + WAIT;
    while tokio::time::Instant::now() < deadline {
        if quota.try_acquire_session("tok-a").is_some() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        quota.try_acquire_session("tok-a").is_some(),
        "超时宽限过后必须回收单会话与全局并发许可"
    );
    drop(release_tx);
    shutdown.notify_waiters();
    Ok(())
}
