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
