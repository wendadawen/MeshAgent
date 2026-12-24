use super::*;

#[test]
fn path_policy_protects_hub_internals_and_allows_user_files() {
    let data_dir = PathBuf::from("/tmp/mesh-data");
    // Hub 自身内部运行态、数据库与密钥路径必须受保护。
    for blocked in [
        "/tmp/mesh-data/secrets/hub.key",
        "/tmp/mesh-data/pairing.code",
        "/tmp/mesh-data/server.log",
        "/tmp/mesh-data/mesh.db",
        "/tmp/mesh-data/mesh.db-journal",
        "/tmp/mesh-data/runtime/bg-tasks/job.json",
        "/tmp/mesh-data/runtime/bg-tokens/s1.token",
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
        "/tmp/mesh-data/sessions/s1/workspace/report.md",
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
    assert!(is_absolute_path_str(r"\\?\C:\Users\alice\notes.md"));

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
    assert!(policy.is_sensitive_before_canonicalize(&data_dir.join("secrets/hub.key")));

    #[cfg(unix)]
    {
        let link_to_hub = fake_home.join("leak-key");
        std::os::unix::fs::symlink(data_dir.join("secrets/hub.key"), &link_to_hub)?;
        let canon_link = std::fs::canonicalize(&link_to_hub)?;
        assert!(policy.is_sensitive(&canon_link));
    }
    Ok(())
}
