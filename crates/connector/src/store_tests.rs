//! `FileHubStore` 安全边界、去重、跨实例锁与损坏自愈回归测试。

use super::*;
use std::sync::Arc;

fn hub(id: &str, token: &str) -> HubConfig {
    HubConfig {
        hub_id: id.into(),
        name: format!("Hub {id}"),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: None,
        hub_pub_key: None,
        token: Some(token.into()),
        network_mode: Default::default(),
    }
}

#[test]
fn saves_replaces_and_removes_hubs_in_a_private_file() -> Result<(), ConnectorError> {
    let dir = std::env::temp_dir().join(format!("mesh-hubs-{}", std::process::id()));
    let store = FileHubStore::in_app_dir(&dir);
    assert!(store.list()?.is_empty());
    store.save(&hub("a", "t1"))?;
    store.save(&hub("b", "t2"))?;
    store.save(&hub("a", "t3"))?;
    let hubs = store.list()?;
    assert_eq!(hubs.len(), 2);
    assert_eq!(hubs[0].token.as_deref(), Some("t3"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&store.path)
            .map_err(store_err)?
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
    }
    store.remove("a")?;
    assert_eq!(store.list()?.len(), 1);
    assert!(store.sync_hub_name("b", "客厅主机")?);
    assert!(!store.sync_hub_name("b", "客厅主机")?);
    assert_eq!(store.list()?[0].name, "客厅主机");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn fresh_pairing_ignores_old_file_and_reopens_current_network_modes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-mode-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let old = dir.join("hubs.json");
    let bytes = br#"[{"hub_id":"old","name":"old","lan_urls":[],"token":"old","use_relay":false}]"#;
    std::fs::write(&old, bytes)?;
    let store = FileHubStore::in_app_dir(&dir);
    assert!(store.list()?.is_empty());
    for (i, mode) in [
        crate::traits::NetworkMode::LanOnly,
        crate::traits::NetworkMode::RelayOnly,
        crate::traits::NetworkMode::Auto,
    ]
    .into_iter()
    .enumerate()
    {
        let mut entry = hub(&i.to_string(), "fresh");
        entry.network_mode = mode;
        store.save(&entry)?;
        assert_eq!(FileHubStore::in_app_dir(&dir).list()?[i], entry);
    }
    assert_eq!(std::fs::read(old)?, bytes);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn network_patch_distinguishes_missing_null_and_url_and_name_rev_blocks_stale_overwrite()
-> Result<(), Box<dyn std::error::Error>> {
    let missing: HubNetworkPatch = serde_json::from_value(serde_json::json!({}))?;
    assert_eq!(missing.relay_url, None);
    let cleared: HubNetworkPatch = serde_json::from_value(serde_json::json!({ "relayUrl": null }))?;
    assert_eq!(cleared.relay_url, Some(None));
    let dir = std::env::temp_dir().join(format!("mesh-patch-rev-{}", std::process::id()));
    let store = FileHubStore::in_app_dir(&dir);
    let mut h = hub("h1", "tok");
    h.relay_url = Some("wss://old.example.com".into());
    store.save(&h)?;
    let kept = store.update_network("h1", missing)?;
    assert_eq!(kept.relay_url.as_deref(), Some("wss://old.example.com"));
    for bad_raw in [
        "https://relay.example.com",
        "wss://user:pass@relay.example.com",
        "wss://relay.example.com#frag",
        "wss://relay.example.com?token=bad\r\nX-Inject:1",
        "/",
        "?token=abc",
        "#frag",
    ] {
        let patch: HubNetworkPatch =
            serde_json::from_value(serde_json::json!({ "relayUrl": bad_raw }))?;
        assert_eq!(
            store.update_network("h1", patch).expect_err("应拒绝").code,
            ErrorCode::InvalidInput
        );
    }
    let with_token: HubNetworkPatch = serde_json::from_value(
        serde_json::json!({ "relayUrl": "wss://token.example.com/?token=secret" }),
    )?;
    assert_eq!(
        store.update_network("h1", with_token)?.relay_url.as_deref(),
        Some("wss://token.example.com")
    );
    let blank: HubNetworkPatch = serde_json::from_value(serde_json::json!({ "relayUrl": "   " }))?;
    assert_eq!(store.update_network("h1", blank)?.relay_url, None);
    assert_eq!(store.update_network("h1", cleared)?.relay_url, None);
    let rev_old = next_name_rev();
    let rev_new = next_name_rev();
    assert!(store.sync_hub_name_rev("h1", "新主机名", rev_new)?);
    assert!(!store.sync_hub_name_rev("h1", "旧主机名", rev_old)?);
    assert_eq!(store.list()?[0].name, "新主机名");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn v50_575_and_s107_s1_s2_s4_dedup_corrupt_quarantine_and_size_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-store-fix2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("hubs-v4.json");
    // S2 / V50-575: 重复 hub_id 去重且旧重复公钥不再通过 has_pinned_hub。
    let mut h1 = hub("dup", "t1");
    h1.hub_pub_key = Some("KEY_NEW".into());
    let mut h2 = hub("dup", "t2");
    h2.hub_pub_key = Some("KEY_STALE_DUP".into());
    std::fs::write(&path, serde_json::to_vec(&vec![h1, h2])?)?;
    let store = FileHubStore::in_app_dir(&dir);
    assert_eq!(store.list()?.len(), 1);
    assert!(store.has_pinned_hub("dup", "KEY_NEW")?);
    assert!(!store.has_pinned_hub("dup", "KEY_STALE_DUP")?);
    // V50-580: sync_hub_name_rev 过滤控制符与 ANSI 转义。
    assert!(store.sync_hub_name_rev("dup", "Evil\r\n\x1b[31m\0Name", next_name_rev())?);
    assert_eq!(store.list()?[0].name, "EvilName");
    // S1: 损坏 JSON 自动隔离备份并恢复为空，后续 save 可正常写入。
    std::fs::write(&path, br#"{"bad":true}"#)?;
    assert!(store.list()?.is_empty());
    assert!(std::fs::read_dir(&dir)?.any(|e| {
        e.ok()
            .is_some_and(|x| x.file_name().to_string_lossy().contains(".corrupt."))
    }));
    store.save(&hub("fresh", "tok"))?;
    assert_eq!(store.list()?.len(), 1);
    // S4: 超出 1 MiB 大小上限拒绝读取。
    std::fs::write(&path, vec![b' '; (MAX_STORE_BYTES as usize) + 64])?;
    assert!(store.list().is_err());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn v50_399_577_578_and_s107_s3_s5_s6_fs_security_and_cross_instance_lock()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-store-sec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // S3 / V50-577: 不得删除其他存活 PID 的活跃 .tmp 文件。
        let active_tmp = dir.join("hubs-v4.json.999999.1.tmp");
        std::fs::write(&active_tmp, b"[]")?;
        let _ = FileHubStore::in_app_dir(&dir);
        assert!(active_tmp.exists());
        // S5 / V50-578: 自愈权限剥离特殊权限位（sticky/setgid）。
        let store_path = dir.join("hubs-v4.json");
        std::fs::write(&store_path, b"[]")?;
        std::fs::set_permissions(&store_path, std::fs::Permissions::from_mode(0o1600))?;
        let s = FileHubStore::in_app_dir(&dir);
        assert!(s.list()?.is_empty());
        assert_eq!(
            std::fs::metadata(&store_path)?.permissions().mode() & 0o7777,
            0o600
        );
        // V50-399: 拒绝硬链接与软链父目录且不篡改受害者权限。
        let victim = dir.join("victim.json");
        std::fs::write(&victim, b"[]")?;
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644))?;
        std::fs::remove_file(&store_path)?;
        std::fs::hard_link(&victim, &store_path)?;
        assert!(s.list().is_err());
        assert_eq!(
            std::fs::metadata(&victim)?.permissions().mode() & 0o7777,
            0o644
        );
        let real_dir = dir.join("real");
        std::fs::create_dir_all(&real_dir)?;
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o755))?;
        let sym_dir = dir.join("sym");
        std::os::unix::fs::symlink(&real_dir, &sym_dir)?;
        let sym_store = FileHubStore::in_app_dir(&sym_dir);
        assert!(sym_store.save(&hub("x", "t")).is_err());
        assert_eq!(
            std::fs::metadata(&real_dir)?.permissions().mode() & 0o7777,
            0o755
        );
    }
    // S6: 跨 FileHubStore 实例并发更新不同字段不得丢失更新。
    let lock_dir = dir.join("lock-test");
    std::fs::create_dir_all(&lock_dir)?;
    let s1 = Arc::new(FileHubStore::in_app_dir(&lock_dir));
    let s2 = Arc::new(FileHubStore::in_app_dir(&lock_dir));
    s1.save(&hub("h1", "tok"))?;
    let t1 = std::thread::spawn({
        let s1 = Arc::clone(&s1);
        move || {
            for _ in 0..20 {
                let patch: HubNetworkPatch =
                    serde_json::from_value(serde_json::json!({ "networkMode": "lan_only" }))
                        .expect("patch");
                s1.update_network("h1", patch).expect("mode");
            }
        }
    });
    let t2 = std::thread::spawn({
        let s2 = Arc::clone(&s2);
        move || {
            for i in 0..20 {
                let url = format!("wss://r{i}.example.com");
                let patch: HubNetworkPatch =
                    serde_json::from_value(serde_json::json!({ "relayUrl": url })).expect("patch");
                s2.update_network("h1", patch).expect("relay");
            }
        }
    });
    t1.join().expect("t1");
    t2.join().expect("t2");
    let final_hub = &s1.list()?[0];
    assert_eq!(final_hub.network_mode, crate::traits::NetworkMode::LanOnly);
    assert!(final_hub.relay_url.is_some());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
