use super::*;

#[tokio::test]
async fn cleanup_compares_apks_without_build_metadata() {
    let dir = std::env::temp_dir().join(format!("mesh-updater-stale-{}", std::process::id()));
    let same = dir.join("MeshAgent-1.2.3+build.2.apk");
    let newer = dir.join("MeshAgent-1.2.4-rc.1+build.1.apk");
    let part = dir.join("MeshAgent-1.2.4.apk.part");
    let other_pid_part = dir.join("MeshAgent-1.2.4.0.1.apk.part");
    let active_part = dir.join(format!("MeshAgent-1.2.4.{}.1.apk.part", std::process::id()));
    let unrelated = dir.join("keep-me.txt");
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
        .expect("写入他进程临时分片");
    tokio::fs::write(&active_part, b"active")
        .await
        .expect("写入本进程在途分片");
    tokio::fs::write(&unrelated, b"note")
        .await
        .expect("写入无关文件");
    cleanup_stale_apks(&dir, "1.2.3+build.1").await;
    assert!(!same.exists(), "仅构建号更高的同版本安装包应清理");
    assert!(!part.exists(), "旧格式未完成 .part 文件应清理");
    assert!(!other_pid_part.exists(), "其他进程残留 .part 文件应清理");
    assert!(
        active_part.exists(),
        "本进程唯一命名在途 .part 不得被并发互删"
    );
    assert!(newer.exists(), "更高版本的预发布包应保留");
    assert!(unrelated.exists(), "非安装包无关文件不应被清理");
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
    let download = download_verified_apk(&release, "1.2.3", &cfg, &dir, |pct| progress.push(pct));
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, download)
    })
    .await
    .expect("本机下载超时");
    assert!(result.is_ok());
    assert_eq!(progress, [0, 100]);
    tokio::fs::remove_dir_all(dir).await.expect("清理测试目录");
}

#[tokio::test]
async fn failed_rename_removes_verified_part_and_never_emits_100() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    let dir = std::env::temp_dir().join(format!("mesh-updater-rename-{}", std::process::id()));
    let target = dir.join("MeshAgent-1.2.4.apk");
    // 用目录占住最终路径，稳定触发文件重命名失败，不依赖当前用户的权限。
    tokio::fs::create_dir_all(&target)
        .await
        .expect("占用目标路径");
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
    let download = download_verified_apk(&release, "1.2.3", &cfg, &dir, |pct| progress.push(pct));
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
        // 缓存未命中时直接请求失败，保证单测不会访问外部网络。
        url: Url::parse("file:///MeshAgent-1.1.0.apk").unwrap(),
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
    let wrong_hash = verify_existing_file_sha256(&path, &"0".repeat(64)).await;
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
