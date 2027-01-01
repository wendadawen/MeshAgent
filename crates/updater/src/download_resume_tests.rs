use super::*;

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
    let (out, progress) = run_scripted(vec![bad, good], &payload, &dir).await;
    assert_eq!(
        std::fs::read(out.expect("应换源成功")).expect("读取"),
        payload
    );
    assert!(progress.windows(2).all(|w| w[0] < w[1] || w == [99, 0]));
    assert!(progress.ends_with(&[99, 0, 100]), "{progress:?}");
    assert_eq!(bad_offsets.lock().expect("读取记录").len(), 1);
    assert_eq!(*good_offsets.lock().expect("读取记录"), vec![0, 0]);
    assert!(!dir.path().join("pkg.part").exists());
}

fn test_opts() -> RaceDownloadOpts {
    let mut opts = RaceDownloadOpts::new(StreamPartSpec {
        expected_size: None,
        max_bytes: 1024 * 1024,
        max_duration: Duration::from_secs(10),
    });
    opts.race.win_bytes = 4096;
    opts.idle_retry_delay = Duration::ZERO;
    opts
}

#[tokio::test]
async fn partial_range_must_describe_actual_segment() {
    for range in ["8192-8191/32768", "8192-99999/32768", "8192-20000/32768"] {
        let (source, _) = scripted_source(move |_, _| {
            (
                format!(
                    "206 Partial Content\r\nContent-Length: 24576\r\nContent-Range: bytes {range}"
                ),
                vec![1; 24576],
            )
        })
        .await;
        let opts = test_opts();
        assert!(
            race_download_candidates(
                &[source],
                opts.part,
                ResumePoint {
                    offset: 8192,
                    total: None
                },
                opts.race
            )
            .await
            .is_err(),
            "{range}"
        );
    }
}

#[tokio::test]
async fn ignores_range_hands_off_before_reading_prefix() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        drain_http_request(&mut sock).await;
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 32768\r\n\r\n")
            .await
            .unwrap();
        sock.write_all(&[1; 4096]).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
    });
    let mut opts = test_opts();
    opts.race.connect_wait = Duration::from_secs(1);
    let source = DownloadCandidate {
        url: Url::parse(&format!("http://{addr}/pkg")).unwrap(),
        client: plain_client(),
    };
    let winner = race_download_candidates(
        &[source],
        opts.part,
        ResumePoint {
            offset: 8192,
            total: Some(32768),
        },
        opts.race,
    )
    .await
    .unwrap();
    assert_eq!(winner.buffered.len(), 4096);
    tx.send(()).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn fresh_response_can_replace_incorrect_estimate() {
    let (source, _) = scripted_source(|n, _| {
        if n == 0 {
            ("200 OK\r\nContent-Length: 99999".into(), vec![1; 8192])
        } else {
            ("200 OK\r\nContent-Length: 32768".into(), vec![1; 32768])
        }
    })
    .await;
    let dir = TempDirGuard::new("estimate");
    let out = stream_download_candidates_verified(
        vec![source],
        &dir.path().join("pkg"),
        dir.path().join("pkg.part"),
        test_opts(),
        DownloadVerifier::Sha256(&hex::encode(Sha256::digest([1; 32768]))),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(out).unwrap(), vec![1; 32768]);
}

#[tokio::test]
async fn deadline_and_completed_slow_tail() {
    for expired in [false, true] {
        let (source, offsets) =
            scripted_source(|_, _| ("200 OK\r\nContent-Length: 32768".into(), vec![1; 32768]))
                .await;
        let mut opts = test_opts();
        if expired {
            opts.part.max_duration = Duration::ZERO;
            opts.race.win_bytes = 65536;
        } else {
            opts.race.win_bytes = 20000;
            opts.low_speed = LowSpeedPolicy {
                grace: Duration::ZERO,
                window: Duration::ZERO,
                min_bps: u64::MAX,
            };
        }
        let dir = TempDirGuard::new("deadline");
        let out = stream_download_candidates_verified(
            vec![source.clone(), source],
            &dir.path().join("pkg"),
            dir.path().join("pkg.part"),
            opts,
            DownloadVerifier::Sha256(&hex::encode(Sha256::digest([1; 32768]))),
            |_| {},
        )
        .await;
        if expired {
            assert!(out.unwrap_err().contains("耗时"));
        } else {
            out.unwrap();
            assert!(!offsets.lock().unwrap().contains(&32768));
        }
    }
}

#[test]
fn cancellation_during_open_and_path_collision_leave_no_owned_part() {
    let dir = TempDirGuard::new("open");
    let part = dir.path().join("pkg.part");
    let dest = dir.path().join("pkg");
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (tx, rx) = std::sync::mpsc::channel();
        let blocked =
            tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let start = || {
            stream_download_candidates_verified(
                vec![],
                &dest,
                part.clone(),
                test_opts(),
                DownloadVerifier::Sha256(""),
                |_| {},
            )
        };
        {
            let fut = start();
            tokio::pin!(fut);
            assert!(futures_util::poll!(&mut fut).is_pending());
        }
        tx.send(()).unwrap();
        blocked.await.unwrap();
        tokio::task::spawn_blocking(|| {}).await.unwrap();
        assert!(!part.exists());
        std::fs::write(&part, b"other").unwrap();
        assert!(start().await.is_err());
        assert_eq!(std::fs::read(&part).unwrap(), b"other");
    });
}
