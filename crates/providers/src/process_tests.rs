use super::*;

#[tokio::test]
async fn capture_keeps_the_prefix_while_draining_the_whole_pipe() {
    use tokio::io::AsyncWriteExt;
    let (mut writer, reader) = tokio::io::duplex(4);
    let feed = async move {
        writer.write_all(b"123456789").await.unwrap();
    };
    let capture = read_optional(Some(reader), 3);
    let (_, out) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(feed, capture)
    })
    .await
    .unwrap();
    assert_eq!(out.unwrap(), "123");
}

#[test]
fn strip_noise_removes_ansi_and_zero_width() {
    assert_eq!(
        strip_noise("\u{feff}\u{1b}[32mhello\u{1b}[0m\u{200b}"),
        "hello"
    );
}

#[test]
fn configure_command_only_strips_nesting_markers_and_preserves_host_auth() {
    let mut cmd = Command::new("echo");
    configure_command(&mut cmd, &[("CUSTOM_FLAG".into(), "1".into())]);
    let envs: Vec<(String, Option<String>)> = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    for key in STRIPPED_ENV_KEYS {
        assert!(
            envs.iter().any(|(k, v)| k == key && v.is_none()),
            "必须清理嵌套会话环境变量: {key}"
        );
    }
    assert!(!envs.iter().any(|(k, _)| matches!(
        k.as_str(),
        "OPENAI_API_KEY"
            | "ANTHROPIC_BASE_URL"
            | "ANTHROPIC_API_KEY"
            | "ANTHROPIC_AUTH_TOKEN"
            | "CLAUDE_CONFIG_DIR"
    )));
    assert!(
        envs.iter()
            .any(|(k, v)| k == "DO_NOT_TRACK" && v.as_deref() == Some("1"))
    );
    assert!(
        envs.iter()
            .any(|(k, v)| k == "AGY_CLI_DISABLE_AUTO_UPDATE" && v.as_deref() == Some("true"))
    );
    assert!(
        envs.iter()
            .any(|(k, v)| k == "CUSTOM_FLAG" && v.as_deref() == Some("1"))
    );

    // extra_env 不得覆写 QUIET_CLI_ENV、重新注入 STRIPPED_ENV_KEYS 或写入含 NUL 的变量。
    let mut hardened = Command::new("echo");
    configure_command(
        &mut hardened,
        &[
            ("DO_NOT_TRACK".into(), "0".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("BAD\0KEY".into(), "1".into()),
            ("BAD_VAL".into(), "a\0b".into()),
        ],
    );
    let h_envs: Vec<(String, Option<String>)> = hardened
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert!(
        h_envs
            .iter()
            .any(|(k, v)| k == "DO_NOT_TRACK" && v.as_deref() == Some("1"))
    );
    assert!(h_envs.iter().any(|(k, v)| k == "CLAUDECODE" && v.is_none()));
    assert!(!h_envs.iter().any(|(k, _)| k.contains("BAD")));
}

#[test]
fn windows_find_binary_prefers_exec_exts_over_extensionless_shims() {
    let exts = windows_exec_extensions(Some(".COM;.EXE;.BAT;.CMD;.JS;.VBS"));
    assert_eq!(exts, vec![".com", ".exe", ".bat", ".cmd"]);
    let picked = resolve_windows_candidate(Path::new("/npm/claude"), &exts, |p| {
        matches!(p.to_str(), Some("/npm/claude" | "/npm/claude.cmd"))
    });
    assert_eq!(picked, Some(PathBuf::from("/npm/claude.cmd")));
    let explicit = resolve_windows_candidate(Path::new("/bin/agy.EXE"), &exts, |p| {
        p == Path::new("/bin/agy.EXE")
    });
    assert_eq!(explicit, Some(PathBuf::from("/bin/agy.EXE")));
    // 显式 .exe 不存在时绝不能回落拼接双后缀 claude.exe.cmd。
    let no_double = resolve_windows_candidate(Path::new("/bin/claude.exe"), &exts, |p| {
        p == Path::new("/bin/claude.exe.cmd")
    });
    assert_eq!(no_double, None);
    let bat = resolve_windows_candidate(Path::new("/tools/codex"), &exts, |p| {
        p == Path::new("/tools/codex.bat")
    });
    assert_eq!(bat, Some(PathBuf::from("/tools/codex.bat")));
}

#[cfg(unix)]
#[test]
fn find_in_agent_path_resolves_bare_command_name_via_path() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("mesh-proc-find-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let bin = dir.join("fake-agent-cli");
    std::fs::write(&bin, "#!/bin/sh\nexit 0\n").expect("write bin");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let search = std::env::join_paths([&dir]).expect("join_paths");
    assert_eq!(find_in_agent_path("fake-agent-cli", &search), Some(bin));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v50_075_098_103_992_temp_file_escape_version_and_truncate_guards() {
    // V50-075: 拒绝含路径分隔符或 .. 的 prefix / ext。
    assert!(PrivateTempFile::create("../evil", "json", "{}").is_err());
    assert!(PrivateTempFile::create("ok", "json/evil", "{}").is_err());
    let valid = PrivateTempFile::create("mesh-test", "json", "{}").expect("valid temp");
    assert!(valid.path().exists());
    let p = valid.path().to_path_buf();
    drop(valid);
    assert!(!p.exists());

    // V50-098: 未闭合 CSI/OSC 遇换行停止，不吞噬后续输出。
    assert_eq!(strip_noise("\u{1b}]0;title\nnext line"), "\nnext line");
    assert_eq!(strip_noise("\u{1b}[31\nrecovered"), "\nrecovered");

    // V50-103: 多行 Warning 不吞掉后续真实版本号。
    assert_eq!(
        extract_version_line("Warning: deprecated flag\ncli 1.5.30\n", 120).as_deref(),
        Some("cli 1.5.30")
    );

    // V50-992: truncate_chars 严守 max_chars 上限不产生 off-by-1。
    let trunc = truncate_chars("abcdef", 4);
    assert_eq!(trunc.chars().count(), 4);
    assert_eq!(trunc, "abc…");
    assert_eq!(truncate_chars("abcd", 4), "abcd");
}

#[cfg(unix)]
#[test]
fn private_temp_file_cleanup_stale_only_removes_dead_owner_regular_files() {
    let dir = std::env::temp_dir().join(format!("mesh-stale-dir-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let self_pid = std::process::id();
    let mut short = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("spawn short child");
    let dead_pid = short.id();
    let _ = short.wait().expect("reap short child");
    let alive_file = dir.join(format!("mesh-mcp-{self_pid}-{}.json", uuid::Uuid::new_v4()));
    let dead_file = dir.join(format!("mesh-mcp-{dead_pid}-{}.json", uuid::Uuid::new_v4()));
    let other_file = dir.join("mesh-mcp-keep-me.json");
    std::fs::write(&alive_file, "{}").expect("write alive");
    std::fs::write(&dead_file, "{}").expect("write dead");
    std::fs::write(&other_file, "{}").expect("write other");
    #[cfg(unix)]
    let link_file = dir.join(format!("mesh-mcp-{dead_pid}-{}.json", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other_file, &link_file).expect("symlink");

    let removed = PrivateTempFile::cleanup_stale(&dir, "mesh-mcp", "json", Duration::ZERO);
    assert_eq!(removed, 1);
    assert!(!dead_file.exists());
    assert!(alive_file.exists());
    assert!(other_file.exists());
    #[cfg(unix)]
    assert!(link_file.symlink_metadata().is_ok());

    // 墙钟回拨（modified > now）与未满 min_age 时均必须保守跳过不删。
    let now = std::time::SystemTime::now();
    assert!(!is_stale_age(
        now,
        now + Duration::from_secs(60),
        Duration::from_secs(60)
    ));
    assert!(!is_stale_age(
        now,
        now - Duration::from_secs(10),
        Duration::from_secs(60)
    ));
    assert!(is_stale_age(
        now,
        now - Duration::from_secs(120),
        Duration::from_secs(60)
    ));
    let _ = std::fs::remove_dir_all(&dir);
}
