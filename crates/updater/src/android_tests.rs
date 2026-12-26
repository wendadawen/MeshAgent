use super::*;

#[tokio::test]
async fn cleanup_compares_apks_without_build_metadata() {
    let dir = std::env::temp_dir().join(format!("mesh-updater-stale-{}", std::process::id()));
    let same = dir.join("MeshAgent-1.2.3+build.2.apk");
    let newer = dir.join("MeshAgent-1.2.4-rc.1+build.1.apk");
    let part = dir.join("MeshAgent-1.2.4.apk.part");
    let other_pid_part = dir.join("MeshAgent-1.2.4.0.1.apk.part");
    let fresh_other_pid_part = dir.join("MeshAgent-1.2.4.999999.1.apk.part");
    let active_part = dir.join(format!("MeshAgent-1.2.4.{}.1.apk.part", std::process::id()));
    let unrelated = dir.join("keep-me.txt");
    let unrelated_part = dir.join("backup.part");
    let other_apk_part = dir.join("OtherApp-1.2.4.apk.part");
    tokio::fs::create_dir(&dir).await.expect("创建测试目录");
    tokio::fs::write(&same, b"same")
        .await
        .expect("写入同版本安装包");
    tokio::fs::write(&newer, b"newer")
        .await
        .expect("写入新版本安装包");
    tokio::fs::write(&part, b"part")
        .await
        .expect("写入旧格式临时分片");
    tokio::fs::write(&other_pid_part, b"other")
        .await
        .expect("写入他进程超期临时分片");
    tokio::fs::write(&fresh_other_pid_part, b"in-flight")
        .await
        .expect("写入他进程在途临时分片");
    let old_mtime = SystemTime::now()
        .checked_sub(STALE_TMP_MAX_AGE + Duration::from_secs(60))
        .expect("构造超期时间戳");
    for stale_path in [&part, &other_pid_part] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(stale_path)
            .expect("打开超期分片")
            .set_modified(old_mtime)
            .expect("回拨超期时间戳");
    }
    tokio::fs::write(&active_part, b"active")
        .await
        .expect("写入本进程在途分片");
    tokio::fs::write(&unrelated, b"note")
        .await
        .expect("写入无关文件");
    tokio::fs::write(&unrelated_part, b"keep")
        .await
        .expect("写入无关 .part 文件");
    tokio::fs::write(&other_apk_part, b"keep")
        .await
        .expect("写入非 MeshAgent 前缀 .apk.part 文件");
    cleanup_stale_apks(&dir, "1.2.3+build.1").await;
    assert!(!same.exists(), "仅构建号更高的同版本安装包应清理");
    assert!(!part.exists(), "旧格式超期未完成 .part 文件应清理");
    assert!(
        !other_pid_part.exists(),
        "其他进程超期残留 .part 文件应清理"
    );
    assert!(
        fresh_other_pid_part.exists(),
        "其他进程宽限期内的在途 .apk.part 不得被并发误删"
    );
    assert!(
        active_part.exists(),
        "本进程唯一命名在途 .part 不得被并发互删"
    );
    assert!(newer.exists(), "更高版本的预发布包应保留");
    assert!(unrelated.exists(), "非安装包无关文件不应被清理");
    assert!(unrelated_part.exists(), "非 MeshAgent 前缀 .part 不得误删");
    assert!(
        other_apk_part.exists(),
        "非 MeshAgent 前缀 .apk.part 不得误删"
    );
    tokio::fs::remove_dir_all(dir).await.expect("清理测试目录");
}

#[test]
fn mirror_client_fast_fails_redirect_to_github_host() {
    let same_mirror = Url::parse("https://mirror.example.com/asset.apk").unwrap();
    let mirror_alt_port = Url::parse("https://mirror.example.com:8443/asset.apk").unwrap();
    let mirror_user = Url::parse("https://u:p@mirror.example.com/asset.apk").unwrap();
    let gh = Url::parse("https://objects.githubusercontent.com/asset.apk").unwrap();
    let gh_alt_port = Url::parse("https://objects.githubusercontent.com:8443/asset.apk").unwrap();
    let gh_user = Url::parse("https://user@objects.githubusercontent.com/asset.apk").unwrap();
    let gh_pass = Url::parse("https://:pass@objects.githubusercontent.com/asset.apk").unwrap();
    let evil = Url::parse("https://evil.example/asset.apk").unwrap();
    let insecure = Url::parse("http://mirror.example.com/asset.apk").unwrap();

    let default_mirror = Some(("mirror.example.com", Some(443)));
    let custom_port_mirror = Some(("mirror.example.com", Some(8443)));
    assert!(decide_redirect(default_mirror, &same_mirror, 0).is_ok());
    assert!(decide_redirect(default_mirror, &mirror_alt_port, 0).is_err());
    assert!(decide_redirect(custom_port_mirror, &mirror_alt_port, 0).is_ok());
    assert!(decide_redirect(custom_port_mirror, &same_mirror, 0).is_err());
    assert!(decide_redirect(default_mirror, &mirror_user, 0).is_err());
    assert!(decide_redirect(default_mirror, &gh, 0).is_err());
    assert!(decide_redirect(default_mirror, &evil, 0).is_err());
    assert!(decide_redirect(default_mirror, &insecure, 0).is_err());

    assert!(decide_redirect(None, &gh, 0).is_ok());
    assert!(decide_redirect(None, &gh_alt_port, 0).is_err());
    assert!(decide_redirect(None, &gh_user, 0).is_err());
    assert!(decide_redirect(None, &gh_pass, 0).is_err());
    assert!(decide_redirect(None, &evil, 0).is_err());
    assert!(decide_redirect(None, &gh, MAX_REDIRECTS).is_err());
}

#[tokio::test]
async fn download_emits_100_percent_after_persist_when_size_unknown() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-pct100-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("监听地址");
    let release = VerifiedAndroidRelease {
        version: "1.2.5".into(),
        url: Url::parse(&format!("http://{addr}/1.2.5.apk")).expect("测试地址"),
        sha256: hex::encode(Sha256::digest(b"apk")),
        size: 0,
        notes: None,
        winning_prefix: None,
    };
    let serve = async {
        let (mut socket, _) = listener.accept().await.expect("本地下载请求");
        let mut lines = BufReader::new(&mut socket).lines();
        while let Some(line) = lines.next_line().await.expect("读取请求") {
            if line.is_empty() {
                break;
            }
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\napk\r\n0\r\n\r\n",
            )
            .await
            .expect("返回分块安装包");
    };
    let cfg = UpdaterConfig::default();
    let mut progress = Vec::new();
    let download =
        download_verified_apk_inner(&release, "1.2.3", &cfg, &dir, |pct| progress.push(pct));
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, download)
    })
    .await
    .expect("本机下载超时");
    let apk_path = result.unwrap();
    assert_eq!(progress, [0, 100]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&apk_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "落盘 APK 必须为 0o600 私有权限，实际 {mode:o}");
    }
    #[cfg(not(unix))]
    let _ = apk_path;
    tokio::fs::remove_dir_all(dir).await.expect("清理测试目录");
}

#[tokio::test]
async fn failed_rename_removes_verified_part_and_never_emits_100() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    let dir = std::env::temp_dir().join(format!("mesh-updater-rename-{}", std::process::id()));
    let target = dir.join("MeshAgent-1.2.4.apk");
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir).await.expect("创建测试目录");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("监听地址");
    let release = VerifiedAndroidRelease {
        version: "1.2.4".into(),
        url: Url::parse(&format!("http://{addr}/1.2.4.apk")).expect("测试地址"),
        sha256: hex::encode(Sha256::digest(b"apk")),
        size: 3,
        notes: None,
        winning_prefix: None,
    };
    let serve = async {
        let (mut socket, _) = listener.accept().await.expect("本地下载请求");
        let mut lines = BufReader::new(&mut socket).lines();
        while let Some(line) = lines.next_line().await.expect("读取请求") {
            if line.is_empty() {
                break;
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\napk")
            .await
            .expect("返回安装包");
    };
    let cfg = UpdaterConfig::default();
    let mut progress = Vec::new();
    let target_for_race = target.clone();
    let download = download_verified_apk_inner(&release, "1.2.3", &cfg, &dir, |pct| {
        progress.push(pct);
        // 在下载完成、rename 之前于最终路径创建目录，稳定模拟并发落盘冲突而不依赖当前用户权限。
        if pct == 99 {
            std::fs::create_dir_all(&target_for_race).expect("占用目标路径");
        }
    });
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, download)
    })
    .await
    .expect("本机下载超时");
    assert!(result.expect_err("应落盘失败").contains("落盘安装包失败"));
    assert!(
        !progress.contains(&100),
        "落盘失败前绝不能提前上报 100% 完成进度: {progress:?}"
    );
    assert_eq!(progress, [0, 99]);
    assert!(target.is_dir(), "不能误删原目标");
    let mut entries = tokio::fs::read_dir(&dir).await.expect("列出目录");
    while let Some(entry) = entries.next_entry().await.expect("读取项") {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.ends_with(".part"), "不能残留临时安装包: {name}");
    }
    tokio::fs::remove_dir_all(dir).await.expect("清理测试目录");
}

#[tokio::test]
async fn apk_download_future_reuses_verified_cache_with_bounded_size() {
    let data = vec![0x5a; 128 * 1024 + 1];
    let release = VerifiedAndroidRelease {
        version: "1.1.0".into(),
        // 缓存命中时直接返回本地校验通过的文件；合法官方 URL 用于验证公开入口与 Future 体积上限。
        url: Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v1.1.0/MeshAgent-1.1.0.apk",
        )
        .unwrap(),
        sha256: hex::encode(Sha256::digest(&data)),
        size: data.len() as u64,
        notes: None,
        winning_prefix: None,
    };
    let dest_dir = std::env::temp_dir().join(format!("mesh-updater-cache-{}", std::process::id()));
    let path = dest_dir.join("MeshAgent-1.1.0.apk");
    let cfg = UpdaterConfig::default();
    let mut progress = Vec::new();
    let download =
        download_verified_apk(&release, "1.0.0", &cfg, &dest_dir, |pct| progress.push(pct));
    let size = std::mem::size_of_val(&download);
    // 限制传递到 Android IPC 命令的 Future 体积，避免大缓冲区随异步状态机一起复制到线程栈。
    assert!(size <= 16 * 1024, "APK 下载 Future 过大：{size} 字节");

    tokio::fs::create_dir(&dest_dir).await.unwrap();
    tokio::fs::write(&path, &data).await.unwrap();
    let reused = download.await;
    let wrong_hash = crate::verify::verify_existing_file_sha256(&path, &"0".repeat(64)).await;
    tokio::fs::remove_dir_all(&dest_dir).await.unwrap();

    assert_eq!(reused.unwrap(), path);
    assert_eq!(progress, [100]);
    assert!(!wrong_hash);
}

#[test]
fn shared_rustls_config_is_cached_across_calls() {
    let first = shared_rustls_config().expect("首次构造共享 TLS 配置");
    let second = shared_rustls_config().expect("复用共享 TLS 配置");
    assert!(
        Arc::ptr_eq(first.crypto_provider(), second.crypto_provider()),
        "共享 ClientConfig 必须经 OnceLock 缓存复用而非每次重建"
    );
}

#[tokio::test]
async fn rejects_size_mismatch_204_empty_body_and_trims_sha256_cache() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-guards-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    tokio::fs::create_dir_all(&dir).await.unwrap();

    // 1. 0 字节文件即使哈希等于空串 SHA-256 也必须被拒绝。
    let empty_path = dir.join("empty.apk");
    let empty_sha = hex::encode(Sha256::digest(b""));
    tokio::fs::write(&empty_path, b"").await.unwrap();
    assert!(!crate::verify::verify_existing_file_sha256(&empty_path, &empty_sha).await);

    // 2. sha256 带尾部换行/空白及版本带前导 v 时仍应命中本地合法缓存，不得驱逐重下。
    let cached_data = b"valid-apk-payload";
    let cached_sha = hex::encode(Sha256::digest(cached_data));
    let cached_path = dir.join("MeshAgent-2.0.0.apk");
    tokio::fs::write(&cached_path, cached_data).await.unwrap();
    let cached_release = VerifiedAndroidRelease {
        version: "v2.0.0".into(),
        url: Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v2.0.0/MeshAgent-2.0.0.apk",
        )
        .unwrap(),
        sha256: format!("  {cached_sha}\n"),
        size: cached_data.len() as u64,
        notes: None,
        winning_prefix: None,
    };
    let mut cache_progress = Vec::new();
    let reused = download_verified_apk(
        &cached_release,
        "1.0.0",
        &UpdaterConfig::default(),
        &dir,
        |pct| cache_progress.push(pct),
    )
    .await
    .unwrap();
    assert_eq!(reused, cached_path);
    assert_eq!(cache_progress, [100]);

    // 3. Content-Length 与签名清单 size 不匹配（16B 错误页 vs 50MB）必须快速拒绝且不得上报 99%。
    async fn serve_once(response: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut lines = BufReader::new(&mut socket).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.is_empty() {
                        break;
                    }
                }
                let _ = socket.write_all(response).await;
            }
        });
        addr
    }
    use std::net::SocketAddr;

    let err_page_addr =
        serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n<html>err</html>").await;
    let mismatch_release = VerifiedAndroidRelease {
        version: "2.0.1".into(),
        url: Url::parse(&format!("http://{err_page_addr}/2.0.1.apk")).unwrap(),
        sha256: hex::encode(Sha256::digest(b"expected")),
        size: 50_000_000,
        notes: None,
        winning_prefix: None,
    };
    let mut mismatch_progress = Vec::new();
    let mismatch_err = download_verified_apk_inner(
        &mismatch_release,
        "1.0.0",
        &UpdaterConfig::default(),
        &dir,
        |pct| mismatch_progress.push(pct),
    )
    .await
    .unwrap_err();
    assert!(mismatch_err.contains("不匹配"));
    assert!(!mismatch_progress.contains(&99));

    // 4. HTTP 204 No Content 与 chunked 0 字节响应体都必须被拒绝。
    let no_content_addr = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n").await;
    let no_content_release = VerifiedAndroidRelease {
        version: "2.0.2".into(),
        url: Url::parse(&format!("http://{no_content_addr}/2.0.2.apk")).unwrap(),
        sha256: empty_sha.clone(),
        size: 0,
        notes: None,
        winning_prefix: None,
    };
    assert!(
        download_verified_apk_inner(
            &no_content_release,
            "1.0.0",
            &UpdaterConfig::default(),
            &dir,
            |_| {},
        )
        .await
        .unwrap_err()
        .contains("204")
    );

    let empty_chunked_addr =
        serve_once(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").await;
    let empty_chunked_release = VerifiedAndroidRelease {
        version: "2.0.3".into(),
        url: Url::parse(&format!("http://{empty_chunked_addr}/2.0.3.apk")).unwrap(),
        sha256: empty_sha,
        size: 0,
        notes: None,
        winning_prefix: None,
    };
    assert!(
        download_verified_apk_inner(
            &empty_chunked_release,
            "1.0.0",
            &UpdaterConfig::default(),
            &dir,
            |_| {},
        )
        .await
        .unwrap_err()
        .contains("为空")
    );

    // 5. NO_PROXY 必须生效：死代理下命中 127.0.0.1 时直连本地回环服务应成功。
    let ok_addr = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let dead_proxy = Url::parse("http://127.0.0.1:1").unwrap();
    let bypassed_client =
        build_client_with_no_proxy(None, Some(&dead_proxy), Some("127.0.0.1"), None, "1.0.0")
            .unwrap();
    let ok_url = Url::parse(&format!("http://{ok_addr}/ok")).unwrap();
    let body = fetch_bounded(&bypassed_client, &ok_url, 64).await.unwrap();
    assert_eq!(body, b"ok");

    tokio::fs::remove_dir_all(&dir).await.unwrap();
}

#[tokio::test]
async fn public_download_rejects_traversal_downgrade_bad_url_and_links() {
    let base = std::env::temp_dir().join(format!(
        "mesh-updater-security-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let dest = base.join("dest");
    tokio::fs::create_dir_all(&dest).await.unwrap();
    let payload = b"outside-target-apk";
    let sha = hex::encode(Sha256::digest(payload));
    let valid_url = Url::parse(
        "https://github.com/wendadawen/MeshAgent/releases/download/v2.0.0/MeshAgent.apk",
    )
    .unwrap();
    let cfg = UpdaterConfig::default();

    // V50-188 & V50-661：路径穿越与超长构建号版本号必须在落盘前被拒绝。
    let long_ver = format!("2.0.0+{}", "a".repeat(200));
    for bad_ver in ["1/../../escaped", "../2.0.0", "01.2.3", long_ver.as_str()] {
        let rel = VerifiedAndroidRelease {
            version: bad_ver.into(),
            url: valid_url.clone(),
            sha256: sha.clone(),
            size: payload.len() as u64,
            notes: None,
            winning_prefix: None,
        };
        assert!(
            download_verified_apk(&rel, "1.0.0", &cfg, &dest, |_| {})
                .await
                .is_err(),
            "必须拒绝非法版本号: {bad_ver}"
        );
    }
    assert!(!base.join("escaped.apk").exists());

    // V50-194：拒绝降级与同版本下载。
    for ver in ["0.5.0", "1.0.0", "1.0.0+build.9"] {
        let rel = VerifiedAndroidRelease {
            version: ver.into(),
            url: valid_url.clone(),
            sha256: sha.clone(),
            size: payload.len() as u64,
            notes: None,
            winning_prefix: None,
        };
        assert!(
            download_verified_apk(&rel, "1.0.0", &cfg, &dest, |_| {})
                .await
                .is_err(),
            "必须拒绝非升级版本: {ver}"
        );
    }

    // V50-658：拒绝明文 HTTP、userinfo@、非官方域、非默认端口与 file:// 地址。
    for bad_url in [
        "http://user:pass@127.0.0.1/MeshAgent.apk",
        "http://github.com/wendadawen/MeshAgent/releases/download/v2.0.0/MeshAgent.apk",
        "https://user:pass@github.com/wendadawen/MeshAgent/releases/download/v2.0.0/MeshAgent.apk",
        "https://github.com:8443/wendadawen/MeshAgent/releases/download/v2.0.0/MeshAgent.apk",
        "https://evil.example/wendadawen/MeshAgent/releases/download/v2.0.0/MeshAgent.apk",
        "file:///tmp/MeshAgent.apk",
    ] {
        let rel = VerifiedAndroidRelease {
            version: "2.0.0".into(),
            url: Url::parse(bad_url).unwrap(),
            sha256: sha.clone(),
            size: payload.len() as u64,
            notes: None,
            winning_prefix: None,
        };
        assert!(
            download_verified_apk(&rel, "1.0.0", &cfg, &dest, |_| {})
                .await
                .is_err(),
            "必须拒绝不安全下载地址: {bad_url}"
        );
    }

    // V50-656：缓存命中路径必须拒绝软链与硬链。
    #[cfg(unix)]
    {
        let outside = base.join("outside.apk");
        tokio::fs::write(&outside, payload).await.unwrap();
        let cached = dest.join("MeshAgent-2.0.0.apk");
        std::os::unix::fs::symlink(&outside, &cached).unwrap();
        let rel = VerifiedAndroidRelease {
            version: "2.0.0".into(),
            url: valid_url.clone(),
            sha256: sha.clone(),
            size: payload.len() as u64,
            notes: None,
            winning_prefix: None,
        };
        assert!(
            download_verified_apk(&rel, "1.0.0", &cfg, &dest, |_| {})
                .await
                .is_err(),
            "必须拒绝软链缓存 APK"
        );
        assert!(
            !crate::verify::verify_existing_file_sha256(&cached, &sha).await,
            "SHA-256 校验同样必须拒绝软链"
        );
        tokio::fs::remove_file(&cached).await.unwrap();

        std::fs::hard_link(&outside, &cached).unwrap();
        assert!(
            download_verified_apk(&rel, "1.0.0", &cfg, &dest, |_| {})
                .await
                .is_err(),
            "必须拒绝硬链缓存 APK"
        );
        assert!(
            !crate::verify::verify_existing_file_sha256(&cached, &sha).await,
            "SHA-256 校验同样必须拒绝硬链"
        );
    }

    tokio::fs::remove_dir_all(&base).await.unwrap();
}
