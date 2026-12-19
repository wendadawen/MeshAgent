use std::sync::Mutex as StdMutex;

use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;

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
