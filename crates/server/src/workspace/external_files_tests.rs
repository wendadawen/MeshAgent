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
fn encoded_report_directory_allows_only_its_own_images() {
    let path = Path::new("/tmp/report space/chart.png");
    let raw = "/tmp/report space/chart.png";
    assert!(is_path_mentioned_in_texts(
        path,
        raw,
        &["[报告](file:///tmp/report%20space/report.md)".to_owned()]
    ));
    assert!(!is_path_mentioned_in_texts(
        path,
        raw,
        &["[报告](file:///tmp/report%20space/nested%2Freport.md)".to_owned()]
    ));
}

#[test]
fn encoded_file_uri_matches_only_the_complete_path() {
    let path = Path::new("/tmp/性能 report.md");
    let raw = "/tmp/性能 report.md";
    let uri = "[报告](file:///tmp/%E6%80%A7%E8%83%BD%20report.md)".to_owned();
    assert!(is_path_mentioned_in_texts(path, raw, &[uri]));
    assert!(!is_path_mentioned_in_texts(
        path,
        raw,
        &["file:///tmp/%E6%80%A7%E8%83%BD%20report.md%2Fother".to_owned()]
    ));
}

#[test]
fn session_mention_enforces_exact_boundary_and_same_dir_image_only() {
    let texts = vec![
        "分析完成，详见 [报告](file:///work/user/notes/sub/triage.md) 与 /work/user/code/demo-app/core.py".to_owned(),
    ];
    assert!(is_path_mentioned_in_texts(
        Path::new("/work/user/code/demo-app/core.py"),
        "/work/user/code/demo-app/core.py",
        &texts
    ));
    // 前缀子串不可误命中
    assert!(!is_path_mentioned_in_texts(
        Path::new("/work/user/code/demo-app/core"),
        "/work/user/code/demo-app/core",
        &texts
    ));
    // 精确同目录插图放行
    assert!(is_path_mentioned_in_texts(
        Path::new("/work/user/notes/sub/chart.png"),
        "/work/user/notes/sub/chart.png",
        &texts
    ));
    // 祖先目录图片绝不可放行
    assert!(!is_path_mentioned_in_texts(
        Path::new("/work/user/notes/secret.png"),
        "/work/user/notes/secret.png",
        &texts
    ));
    assert!(!is_path_mentioned_in_texts(
        Path::new("/work/user/notes/sub/secret.txt"),
        "/work/user/notes/sub/secret.txt",
        &texts
    ));
}
