use super::*;

#[test]
fn sensitive_path_blocks_credentials_and_hub_internals() {
    let data_dir = PathBuf::from("/tmp/mesh-data");
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/secrets/hub.key"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/pairing.code"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/server.log"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/mesh.db"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/mesh.db-journal"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/runtime/bg-tasks/job.json"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/runtime/bg-tokens/s1.token"),
        &data_dir
    ));
    // 会话私有交接归档与各厂商原生目录必须受硬黑名单保护，无项目工作目录内普通文件仍放行。
    for blocked in [
        "/tmp/mesh-data/sessions/other/handoff-raw.md",
        "/tmp/mesh-data/sessions/other/.handoff-tmp.tmp",
        "/tmp/mesh-data/sessions/other/claude/session.jsonl",
        "/tmp/mesh-data/sessions/other/codex/rollout.jsonl",
        "/tmp/mesh-data/sessions/other/cursor/store.db",
        "/tmp/mesh-data/sessions/other/agy-home/state.json",
    ] {
        assert!(
            is_sensitive_path(Path::new(blocked), &data_dir),
            "应拦截会话内部路径: {blocked}"
        );
    }
    assert!(!is_sensitive_path(
        Path::new("/tmp/mesh-data/sessions/s1/workspace/report.md"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/tmp/mesh-data/sessions/s1/workspace/.env"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/work/user/project/.env"),
        &data_dir
    ));
    assert!(!is_sensitive_path(
        Path::new("/work/user/project/.env.example"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/work/user/project/.env.production"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/work/user/.codex/auth.json"),
        &data_dir
    ));
    assert!(is_sensitive_path(Path::new("/etc/passwd"), &data_dir));
    assert!(!is_sensitive_path(
        Path::new("/work/user/code/demo-app/report.md"),
        &data_dir
    ));
    // 用户常见项目与文档目录（Documents/Desktop/Downloads）不属于敏感凭据黑名单，但其中的 .env/私钥仍须硬拦截。
    if let Ok(home) = home_dir() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
        assert!(!is_sensitive_path(
            &canon_home.join("Documents/thesis/report.md"),
            &data_dir
        ));
        assert!(!is_sensitive_path(
            &canon_home.join("Desktop/export.pdf"),
            &data_dir
        ));
        assert!(!is_sensitive_path(
            &canon_home.join("Downloads/notes.html"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            &canon_home.join("Documents/thesis/.env"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            &canon_home.join("Desktop/id_ed25519"),
            &data_dir
        ));
        assert!(is_sensitive_path(
            &canon_home.join(".ssh/id_ed25519"),
            &data_dir
        ));
    }
}

#[test]
fn strips_windows_verbatim_prefixes_and_allows_safe_agent_subdirs_with_symlink_guard()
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
    let gemini_skills = fake_home.join(".gemini").join("config").join("skills");
    std::fs::create_dir_all(&gemini_skills)?;
    std::fs::create_dir_all(fake_home.join(".ssh"))?;
    std::fs::write(gemini_skills.join("SKILL.md"), "# ok\n")?;
    std::fs::write(gemini_skills.join(".env"), "SECRET=1\n")?;
    std::fs::write(fake_home.join(".ssh/id_rsa"), "PRIVATE\n")?;

    #[cfg(unix)]
    {
        let dotfiles_skills = tmp.path().join("dotfiles-skills");
        std::fs::create_dir_all(&dotfiles_skills)?;
        std::fs::write(dotfiles_skills.join("SKILL.md"), "# linked ok\n")?;
        std::fs::create_dir_all(fake_home.join(".claude"))?;
        std::fs::create_dir_all(fake_home.join(".codex"))?;
        std::os::unix::fs::symlink(&dotfiles_skills, fake_home.join(".claude/skills"))?;
        std::os::unix::fs::symlink(fake_home.join(".ssh"), fake_home.join(".codex/skills"))?;
    }

    let policy = PathPolicy::with_home_for_test(&data_dir, &fake_home);
    let canon_skill = std::fs::canonicalize(gemini_skills.join("SKILL.md"))?;
    let canon_skill_env = std::fs::canonicalize(gemini_skills.join(".env"))?;
    assert!(!policy.is_sensitive_before_canonicalize(&gemini_skills.join("SKILL.md")));
    assert!(!policy.is_sensitive(&canon_skill));
    assert!(policy.is_sensitive(&canon_skill_env));

    #[cfg(unix)]
    {
        // 指向外部普通目录的白名单技能软链：前置检查放行，canonicalize 后同样放行。
        let req_ok = fake_home.join(".claude/skills/SKILL.md");
        assert!(!policy.is_sensitive_before_canonicalize(&req_ok));
        let canon_ok = std::fs::canonicalize(&req_ok)?;
        assert!(!policy.is_sensitive(&canon_ok));

        // 指向 .ssh 的恶意技能目录软链：canonicalize 后严格按真实目标拦截。
        let req_evil = fake_home.join(".codex/skills/id_rsa");
        let canon_evil = std::fs::canonicalize(&req_evil)?;
        assert!(policy.is_sensitive(&canon_evil));
    }
    Ok(())
}
