use super::*;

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

    // 路径穿越与超长构建号版本号必须在落盘前被拒绝。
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

    // 拒绝降级与同版本下载。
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

    // 拒绝明文 HTTP、userinfo@、非官方域、非默认端口与 file:// 地址。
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

    // 缓存命中路径必须拒绝软链与硬链。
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

#[tokio::test]
async fn verify_cached_apk_and_repo_lock_guards() {
    let base = std::env::temp_dir().join(format!("mesh-updater-vcache-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&base).await;
    let (data, dest) = (b"verified-apk", base.join("dest"));
    tokio::fs::create_dir_all(&dest).await.unwrap();
    let sha = hex::encode(Sha256::digest(data));
    let (apk, txt, outside) = (
        dest.join("MeshAgent-2.0.0.apk"),
        dest.join("MeshAgent-2.0.0.txt"),
        base.join("outside.apk"),
    );
    tokio::fs::write(&apk, data).await.unwrap();
    tokio::fs::write(&txt, data).await.unwrap();
    tokio::fs::write(&outside, data).await.unwrap();
    assert!(verify_cached_apk(&apk, &dest, &sha, data.len() as u64).await);
    assert!(verify_cached_apk(&apk, &dest, &format!(" {sha}\n"), 0).await);
    assert!(!verify_cached_apk(&apk, &dest, &sha, data.len() as u64 + 1).await);
    assert!(!verify_cached_apk(&apk, &dest, &"0".repeat(64), 0).await);
    assert!(!verify_cached_apk(&txt, &dest, &sha, 0).await);
    assert!(!verify_cached_apk(&outside, &dest, &sha, 0).await);
    let empty = dest.join("empty.apk");
    tokio::fs::write(&empty, b"").await.unwrap();
    assert!(!verify_cached_apk(&empty, &dest, &hex::encode(Sha256::digest(b"")), 0).await);
    #[cfg(unix)]
    {
        let sym = dest.join("sym.apk");
        std::os::unix::fs::symlink(&apk, &sym).unwrap();
        assert!(!verify_cached_apk(&sym, &dest, &sha, 0).await);
        let hard = dest.join("hard.apk");
        std::fs::hard_link(&outside, &hard).unwrap();
        assert!(!verify_cached_apk(&hard, &dest, &sha, 0).await);
    }
    let foreign = VerifiedAndroidRelease {
        version: "2.0.0".into(),
        url: Url::parse("https://github.com/evil/other/releases/download/v2.0.0/app.apk").unwrap(),
        sha256: sha,
        size: data.len() as u64,
        notes: None,
        winning_prefix: None,
    };
    assert!(
        download_verified_apk(&foreign, "1.0.0", &UpdaterConfig::default(), &dest, |_| {})
            .await
            .is_err()
    );
    tokio::fs::remove_dir_all(&base).await.unwrap();
}
