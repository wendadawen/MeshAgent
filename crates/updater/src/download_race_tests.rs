//! 多源并行测速竞速下载与低速熔断的确定性单元测试（纯本地回环 + 显式事件通道，零裸 sleep）。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use url::Url;

use super::{
    DownloadCandidate, LowSpeedPolicy, LowSpeedWatch, RaceConfig, RaceDownloadOpts,
    race_download_candidates, stream_download_candidates_verified,
};
use crate::download_part::{DownloadVerifier, ResumePoint, StreamPartSpec};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mesh-updater-race-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plain_client() -> Client {
    crate::http::build_client(None, None, None, "0.10.42").expect("构造本机测试客户端")
}

async fn drain_http_request(socket: &mut tokio::net::TcpStream) {
    let mut lines = BufReader::new(socket).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.is_empty() {
            break;
        }
    }
}

#[tokio::test]
async fn fast_source_beats_stalled_mirror_and_streams_without_redownload() {
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let total_len = payload.len();

    let slow_listener = TcpListener::bind("127.0.0.1:0").await.expect("慢源监听");
    let fast_listener = TcpListener::bind("127.0.0.1:0").await.expect("快源监听");
    let slow_addr = slow_listener.local_addr().expect("慢源地址");
    let fast_addr = fast_listener.local_addr().expect("快源地址");

    let slow_hits = Arc::new(AtomicUsize::new(0));
    let fast_hits = Arc::new(AtomicUsize::new(0));
    let slow_got_first = Arc::new(Notify::new());
    let slow_release = Arc::new(Notify::new());

    // 慢源：发完 128B 首包后永久卡住等待释放（模拟 8 KB/s 龟速镜像）。
    let slow_hits_c = Arc::clone(&slow_hits);
    let slow_got_first_c = Arc::clone(&slow_got_first);
    let slow_release_c = Arc::clone(&slow_release);
    let slow_head = payload[..128].to_vec();
    let slow_task = tokio::spawn(async move {
        let (mut sock, _) = slow_listener.accept().await.expect("慢源接连接");
        slow_hits_c.fetch_add(1, Ordering::SeqCst);
        drain_http_request(&mut sock).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\n\r\n");
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(&slow_head).await;
        let _ = sock.flush().await;
        slow_got_first_c.notify_one();
        slow_release_c.notified().await;
    });

    // 快源：在慢源已给出首包后再连发完整 64 KiB，验证并行竞速不会死锁在首顺位慢源上，
    // 且胜出后复用原 HTTP 连接直接续传（fast_hits == 1，绝不二次握手重下）。
    let fast_hits_c = Arc::clone(&fast_hits);
    let fast_wait = Arc::clone(&slow_got_first);
    let fast_body = payload.clone();
    let fast_task = tokio::spawn(async move {
        let (mut sock, _) = fast_listener.accept().await.expect("快源接连接");
        fast_hits_c.fetch_add(1, Ordering::SeqCst);
        drain_http_request(&mut sock).await;
        fast_wait.notified().await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\n\r\n");
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(&fast_body[..16 * 1024]).await;
        let _ = sock.flush().await;
        let _ = sock.write_all(&fast_body[16 * 1024..]).await;
        let _ = sock.flush().await;
    });

    let dir = TempDirGuard::new("fast-beats-slow");
    let final_path = dir.path().join("pkg.tar.gz");
    let part_path = dir.path().join("pkg.part");
    let candidates = vec![
        DownloadCandidate {
            url: Url::parse(&format!("http://{slow_addr}/pkg.tar.gz")).expect("慢源 URL"),
            client: plain_client(),
        },
        DownloadCandidate {
            url: Url::parse(&format!("http://{fast_addr}/pkg.tar.gz")).expect("快源 URL"),
            client: plain_client(),
        },
    ];
    let opts = RaceDownloadOpts {
        part: StreamPartSpec {
            expected_size: Some(total_len as u64),
            max_bytes: 1024 * 1024,
            max_duration: Duration::from_secs(10),
        },
        race: RaceConfig {
            win_bytes: 8 * 1024,
            window: Duration::from_secs(5),
            connect_wait: Duration::from_secs(5),
        },
        low_speed: LowSpeedPolicy::default(),
        idle_retry_delay: Duration::ZERO,
    };

    let mut progress = Vec::new();
    let out = stream_download_candidates_verified(
        candidates,
        &final_path,
        part_path,
        opts,
        DownloadVerifier::Sha256(&expected_sha),
        |pct| progress.push(pct),
    )
    .await
    .expect("快源应胜出并完整校验落盘");

    slow_release.notify_one();
    let _ = slow_task.await;
    let _ = fast_task.await;

    assert_eq!(out, final_path);
    assert_eq!(std::fs::read(&final_path).expect("读取结果"), payload);
    assert_eq!(
        fast_hits.load(Ordering::SeqCst),
        1,
        "胜出源必须直接续传原连接，禁止二次握手重下"
    );
    assert_eq!(slow_hits.load(Ordering::SeqCst), 1);
    assert_eq!(progress.first().copied(), Some(0));
    assert_eq!(progress.last().copied(), Some(100));
}

#[tokio::test]
async fn race_winner_corrupt_midstream_falls_back_to_ranked_backup() {
    let good_payload: Vec<u8> = (0..32 * 1024).map(|i| ((i * 7) % 251) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&good_payload));
    let total_len = good_payload.len();

    let broken_fast = TcpListener::bind("127.0.0.1:0").await.expect("坏快源");
    let backup = TcpListener::bind("127.0.0.1:0").await.expect("健康备用源");
    let broken_addr = broken_fast.local_addr().expect("地址1");
    let backup_addr = backup.local_addr().expect("地址2");

    // 源 0：先吐 12 KiB 赢得竞速，随后立刻断流（模拟半路断开/损坏）。
    let broken_prefix = good_payload[..12 * 1024].to_vec();
    let broken_task = tokio::spawn(async move {
        let (mut sock, _) = broken_fast.accept().await.expect("坏快源接连接");
        drain_http_request(&mut sock).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\n\r\n");
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(&broken_prefix).await;
        let _ = sock.flush().await;
        drop(sock);
    });

    // 源 1：第 1 次被竞速打开后保持挂起直至败者被取消关闭；第 2 次作为备用源被回落请求时返回完整正确包。
    let backup_body = good_payload.clone();
    let backup_task = tokio::spawn(async move {
        // 第 1 次连接（竞速期暂缓，等坏源胜出后客户端主动断开）
        let (mut s1, _) = backup.accept().await.expect("备用源首连");
        drain_http_request(&mut s1).await;
        let mut scratch = [0u8; 16];
        let _ = s1.read(&mut scratch).await;
        drop(s1);

        // 第 2 次连接（回落重试）
        let (mut s2, _) = backup.accept().await.expect("备用源回落连");
        drain_http_request(&mut s2).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\n\r\n");
        let _ = s2.write_all(head.as_bytes()).await;
        let _ = s2.write_all(&backup_body).await;
        let _ = s2.flush().await;
    });

    let dir = TempDirGuard::new("fallback");
    let final_path = dir.path().join("fallback.tar.gz");
    let part_path = dir.path().join("pkg.part");
    let candidates = vec![
        DownloadCandidate {
            url: Url::parse(&format!("http://{broken_addr}/pkg.tar.gz")).expect("URL1"),
            client: plain_client(),
        },
        DownloadCandidate {
            url: Url::parse(&format!("http://{backup_addr}/pkg.tar.gz")).expect("URL2"),
            client: plain_client(),
        },
    ];
    let opts = RaceDownloadOpts {
        part: StreamPartSpec {
            expected_size: Some(total_len as u64),
            max_bytes: 1024 * 1024,
            max_duration: Duration::from_secs(10),
        },
        race: RaceConfig {
            win_bytes: 8 * 1024,
            window: Duration::from_secs(5),
            connect_wait: Duration::from_secs(5),
        },
        low_speed: LowSpeedPolicy::default(),
        idle_retry_delay: Duration::ZERO,
    };

    let out = stream_download_candidates_verified(
        candidates,
        &final_path,
        part_path,
        opts,
        DownloadVerifier::Sha256(&expected_sha),
        |_| {},
    )
    .await
    .expect("胜出源半路断流后必须自动回落备用源成功");

    let _ = broken_task.await;
    let _ = backup_task.await;
    assert_eq!(out, final_path);
    assert_eq!(std::fs::read(&final_path).expect("读取结果"), good_payload);
}

#[tokio::test]
async fn race_window_picks_higher_throughput_when_none_hits_win_bytes() {
    let slow_listener = TcpListener::bind("127.0.0.1:0").await.expect("监听1");
    let mid_listener = TcpListener::bind("127.0.0.1:0").await.expect("监听2");
    let slow_addr = slow_listener.local_addr().expect("地址1");
    let mid_addr = mid_listener.local_addr().expect("地址2");

    let both_sent = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let release1 = Arc::clone(&release);
    let release2 = Arc::clone(&release);
    let sent_count = Arc::new(AtomicUsize::new(0));
    let sc1 = Arc::clone(&sent_count);
    let sc2 = Arc::clone(&sent_count);
    let notify1 = Arc::clone(&both_sent);
    let notify2 = Arc::clone(&both_sent);

    // 源 0 仅发 100B；源 1 发 4096B；两者均未达 win_bytes=64KiB，窗口到期应选源 1。
    let t1 = tokio::spawn(async move {
        let (mut sock, _) = slow_listener.accept().await.expect("接连接1");
        drain_http_request(&mut sock).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n")
            .await;
        let _ = sock.write_all(&[b'a'; 100]).await;
        let _ = sock.flush().await;
        if sc1.fetch_add(1, Ordering::SeqCst) == 1 {
            notify1.notify_one();
        }
        release1.notified().await;
    });
    let t2 = tokio::spawn(async move {
        let (mut sock, _) = mid_listener.accept().await.expect("接连接2");
        drain_http_request(&mut sock).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n")
            .await;
        let _ = sock.write_all(&[b'b'; 4096]).await;
        let _ = sock.flush().await;
        if sc2.fetch_add(1, Ordering::SeqCst) == 1 {
            notify2.notify_one();
        }
        release2.notified().await;
    });

    let candidates = vec![
        DownloadCandidate {
            url: Url::parse(&format!("http://{slow_addr}/pkg.tar.gz")).expect("URL1"),
            client: plain_client(),
        },
        DownloadCandidate {
            url: Url::parse(&format!("http://{mid_addr}/pkg.tar.gz")).expect("URL2"),
            client: plain_client(),
        },
    ];
    let spec = StreamPartSpec {
        expected_size: Some(100_000),
        max_bytes: 1024 * 1024,
        max_duration: Duration::from_secs(10),
    };
    let cfg = RaceConfig {
        win_bytes: 64 * 1024,
        window: Duration::from_millis(80),
        connect_wait: Duration::from_secs(5),
    };
    let res = race_download_candidates(&candidates, spec, ResumePoint::default(), cfg)
        .await
        .expect("窗口到期应选出更高字节数源");
    release.notify_waiters();
    let _ = t1.await;
    let _ = t2.await;

    assert_eq!(res.idx, 1, "窗口到期必须选择接收字节更多的源 1");
    assert_eq!(res.buffered.len(), 4096);
}

#[test]
fn low_speed_watch_aborts_trickle_after_grace_and_allows_fast_stream() {
    let policy = LowSpeedPolicy {
        grace: Duration::from_secs(6),
        window: Duration::from_secs(10),
        min_bps: 64 * 1024,
    };
    let mut watch = LowSpeedWatch::new(policy);
    let t0 = watch.started_at;

    // 宽限期内即使速率很低也不误触发。
    assert!(watch.record_at(1024, t0 + Duration::from_secs(5)).is_ok());

    // 进入统计窗后达到 100 KiB/s，持续通过并重置窗口。
    assert!(watch.record_at(1024, t0 + Duration::from_secs(7)).is_ok());
    assert!(
        watch
            .record_at(1024 * 1024, t0 + Duration::from_secs(17))
            .is_ok()
    );

    // 下一窗口跌至 8 KiB/s，期满立即触发低速熔断。
    let err = watch
        .record_at(80 * 1024, t0 + Duration::from_secs(27))
        .expect_err("持续低速必须触发熔断切源");
    assert!(err.contains("下载速率持续过低"));
}

#[tokio::test]
async fn all_candidates_fail_returns_error_promptly_and_cleans_parts() {
    let l1 = TcpListener::bind("127.0.0.1:0").await.expect("监听1");
    let l2 = TcpListener::bind("127.0.0.1:0").await.expect("监听2");
    let a1 = l1.local_addr().expect("地址1");
    let a2 = l2.local_addr().expect("地址2");

    let t1 = tokio::spawn(async move {
        let (mut s, _) = l1.accept().await.expect("接连接1");
        drain_http_request(&mut s).await;
        let _ = s
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .await;
    });
    let t2 = tokio::spawn(async move {
        let (mut s, _) = l2.accept().await.expect("接连接2");
        drain_http_request(&mut s).await;
        let _ = s
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await;
    });

    let dir = TempDirGuard::new("all-fail");
    let final_path = dir.path().join("fail.tar.gz");
    let part_path = dir.path().join("fail.part");
    let candidates = vec![
        DownloadCandidate {
            url: Url::parse(&format!("http://{a1}/pkg.tar.gz")).expect("URL1"),
            client: plain_client(),
        },
        DownloadCandidate {
            url: Url::parse(&format!("http://{a2}/pkg.tar.gz")).expect("URL2"),
            client: plain_client(),
        },
    ];
    let opts = RaceDownloadOpts {
        part: StreamPartSpec {
            expected_size: Some(128),
            max_bytes: 1024 * 1024,
            max_duration: Duration::from_secs(5),
        },
        race: RaceConfig {
            win_bytes: 4096,
            window: Duration::from_secs(2),
            connect_wait: Duration::from_secs(5),
        },
        low_speed: LowSpeedPolicy::default(),
        idle_retry_delay: Duration::ZERO,
    };
    let err = stream_download_candidates_verified(
        candidates,
        &final_path,
        part_path,
        opts,
        DownloadVerifier::Sha256(&"0".repeat(64)),
        |_| {},
    )
    .await
    .expect_err("全部源失败必须报错");
    let _ = t1.await;
    let _ = t2.await;
    assert!(err.contains("HTTP 404") || err.contains("HTTP 503"));
    assert!(!final_path.exists());
    assert!(
        std::fs::read_dir(dir.path())
            .expect("目录")
            .next()
            .is_none(),
        "失败后不得残留任何 .part 文件"
    );
}

/// 单次连接的响应：状态行与附加头、正文；正文短于 `Content-Length` 时即模拟中途断流。
type Scripted = (String, Vec<u8>);

/// 按「第几次连接 + 请求的续传起点」生成响应的回环源，并记录每次请求的续传起点。
async fn scripted_source(
    script: impl Fn(usize, u64) -> Scripted + Send + 'static,
) -> (DownloadCandidate, Arc<std::sync::Mutex<Vec<u64>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let offsets = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&offsets);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut offset = 0;
            let mut lines = BufReader::new(&mut sock).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.is_empty() {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(range) = lower.strip_prefix("range: bytes=") {
                    offset = range.trim_end_matches('-').parse().expect("续传起点");
                }
            }
            let nth = {
                let mut all = seen.lock().expect("记录续传起点");
                all.push(offset);
                all.len() - 1
            };
            let (head, body) = script(nth, offset);
            let _ = sock
                .write_all(format!("HTTP/1.1 {head}\r\n\r\n").as_bytes())
                .await;
            let _ = sock.write_all(&body).await;
            let _ = sock.flush().await;
        }
    });
    let cand = DownloadCandidate {
        url: Url::parse(&format!("http://{addr}/pkg")).expect("URL"),
        client: plain_client(),
    };
    (cand, offsets)
}

fn partial_head(offset: u64, total: usize) -> String {
    let len = total as u64 - offset;
    format!(
        "206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes {offset}-{}/{total}",
        total - 1
    )
}

async fn run_scripted(
    candidates: Vec<DownloadCandidate>,
    payload: &[u8],
    dir: &TempDirGuard,
) -> (Result<PathBuf, String>, Vec<u64>) {
    let opts = RaceDownloadOpts {
        part: StreamPartSpec {
            expected_size: Some(payload.len() as u64),
            max_bytes: 1024 * 1024,
            max_duration: Duration::from_secs(20),
        },
        race: RaceConfig {
            win_bytes: 4 * 1024,
            window: Duration::from_secs(5),
            connect_wait: Duration::from_secs(5),
        },
        low_speed: LowSpeedPolicy::default(),
        idle_retry_delay: Duration::ZERO,
    };
    let mut progress = Vec::new();
    let out = stream_download_candidates_verified(
        candidates,
        &dir.path().join("pkg"),
        dir.path().join("pkg.part"),
        opts,
        DownloadVerifier::Sha256(&hex::encode(Sha256::digest(payload))),
        |pct| progress.push(pct),
    )
    .await;
    (out, progress)
}

#[tokio::test]
async fn interrupted_download_resumes_from_offset_without_progress_rollback() {
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 249) as u8).collect();
    let total = payload.len();
    let body = payload.clone();
    // 首次发 70% 后断流；第 2 次只返回 503（模拟切网期间不可用）；之后按续传起点补齐。
    let (source, offsets) = scripted_source(move |nth, offset| match nth {
        0 => (
            format!("200 OK\r\nContent-Length: {total}"),
            body[..total * 7 / 10].to_vec(),
        ),
        1 => (
            "503 Service Unavailable\r\nContent-Length: 0".into(),
            Vec::new(),
        ),
        _ => (
            partial_head(offset, total),
            body[usize::try_from(offset).expect("起点")..].to_vec(),
        ),
    })
    .await;
    let dir = TempDirGuard::new("resume");
    let (out, progress) = run_scripted(vec![source], &payload, &dir).await;
    assert_eq!(
        std::fs::read(out.expect("应续传成功")).expect("读取"),
        payload
    );
    let offsets = offsets.lock().expect("读取记录").clone();
    assert_eq!(offsets.len(), 3);
    assert!(
        offsets[1] > 0 && offsets[1] == offsets[2],
        "中断后必须从已下位置续传: {offsets:?}"
    );
    assert!(
        progress.windows(2).all(|w| w[0] < w[1]),
        "进度不得回退: {progress:?}"
    );
    assert_eq!(progress.last(), Some(&100));
}

#[tokio::test]
async fn resume_skips_prefix_when_source_ignores_range() {
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 241) as u8).collect();
    let total = payload.len();
    let body = payload.clone();
    let (source, offsets) = scripted_source(move |nth, _| {
        let end = if nth == 0 { total / 2 } else { total };
        (
            format!("200 OK\r\nContent-Length: {total}"),
            body[..end].to_vec(),
        )
    })
    .await;
    let dir = TempDirGuard::new("ignore-range");
    let (out, progress) = run_scripted(vec![source], &payload, &dir).await;
    assert_eq!(std::fs::read(out.expect("应成功")).expect("读取"), payload);
    assert_eq!(offsets.lock().expect("读取记录").len(), 2);
    assert!(progress.windows(2).all(|w| w[0] < w[1]), "{progress:?}");
}

#[tokio::test]
async fn corrupt_source_is_dropped_and_part_restarts_from_zero() {
    let payload: Vec<u8> = (0..32 * 1024).map(|i| (i % 239) as u8).collect();
    let total = payload.len();
    let head = format!("200 OK\r\nContent-Length: {total}");
    let bad_head = head.clone();
    let (bad, bad_offsets) =
        scripted_source(move |_, _| (bad_head.clone(), vec![b'x'; total])).await;
    let body = payload.clone();
    // 好源首次只给响应头即断开，确保坏源先胜出；校验失败后必须改从好源零起点重下。
    let (good, good_offsets) = scripted_source(move |nth, _| {
        let sent = if nth == 0 { Vec::new() } else { body.clone() };
        (head.clone(), sent)
    })
    .await;
    let dir = TempDirGuard::new("corrupt");
    let (out, _) = run_scripted(vec![bad, good], &payload, &dir).await;
    assert_eq!(
        std::fs::read(out.expect("应换源成功")).expect("读取"),
        payload
    );
    assert_eq!(bad_offsets.lock().expect("读取记录").len(), 1);
    assert_eq!(*good_offsets.lock().expect("读取记录"), vec![0, 0]);
    assert!(!dir.path().join("pkg.part").exists());
}
