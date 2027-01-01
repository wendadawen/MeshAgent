use super::*;

#[test]
fn path_policy_protects_hub_internals_and_allows_user_files() {
    let data_dir = PathBuf::from("/tmp/mesh-data");
    // Hub 自身内部运行态、数据库与密钥路径必须受保护。
    for blocked in [
        "/tmp/mesh-data/secrets/hub.key",
        "/tmp/mesh-data/hub.lock",
        "/tmp/mesh-data/./hub.lock",
        "/tmp/mesh-data/foo/../hub.lock",
        "/tmp/mesh-data//secrets/./hub.key",
        "/tmp/mesh-data/pairing.code",
        "/tmp/mesh-data/server.log",
        "/tmp/mesh-data/mesh.db",
        "/tmp/mesh-data/mesh.db-journal",
        "/tmp/mesh-data/runtime/bg-tasks/job.json",
        "/tmp/mesh-data/runtime/bg-tokens/s1.token",
        "/tmp/mesh-data/browser-output",
        "/tmp/mesh-data/browser-output/abc123/report.pdf",
        "/tmp/mesh-data/.server.json.deadbeef.tmp",
        "/tmp/mesh-data/.pairing.code.1234.tmp",
        "/tmp/mesh-data/.atomic.tmp",
        "/tmp/mesh-data/sessions/s1/workspace/../handoff-raw.md",
        "/tmp/mesh-data/sessions/s1/workspace/../../other/claude/session.jsonl",
        "/tmp/mesh-data/sessions/other/handoff-raw.md",
        "/tmp/mesh-data/sessions/other/.handoff-tmp.tmp",
        "/tmp/mesh-data/sessions/other/claude/session.jsonl",
        "/tmp/mesh-data/sessions/other/codex/rollout.jsonl",
        "/tmp/mesh-data/sessions/other/cursor/store.db",
        "/tmp/mesh-data/sessions/other/agy-home/state.json",
    ] {
        assert!(
            is_sensitive_path(Path::new(blocked), &data_dir),
            "应拦截 Hub 内部路径: {blocked}"
        );
    }

    // 宿主机上的任意用户文件（含 .env、点目录、系统文件与工作区文件）全部放行，不再人为设限。
    for allowed in [
        "/tmp/mesh-data/sessions/s1/workspace/server.json",
        "/tmp/mesh-data/sessions/s1/workspace/server.log",
        "/tmp/mesh-data/sessions/s1/workspace/demo.db",
        "/tmp/mesh-data/sessions/s1/workspace/mesh.db",
        "/tmp/mesh-data/sessions/s1/workspace/report.md",
        "/tmp/mesh-data/sessions/s1/workspace/sub/../report.md",
        "/tmp/mesh-data/sessions/s1/workspace/.env",
        "/work/user/project/.env",
        "/work/user/project/.env.example",
        "/work/user/project/.env.production",
        "/work/user/.codex/auth.json",
        "/etc/passwd",
        "/work/user/code/demo-app/report.md",
    ] {
        assert!(
            !is_sensitive_path(Path::new(allowed), &data_dir),
            "用户文件不应被拦截: {allowed}"
        );
    }

    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        for allowed in [
            canon_home.join("Documents/thesis/report.md"),
            canon_home.join("Desktop/export.pdf"),
            canon_home.join("Downloads/notes.html"),
            canon_home.join("Documents/thesis/.env"),
            canon_home.join("Desktop/id_ed25519"),
            canon_home.join(".ssh/id_ed25519"),
        ] {
            assert!(
                !is_sensitive_path(&allowed, &data_dir),
                "用户主目录文件不应被拦截: {}",
                allowed.display()
            );
        }
    }
}

#[test]
fn strips_windows_verbatim_prefixes_and_blocks_hub_data_dir_symlink()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        normalize_display_path(Path::new(r"\\?\C:\Users\alice\.claude\skills\a.md")),
        "C:/Users/alice/.claude/skills/a.md"
    );
    assert_eq!(
        normalize_display_path(Path::new("//?/D:/work/repo/src/lib.rs")),
        "D:/work/repo/src/lib.rs"
    );
    assert_eq!(
        normalize_display_path(Path::new(r"\\?\UNC\srv\share\doc.md")),
        "//srv/share/doc.md"
    );
    assert!(is_absolute_path_str_for_platform(
        r"\\?\C:\Users\alice\notes.md",
        true
    ));
    assert!(!is_absolute_path_str_for_platform(r"\foo", false));
    assert!(!is_absolute_path_str_for_platform(r"~\bar", false));
    assert!(!is_absolute_path_str_for_platform("C:foo", false));

    let tmp = crate::workspace::test_support::TestDir::new("ext-policy-home");
    let fake_home = tmp.path().join("home");
    let data_dir = tmp.path().join("hub-data");
    std::fs::create_dir_all(fake_home.join(".gemini/config/skills"))?;
    std::fs::create_dir_all(data_dir.join("secrets"))?;
    std::fs::write(fake_home.join(".gemini/config/skills/.env"), "OK=1\n")?;
    std::fs::write(data_dir.join("secrets/hub.key"), "HUB_KEY\n")?;

    let policy = PathPolicy::new(&data_dir);
    let canon_env = std::fs::canonicalize(fake_home.join(".gemini/config/skills/.env"))?;
    let canon_hub_key = std::fs::canonicalize(data_dir.join("secrets/hub.key"))?;
    assert!(!policy.is_sensitive(&canon_env));
    assert!(policy.is_sensitive(&canon_hub_key));
    // 未 canonicalize 前的路径同样准确命中 Hub 内部目录。
    assert!(policy.is_sensitive(&data_dir.join("secrets/hub.key")));
    assert!(policy.overlaps_data_dir(&data_dir));
    assert!(policy.overlaps_data_dir(tmp.path()));
    assert!(policy.overlaps_data_dir(&data_dir.join("sessions/s1/workspace")));
    assert!(!policy.overlaps_data_dir(&fake_home));

    #[cfg(unix)]
    {
        let link_to_hub = fake_home.join("leak-key");
        std::os::unix::fs::symlink(data_dir.join("secrets/hub.key"), &link_to_hub)?;
        let canon_link = std::fs::canonicalize(&link_to_hub)?;
        assert!(policy.is_sensitive(&canon_link));
    }
    Ok(())
}

#[test]
fn windows_trailing_dots_and_spaces_cannot_bypass_hub_internal_policy() {
    let data_root = lexical_normalize_for_policy(Path::new("C:/mesh-data"), true);
    for bypass in [
        r"C:\mesh-data\browser-profile.\Default\Cookies",
        r"C:\mesh-data\browser-profile . \Default\Cookies",
        r"C:\mesh-data\browser-output.\sess\file.pdf",
        r"C:\mesh-data\secrets . . \hub.key",
        r"C:\mesh-data\server.json.",
        r"C:\mesh-data\server.json::$DATA",
        r"C:\mesh-data\hub.lock ",
        r"C:\mesh-data\hub.lock:stream",
        r"C:\mesh-data\secrets :$INDEX_ALLOCATION\hub.key",
        r"C:\mesh-data\browser-profile.::$DATA\Default\Cookies",
        r"C:\mesh-data\.server.json.abc.tmp.",
        r"C:\mesh-data\sessions\s1\workspace\.. \handoff-raw.md",
        r"C:\mesh-data\sessions\s1\workspace\.. :$DATA\handoff-raw.md",
    ] {
        let norm = lexical_normalize_for_policy(Path::new(bypass), true);
        assert!(
            is_hub_internal_under(&norm, &data_root),
            "Windows 尾随点/空格绕过路径应被拦截: {bypass} -> {}",
            norm.display()
        );
    }
    let allowed = lexical_normalize_for_policy(
        Path::new(r"C:\mesh-data\sessions\s1\workspace\report.md"),
        true,
    );
    assert!(!is_hub_internal_under(&allowed, &data_root));
}

#[test]
fn strips_case_insensitive_unc_and_device_prefixes_and_drive_relative() {
    assert_eq!(
        strip_verbatim_prefix(r"\\?\unc\srv\share\a"),
        r"\\srv\share\a"
    );
    assert_eq!(
        strip_verbatim_prefix("//?/unc/srv/share/a"),
        "//srv/share/a"
    );
    assert_eq!(
        strip_verbatim_prefix(r"\\.\C:\mesh-data\secrets"),
        r"C:\mesh-data\secrets"
    );
    assert_eq!(
        strip_verbatim_prefix("//./C:/mesh-data/secrets"),
        "C:/mesh-data/secrets"
    );
    assert_eq!(
        strip_verbatim_prefix(r"\\.\UNC\srv\share\a"),
        r"\\srv\share\a"
    );
    assert!(is_absolute_path_str_for_platform("C:foo", true));
    let norm = lexical_normalize_for_policy(Path::new(r"C:secrets\hub.key"), true);
    assert_eq!(norm, PathBuf::from("C:/secrets/hub.key"));
}

#[test]
fn path_starts_with_mode_folds_unicode_case_and_nfd_nfc() {
    assert!(path_starts_with_mode(
        Path::new("/tmp/CAFÉ/secrets/hub.key"),
        Path::new("/tmp/café"),
        true,
    ));
    assert!(path_starts_with_mode(
        Path::new("/tmp/cafe\u{0301}/secrets/hub.key"),
        Path::new("/tmp/café"),
        true,
    ));
    assert!(path_starts_with_mode(
        Path::new("/tmp/café/secrets/hub.key"),
        Path::new("/tmp/CAFE\u{0301}"),
        true,
    ));
    assert!(!path_starts_with_mode(
        Path::new("/tmp/cafe\u{0301}/x"),
        Path::new("/tmp/café"),
        false,
    ));
}

#[cfg(unix)]
#[test]
fn sensitive_inode_scan_distinguishes_hub_files_from_same_named_business_files() {
    let tmp = crate::workspace::test_support::TestDir::new("ext-inode-backups");
    let data = tmp.path().join("hub-data");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(data.join("backups")).unwrap();
    std::fs::create_dir_all(data.join("archive")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    let db = data.join("mesh.db");
    let key = data.join("secrets/node.key");
    for rel in ["backups/mesh.db", "archive/node.key"] {
        std::fs::write(data.join(rel), "普通文件").unwrap();
        std::fs::hard_link(data.join(rel), ws.join(rel.split_once('/').unwrap().1)).unwrap();
    }
    std::fs::write(&db, "SQLITE").unwrap();
    std::fs::write(&key, "KEY").unwrap();
    std::fs::hard_link(&db, ws.join("b.txt")).unwrap();
    std::fs::hard_link(&key, ws.join("k.txt")).unwrap();
    let policy = PathPolicy::new(&data);
    assert!(!policy.is_sensitive_file(&ws.join("mesh.db")));
    assert!(!policy.is_sensitive_file(&ws.join("node.key")));
    assert!(policy.is_sensitive_file(&ws.join("b.txt")));
    assert!(policy.is_sensitive_file(&ws.join("k.txt")));
    let canon_ws = std::fs::canonicalize(&ws).unwrap();
    assert!(
        policy
            .open_confined_regular_file(&canon_ws, "b.txt")
            .is_err()
    );
    assert!(
        policy
            .open_confined_regular_file(&canon_ws, "k.txt")
            .is_err()
    );
}

#[test]
fn electron_user_data_roots_and_policy_block_sensitive_desktop_files()
-> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::OsStr;

    assert_eq!(ELECTRON_USER_DATA_ENV, "MESHAGENT_APP_DATA_DIR");
    let home = Path::new("/Users/alice");
    let mac = collect_electron_user_data_roots(None, Some(home), None, None, "macos");
    assert!(mac.contains(&PathBuf::from(
        "/Users/alice/Library/Application Support/MeshAgent"
    )));
    let linux = collect_electron_user_data_roots(
        None,
        Some(Path::new("/home/alice")),
        Some(OsStr::new("/custom/xdg")),
        None,
        "linux",
    );
    assert!(linux.contains(&PathBuf::from("/custom/xdg/MeshAgent")));
    assert!(linux.contains(&PathBuf::from("/home/alice/.config/MeshAgent")));
    let win = collect_electron_user_data_roots(
        Some(OsStr::new("D:/custom-electron")),
        None,
        None,
        Some(OsStr::new(r"C:\Users\alice\AppData\Roaming")),
        "windows",
    );
    assert!(win.iter().any(|p| p.ends_with("custom-electron")));
    assert!(
        win.iter()
            .any(|p| p.to_string_lossy().contains("AppData") && p.ends_with("MeshAgent"))
    );

    let tmp = crate::workspace::test_support::TestDir::new("ext-electron-ud");
    let data = tmp.path().join("hub-data");
    let electron_ud = tmp.path().join("electron-user-data");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(electron_ud.join("Network"))?;
    std::fs::create_dir_all(&ws)?;
    let hubs = electron_ud.join("hubs-v4.json");
    let dt_port = electron_ud.join("DevToolsActivePort");
    let cookies = electron_ud.join("Network/Cookies");
    std::fs::write(&hubs, "{}")?;
    std::fs::write(&dt_port, "9222\n/devtools/browser/x\n")?;
    std::fs::write(&cookies, "SQLITE")?;

    let policy = PathPolicy::with_electron_roots(&data, std::slice::from_ref(&electron_ud));
    for blocked in [hubs.clone(), dt_port, cookies.clone()] {
        assert!(
            policy.is_sensitive(&blocked),
            "应拦截 Electron 文件: {}",
            blocked.display()
        );
    }
    #[cfg(unix)]
    {
        let sym = ws.join("hubs-link.json");
        std::os::unix::fs::symlink(&hubs, &sym)?;
        assert!(policy.is_sensitive(&std::fs::canonicalize(&sym)?));
        let hl = ws.join("cookies-hl");
        std::fs::hard_link(&cookies, &hl)?;
        assert!(policy.is_sensitive_file(&hl));
    }
    assert!(!policy.is_sensitive(&ws.join("ok.txt")));
    Ok(())
}

#[cfg(unix)]
#[test]
fn electron_cache_dirs_do_not_exhaust_inode_scan_budget_while_cookies_stay_protected()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt as _;

    let tmp = crate::workspace::test_support::TestDir::new("ext-electron-cache");
    let data = tmp.path().join("hub-data");
    let electron_ud = tmp.path().join("electron-ud");
    let cache = electron_ud.join("Cache");
    let code_cache = electron_ud.join("Code Cache");
    let net_dir = electron_ud.join("Network");
    let crashpad = electron_ud.join("Crashpad");
    let sw_db = electron_ud.join("Service Worker/Database");
    let ws = tmp.path().join("ws");
    for d in [&data, &cache, &code_cache, &net_dir, &crashpad, &sw_db, &ws] {
        std::fs::create_dir_all(d)?;
    }
    for i in 0..40 {
        std::fs::write(cache.join(format!("c-{i}")), "tmp")?;
        std::fs::write(code_cache.join(format!("cc-{i}")), "tmp")?;
    }
    let cookies = net_dir.join("Cookies");
    let cookie_hl = ws.join("cookie-hl");
    let dmp = crashpad.join("reports.dmp");
    let dmp_hl = ws.join("dmp-hl");
    let sw_log = sw_db.join("000003.log");
    let sw_hl = ws.join("sw-hl");
    let benign = tmp.path().join("benign.txt");
    let benign_hl = ws.join("benign-hl");
    std::fs::write(&cookies, "COOKIES")?;
    std::fs::hard_link(&cookies, &cookie_hl)?;
    std::fs::write(&dmp, "DUMP")?;
    std::fs::hard_link(&dmp, &dmp_hl)?;
    std::fs::write(&sw_log, "SW")?;
    std::fs::hard_link(&sw_log, &sw_hl)?;
    std::fs::write(&benign, "OK")?;
    std::fs::hard_link(&benign, &benign_hl)?;

    let cm = std::fs::symlink_metadata(&cookie_hl)?;
    let dm = std::fs::symlink_metadata(&dmp_hl)?;
    let sm = std::fs::symlink_metadata(&sw_hl)?;
    let bm = std::fs::symlink_metadata(&benign_hl)?;
    let cid = (cm.dev(), cm.ino());
    let did = (dm.dev(), dm.ino());
    let sid = (sm.dev(), sm.ino());
    let bid = (bm.dev(), bm.ino());
    // 历史输出不能挤掉普通硬链接。
    let output = data.join("browser-output");
    std::fs::create_dir_all(&output)?;
    for i in 0..45 {
        std::fs::write(output.join(i.to_string()), "")?;
    }
    let hits = inode_scan::scan_sensitive_inodes(&[data], &[electron_ud])?;
    assert!(hits.contains(&cid), "必须命中 Cookies 硬链");
    assert!(hits.contains(&did), "必须命中 Crashpad dump 硬链");
    assert!(hits.contains(&sid), "必须命中 Service Worker 硬链");
    assert!(!hits.contains(&bid), "纯缓存目录不得吃光预算误拦普通硬链");
    Ok(())
}
