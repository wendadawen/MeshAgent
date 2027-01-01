use super::*;

const TEST_PUBKEY: &str = "untrusted comment: minisign public key E7620F1842B4E81F\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
const TEST_SIG: &str = "untrusted comment: signature from minisign secret key\nRUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\ntrusted comment: timestamp:1633700835\tfile:test\tprehashed\nwLMDjy9FLAuxZ3q4NlEvkgtyhrr0gtTu6KC4KBJdITbbOeAi1zBIYo0v4iTgt8jJpIidRJnp94ABQkJAgAooBQ==";

#[test]
fn parse_desktop_manifest_validates_repo_version_and_signature() {
    let mut body = serde_json::json!({
        "version": "0.9.0",
        "protocol_version": 5,
        "notes": "Electron 真浏览器升级",
        "platforms": {
            "darwin-aarch64": {
                "url": "https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz",
                "size": 1234,
                "signature": TEST_SIG
            }
        }
    });
    let raw = serde_json::to_vec(&body).expect("json");
    let parsed = parse_desktop_manifest(
        "wendadawen/MeshAgent",
        "darwin-aarch64",
        TEST_PUBKEY,
        "0.8.56",
        &raw,
        None,
    )
    .expect("parse ok")
    .expect("found newer");
    assert_eq!(parsed.size, Some(1234));
    assert_eq!(parsed.version, "0.9.0");
    assert_eq!(parsed.protocol_version, Some(5));
    assert_eq!(parsed.notes.as_deref(), Some("Electron 真浏览器升级"));

    body["platforms"]["darwin-aarch64"]["size"] = 0.into();
    assert!(
        parse_desktop_manifest(
            "wendadawen/MeshAgent",
            "darwin-aarch64",
            TEST_PUBKEY,
            "0.8.56",
            &serde_json::to_vec(&body).unwrap(),
            None
        )
        .is_err()
    );

    // 非官方仓库下载链接必须被拒绝。
    let evil = serde_json::json!({
        "version": "0.9.0",
        "platforms": {
            "darwin-aarch64": {
                "url": "https://evil.example.com/MeshAgent.app.tar.gz",
                "signature": TEST_SIG
            }
        }
    });
    let evil_raw = serde_json::to_vec(&evil).expect("json");
    assert!(
        parse_desktop_manifest(
            "wendadawen/MeshAgent",
            "darwin-aarch64",
            TEST_PUBKEY,
            "0.8.56",
            &evil_raw,
            None,
        )
        .is_err()
    );
}

#[test]
fn verify_and_parse_desktop_manifest_requires_valid_minisign_over_manifest() {
    let valid_manifest = br#"test"#;
    // 合法签名但 JSON 非法应进入解析报错，而非签名报错。
    let parse_err = verify_and_parse_desktop_manifest(
        "wendadawen/MeshAgent",
        "darwin-aarch64",
        TEST_PUBKEY,
        "0.8.56",
        valid_manifest,
        TEST_SIG.as_bytes(),
        None,
    )
    .expect_err("non-json should fail parsing after signature passes");
    assert!(parse_err.contains("JSON"), "err={parse_err}");

    // 篡改清单字节或空签名必须在 JSON 解析前就被拒绝。
    let tampered_err = verify_and_parse_desktop_manifest(
        "wendadawen/MeshAgent",
        "darwin-aarch64",
        TEST_PUBKEY,
        "0.8.56",
        br#"{"version":"9.9.9","protocol_version":1}"#,
        TEST_SIG.as_bytes(),
        None,
    )
    .expect_err("tampered manifest must fail signature verification");
    assert!(tampered_err.contains("签名校验失败"), "err={tampered_err}");

    let empty_sig_err = verify_and_parse_desktop_manifest(
        "wendadawen/MeshAgent",
        "darwin-aarch64",
        TEST_PUBKEY,
        "0.8.56",
        valid_manifest,
        b"",
        None,
    )
    .expect_err("empty signature must be rejected");
    assert!(empty_sig_err.contains("签名"), "err={empty_sig_err}");

    let bad_utf8_err = verify_and_parse_desktop_manifest(
        "wendadawen/MeshAgent",
        "darwin-aarch64",
        TEST_PUBKEY,
        "0.8.56",
        valid_manifest,
        &[0xff, 0xfe],
        None,
    )
    .expect_err("non-utf8 signature must be rejected");
    assert!(bad_utf8_err.contains("UTF-8"), "err={bad_utf8_err}");
}

#[tokio::test]
async fn download_verified_desktop_archive_rejects_downgrade() {
    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-desktop-downgrade-{}",
        std::process::id()
    ));
    let _ = tokio::fs::create_dir_all(&dir).await;
    let rel = VerifiedDesktopRelease {
        version: "0.8.56".into(),
        url: Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.8.56/MeshAgent.app.tar.gz",
        )
        .unwrap(),
        signature: TEST_SIG.into(),
        size: None,
        notes: None,
        protocol_version: Some(5),
        winning_prefix: None,
    };
    let err = download_verified_desktop_archive(
        &rel,
        TEST_PUBKEY,
        "0.8.56",
        &UpdaterConfig::default(),
        &dir,
        |_| {},
    )
    .await
    .expect_err("same or older version must be rejected");
    assert!(err.contains("非升级版本"), "err={err}");
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn verify_cached_desktop_archive_checks_prehashed_minisign() {
    let dir =
        std::env::temp_dir().join(format!("mesh-updater-desktop-test-{}", std::process::id()));
    let _ = tokio::fs::create_dir_all(&dir).await;
    let good = dir.join("good.tar.gz");
    tokio::fs::write(&good, b"test").await.expect("write");
    assert!(verify_cached_desktop_archive(&good, TEST_PUBKEY, TEST_SIG, Some(4)).await);
    assert!(!verify_cached_desktop_archive(&good, TEST_PUBKEY, TEST_SIG, Some(5)).await);

    let bad = dir.join("bad.tar.gz");
    tokio::fs::write(&bad, b"tampered").await.expect("write");
    assert!(!verify_cached_desktop_archive(&bad, TEST_PUBKEY, TEST_SIG, None).await);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn sweep_stale_parts_cleans_reused_pid_and_guards_fresh_and_symlinks() {
    let dir =
        std::env::temp_dir().join(format!("mesh-updater-desktop-sweep-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir).await.expect("mkdir");
    let old_mtime = SystemTime::now()
        .checked_sub(STALE_TMP_MAX_AGE + Duration::from_secs(60))
        .expect("old mtime");
    let write_old = |path: &Path| {
        std::fs::write(path, b"part").expect("write");
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(old_mtime)
            .expect("set_modified");
    };

    let unrelated = dir.join("notes.part");
    let stale_own_pid = dir.join(format!(".desktop-{}-1.part", std::process::id()));
    let fresh_own_pid = dir.join(format!(".desktop-{}-2.part", std::process::id()));
    let stale_other = dir.join(".desktop-999999-2.part");
    let fresh_other = dir.join(".desktop-999999-3.part");
    let outside = dir.join("outside.txt");
    write_old(&unrelated);
    write_old(&stale_own_pid);
    write_old(&stale_other);
    std::fs::write(&fresh_own_pid, b"active").expect("write");
    std::fs::write(&fresh_other, b"active").expect("write");
    std::fs::write(&outside, b"keep").expect("write");

    #[cfg(unix)]
    let link_part = {
        let p = dir.join(".desktop-888888-1.part");
        std::os::unix::fs::symlink(&outside, &p).expect("symlink");
        p
    };

    sweep_stale_parts(&dir).await;
    assert!(
        unrelated.exists(),
        "不得误删非 .desktop-pid-nonce.part 文件"
    );
    assert!(
        !stale_own_pid.exists(),
        "同 PID 超期残留（PID 复用场景）必须清理"
    );
    assert!(fresh_own_pid.exists(), "不得误删本进程宽限期内的在途分片");
    assert!(fresh_other.exists(), "不得误删宽限期内的他进程分片");
    assert!(!stale_other.exists(), "应清理超期的他进程分片");
    #[cfg(unix)]
    {
        assert!(
            std::fs::symlink_metadata(&link_part).is_ok(),
            "不得删除或跟随软链分片"
        );
        assert!(outside.exists());
    }
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn part_file_guard_cleans_on_cancel_and_public_entry_checks_repo_url() {
    let dir =
        std::env::temp_dir().join(format!("mesh-updater-desktop-guard-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir).await.expect("mkdir");

    let cancelled = dir.join(".desktop-1-1.part");
    std::fs::write(&cancelled, b"partial").expect("write");
    drop(PartFileGuard::new(cancelled.clone()));
    assert!(!cancelled.exists());

    let kept = dir.join(".desktop-1-2.part");
    std::fs::write(&kept, b"done").expect("write");
    let mut disarmed = PartFileGuard::new(kept.clone());
    disarmed.disarm();
    drop(disarmed);
    assert!(kept.exists());

    let bad_rel = VerifiedDesktopRelease {
        version: "0.9.0".into(),
        url: Url::parse("https://evil.example.com/MeshAgent.app.tar.gz").unwrap(),
        signature: TEST_SIG.into(),
        size: None,
        notes: None,
        protocol_version: Some(5),
        winning_prefix: None,
    };
    let err = download_verified_desktop_archive(
        &bad_rel,
        TEST_PUBKEY,
        "0.8.56",
        &UpdaterConfig::default(),
        &dir,
        |_| {},
    )
    .await
    .expect_err("non-official URL must be rejected");
    assert!(err.contains("受信任"), "err={err}");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// 确定性测试专用 minisign 密钥对与预哈希（ED）签名向量（仅用于单测，非真实发版密钥）。
const LOOPBACK_PUBKEY_REAL_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgODg3NzY2NTU0NDMzMjIxMQpSV1FSSWpORVZXWjNpRy95eE5hSkEzWWcvSUt3bXZzNGRJWmFRK3NoOTVOZlVjS0pGcFpzMi9sZw==";
const LOOPBACK_ARCHIVE_BYTES: &[u8] = b"meshagent-desktop-test-archive-0.9.0";
const LOOPBACK_ARCHIVE_SIG: &str = "untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==";
const LOOPBACK_MANIFEST_JSON: &str = r#"{"notes":"desktop http loopback test","platforms":{"darwin-aarch64":{"signature":"untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==","url":"https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz"},"darwin-x86_64":{"signature":"untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==","url":"https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz"},"linux-aarch64":{"signature":"untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==","url":"https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz"},"linux-x86_64":{"signature":"untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==","url":"https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz"},"windows-aarch64":{"signature":"untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==","url":"https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz"},"windows-x86_64":{"signature":"untrusted comment: signature from test minisign key\nRUQRIjNEVWZ3iHxVRU+OpTs+urJq4ET/c1do0xfiKknMoSl6FNbZm9FEOdGUSdgXWVLL+JcVkuRx8T/omVfVZfAWWDYcVuJSnQc=\ntrusted comment: timestamp:1700000000\tfile:MeshAgent.app.tar.gz\tprehashed\n10VC0vdYBrR+R99HrvGy9hiaHIJQ/atfHoTN+DMG35tILWa2qqnYjZBzh1+d5cKhVP8pVEEM2MRqJuBprQJIAA==","url":"https://github.com/wendadawen/MeshAgent/releases/download/v0.9.0/MeshAgent.app.tar.gz"}},"protocol_version":5,"version":"0.9.0"}"#;
const LOOPBACK_MANIFEST_SIG_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRlc3QgbWluaXNpZ24ga2V5ClJVUVJJak5FVldaM2lQclAzZlE5dGdOUklSRTZFZmxpOTh2bW5tS0R0RzM1K25ZQnNER1hTVW16WkFJTkpaanN3Uk5XTWNYSUNlZGg1QmpCOWYzMGFOTmxxaVlXSzFWc1JnZz0KdHJ1c3RlZCBjb21tZW50OiB0aW1lc3RhbXA6MTcwMDAwMDAwMAlmaWxlOmxhdGVzdC5qc29uCXByZWhhc2hlZApVQ2FCZmlwUHVkekN3ZDM5YkFEY013Z1hnWXlPV0xKaTlIOHlvUnZKUjRQVVNySCtNL3pUMnlsdHd5MXJiU29kb1J0UUI2VG1sSmxvWGs4TElvNzFBZz09";

async fn spawn_loopback_http_server(
    routes: Vec<(&'static str, &'static str, Vec<u8>)>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut reader = BufReader::new(&mut socket);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.trim().is_empty() => break,
                    Ok(_) => {}
                }
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("");
            let matched = routes.iter().find(|(p, _, _)| *p == path);
            let resp = match matched {
                Some((_, header, body)) => {
                    let mut out = format!(
                        "HTTP/1.1 {header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                }
                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = socket.write_all(&resp).await;
        }
    });
    (addr, task)
}

#[tokio::test]
async fn http_loopback_verifies_manifest_sig_and_downloads_signed_archive() {
    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-desktop-loopback-ok-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir).await.expect("mkdir");

    let (addr, server) = spawn_loopback_http_server(vec![
        (
            "/latest.json",
            "200 OK",
            LOOPBACK_MANIFEST_JSON.as_bytes().to_vec(),
        ),
        (
            "/latest.json.sig",
            "200 OK",
            LOOPBACK_MANIFEST_SIG_B64.as_bytes().to_vec(),
        ),
        (
            "/MeshAgent.app.tar.gz",
            "200 OK",
            LOOPBACK_ARCHIVE_BYTES.to_vec(),
        ),
    ])
    .await;

    let client = build_client(None, None, Some(Duration::from_secs(5)), "0.8.56").expect("client");
    let manifest_url = Url::parse(&format!("http://{addr}/latest.json")).expect("manifest url");
    let sig_url = Url::parse(&format!("http://{addr}/latest.json.sig")).expect("sig url");
    let manifest_bytes = tokio::time::timeout(
        Duration::from_secs(5),
        fetch_bounded(&client, &manifest_url, MAX_MANIFEST_BYTES),
    )
    .await
    .expect("manifest timeout")
    .expect("fetch manifest");
    let sig_bytes = tokio::time::timeout(
        Duration::from_secs(5),
        fetch_bounded(&client, &sig_url, MAX_SIG_BYTES),
    )
    .await
    .expect("sig timeout")
    .expect("fetch sig");

    // 明确验证真实 Base64 公钥与 Base64 包装的 latest.json.sig 正向闭环通过。
    let release = verify_and_parse_desktop_manifest(
        "wendadawen/MeshAgent",
        current_desktop_platform(),
        LOOPBACK_PUBKEY_REAL_B64,
        "0.8.56",
        &manifest_bytes,
        &sig_bytes,
        None,
    )
    .expect("manifest verify ok")
    .expect("found newer release");
    assert_eq!(release.version, "0.9.0");
    assert_eq!(release.protocol_version, Some(5));
    assert_eq!(release.notes.as_deref(), Some("desktop http loopback test"));
    assert_eq!(release.signature, LOOPBACK_ARCHIVE_SIG);

    let archive_url =
        Url::parse(&format!("http://{addr}/MeshAgent.app.tar.gz")).expect("archive url");
    let final_path = dir.join("MeshAgent-v0.9.0.app.tar.gz");
    let mut progress = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        stream_download_and_verify(
            &client,
            &archive_url,
            &final_path,
            LOOPBACK_PUBKEY_REAL_B64,
            &release.signature,
            |pct| progress.push(pct),
        ),
    )
    .await
    .expect("download timeout")
    .expect("download and minisign verify ok");
    assert_eq!(progress, [0, 99, 100]);
    assert!(
        verify_cached_desktop_archive(
            &final_path,
            LOOPBACK_PUBKEY_REAL_B64,
            &release.signature,
            release.size
        )
        .await
    );
    assert_eq!(
        tokio::fs::read(&final_path).await.expect("read"),
        LOOPBACK_ARCHIVE_BYTES
    );

    server.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn http_loopback_rejects_missing_sig_tampering_and_ssrf_redirects() {
    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-desktop-loopback-neg-{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir).await.expect("mkdir");

    let tampered_manifest =
        LOOPBACK_MANIFEST_JSON.replace("\"protocol_version\":5", "\"protocol_version\":1");
    let mut tampered_archive = LOOPBACK_ARCHIVE_BYTES.to_vec();
    tampered_archive[0] ^= 0xff;

    let (addr, server) = spawn_loopback_http_server(vec![
        (
            "/tampered-latest.json",
            "200 OK",
            tampered_manifest.into_bytes(),
        ),
        (
            "/latest.json.sig",
            "200 OK",
            LOOPBACK_MANIFEST_SIG_B64.as_bytes().to_vec(),
        ),
        ("/tampered.tar.gz", "200 OK", tampered_archive),
        (
            "/redir-ssrf",
            "302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/",
            Vec::new(),
        ),
        (
            "/redir-evil",
            "302 Found\r\nLocation: https://evil.example.com/MeshAgent.app.tar.gz",
            Vec::new(),
        ),
    ])
    .await;

    let client = build_client(None, None, Some(Duration::from_secs(5)), "0.8.56").expect("client");

    // 1. 缺失 latest.json.sig（HTTP 404）必须失败。
    let missing_sig =
        Url::parse(&format!("http://{addr}/missing-latest.json.sig")).expect("missing url");
    let missing_err = tokio::time::timeout(
        Duration::from_secs(5),
        fetch_bounded(&client, &missing_sig, MAX_SIG_BYTES),
    )
    .await
    .expect("timeout")
    .expect_err("missing sig must fail");
    assert!(missing_err.contains("404"), "err={missing_err}");

    // 2. 篡改 latest.json（降级 protocol_version）必须被 minisign 拦截。
    let tampered_url =
        Url::parse(&format!("http://{addr}/tampered-latest.json")).expect("tampered url");
    let sig_url = Url::parse(&format!("http://{addr}/latest.json.sig")).expect("sig url");
    let bad_manifest = fetch_bounded(&client, &tampered_url, MAX_MANIFEST_BYTES)
        .await
        .expect("fetch tampered manifest");
    let valid_sig = fetch_bounded(&client, &sig_url, MAX_SIG_BYTES)
        .await
        .expect("fetch valid sig");
    let manifest_err = verify_and_parse_desktop_manifest(
        "wendadawen/MeshAgent",
        current_desktop_platform(),
        LOOPBACK_PUBKEY_REAL_B64,
        "0.8.56",
        &bad_manifest,
        &valid_sig,
        None,
    )
    .expect_err("tampered manifest must fail signature");
    assert!(manifest_err.contains("签名校验失败"), "err={manifest_err}");

    // 3. 篡改归档内容必须被 minisign 拦截。
    let bad_archive_url =
        Url::parse(&format!("http://{addr}/tampered.tar.gz")).expect("bad archive url");
    let bad_final = dir.join("bad.app.tar.gz");
    let archive_err = stream_download_and_verify(
        &client,
        &bad_archive_url,
        &bad_final,
        LOOPBACK_PUBKEY_REAL_B64,
        LOOPBACK_ARCHIVE_SIG,
        |_| {},
    )
    .await
    .expect_err("tampered archive must fail signature");
    assert!(archive_err.contains("签名校验失败"), "err={archive_err}");
    assert!(!bad_final.exists() && !bad_final.with_extension("part").exists());

    // 4. 恶意 HTTP 302 重定向至内网元数据地址或非白名单域名必须被拦截。
    for route in ["/redir-ssrf", "/redir-evil"] {
        let url = Url::parse(&format!("http://{addr}{route}")).expect("redir url");
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            fetch_bounded(&client, &url, MAX_MANIFEST_BYTES),
        )
        .await
        .expect("redir timeout")
        .expect_err("malicious redirect must be rejected");
        assert!(err.contains("请求失败"), "route={route} err={err}");
    }

    server.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
