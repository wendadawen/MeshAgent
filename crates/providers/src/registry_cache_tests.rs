use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

#[test]
fn write_disk_cache_sets_0700_runtime_dir_and_rejects_symlinks() {
    let base = std::env::temp_dir().join(format!("mesh-cache-sec-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("mesh-cache-out-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&base).expect("create base");
    std::fs::create_dir_all(&outside).expect("create outside");

    // 1. 正常写入创建 0o700 runtime 目录与 0o600 缓存文件。
    let path = cache_file_path(&base);
    write_disk_cache_atomic(&path, &DiskProviderCache::default()).expect("write cache");
    let dir_mode = std::fs::symlink_metadata(base.join("runtime"))
        .expect("runtime meta")
        .permissions()
        .mode()
        & 0o777;
    let file_mode = std::fs::symlink_metadata(&path)
        .expect("file meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "runtime 目录权限必须收紧至 0o700");
    assert_eq!(file_mode, 0o600, "缓存文件权限必须为 0o600");

    // 2. 目标文件为符号链接时必须拒绝写盘，不修改链接指向的外部文件。
    let victim = outside.join("victim.json");
    std::fs::write(&victim, "keep").expect("write victim");
    std::fs::remove_file(&path).expect("remove regular cache");
    symlink(&victim, &path).expect("symlink target");
    let err = write_disk_cache_atomic(&path, &DiskProviderCache::default())
        .expect_err("软链目标必须拒绝写盘");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(std::fs::read_to_string(&victim).expect("read"), "keep");

    // 3. runtime 目录为符号链接时必须拒绝写盘。
    let sym_base = std::env::temp_dir().join(format!("mesh-cache-symdir-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&sym_base).expect("create sym_base");
    symlink(&outside, sym_base.join("runtime")).expect("symlink runtime");
    let err = write_disk_cache_atomic(&cache_file_path(&sym_base), &DiskProviderCache::default())
        .expect_err("软链 runtime 目录必须拒绝写盘");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(!outside.join("provider-cache.json").exists());

    // 4. 更深层祖先为符号链接且子目录尚未创建时也必须拒绝写盘（V50-064）。
    let deep_base = std::env::temp_dir().join(format!("mesh-cache-deep-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&deep_base).expect("create deep_base");
    symlink(&outside, deep_base.join("link_ancestor")).expect("symlink deep ancestor");
    let deep_path = deep_base
        .join("link_ancestor")
        .join("missing_mid")
        .join("runtime")
        .join("provider-cache.json");
    let err = write_disk_cache_atomic(&deep_path, &DiskProviderCache::default())
        .expect_err("深层祖先软链必须拒绝写盘");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(!outside.join("missing_mid").exists());

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&sym_base);
    let _ = std::fs::remove_dir_all(&deep_base);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn load_disk_cache_validates_entries_and_rejects_fifo_and_hardlinks() {
    let dir = std::env::temp_dir().join(format!("mesh-cache-val-{}", uuid::Uuid::new_v4()));
    let rt_dir = dir.join("runtime");
    std::fs::create_dir_all(&rt_dir).expect("create runtime");
    let path = cache_file_path(&dir);
    let now_ms = crate::quota::now_epoch_ms();
    let future_ts = now_ms + 60 * 60 * 1000;
    let expired_reset = now_ms - 10_000;
    let valid_reset = now_ms + 3_600_000;
    let auto_compact =
        serde_json::to_value(crate::auto_compact::auto_compact_spec(ProviderKind::Agy))
            .expect("serialize auto_compact");
    let payload = serde_json::json!({
        "schema_version": CACHE_SCHEMA_VERSION,
        "providers": [
            {
                "checked_at": -1,
                "info": {
                    "kind": "codex", "label": "Codex", "protocol": "rpc",
                    "available": true, "models": [{ "id": "m1", "label": "M1" }],
                    "auto_compact": auto_compact
                }
            },
            {
                "checked_at": future_ts,
                "info": {
                    "kind": "agy", "label": "Agy", "protocol": "acp",
                    "available": true, "models": [{ "id": "m-future", "label": "MF" }],
                    "auto_compact": auto_compact
                }
            },
            {
                "checked_at": 1000,
                "info": {
                    "kind": "claude", "label": "Claude", "protocol": "stream",
                    "available": true,
                    "models": [
                        { "id": "   ", "label": "bad" },
                        { "id": " ok-m ", "label": "OK" },
                        { "id": "ok-m", "label": "DUP" }
                    ],
                    "auto_compact": auto_compact
                }
            }
        ],
        "quotas": [
            {
                "checked_at": 1000,
                "quota": {
                    "provider": "claude", "logged_in": true,
                    "buckets": [
                        { "label": "bad", "remaining_percent": 150 },
                        { "label": "expired", "remaining_percent": 20, "resets_at": expired_reset },
                        { "label": "ok", "remaining_percent": 42, "resets_at": valid_reset }
                    ]
                }
            }
        ]
    });
    std::fs::write(&path, payload.to_string()).expect("write json");
    let loaded = load_disk_cache(&path);
    assert!(!loaded.providers.contains_key(&ProviderKind::Codex));
    assert!(!loaded.providers.contains_key(&ProviderKind::Agy));
    let claude = &loaded.providers[&ProviderKind::Claude].1;
    assert_eq!(claude.models.len(), 1);
    assert_eq!(claude.models[0].id, "ok-m");
    let buckets = &loaded.quotas[&ProviderKind::Claude].1.buckets;
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].remaining_percent, Some(42));

    // 硬链接缓存必须被拒绝（V50-066）。
    let hard_path = rt_dir.join("hard-cache.json");
    std::fs::hard_link(&path, &hard_path).expect("hard_link");
    assert!(read_regular_cache_file(&hard_path).is_none());
    let _ = std::fs::remove_file(&hard_path);

    // 组/其他用户可写缓存文件必须被拒绝（V50-065）。
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).expect("chmod 0666");
    assert!(read_regular_cache_file(&path).is_none());

    // FIFO 必须立刻拒绝而不挂死。
    let fifo_path = rt_dir.join("fifo-cache.json");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo");
    assert!(status.success());
    assert!(read_regular_cache_file(&fifo_path).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
