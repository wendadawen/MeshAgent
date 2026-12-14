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
        Path::new("/Users/me/project/.env"),
        &data_dir
    ));
    assert!(!is_sensitive_path(
        Path::new("/Users/me/project/.env.example"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/Users/me/project/.env.production"),
        &data_dir
    ));
    assert!(is_sensitive_path(
        Path::new("/Users/me/.codex/auth.json"),
        &data_dir
    ));
    assert!(is_sensitive_path(Path::new("/etc/passwd"), &data_dir));
    assert!(!is_sensitive_path(
        Path::new("/Users/me/code/demo-app/report.md"),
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
fn canvas_reference_is_scoped_to_exact_project_and_plain_files()
-> Result<(), Box<dyn std::error::Error>> {
    let scratch = std::env::temp_dir().join(format!("mesh-canvas-{}", uuid::Uuid::new_v4()));
    let home = scratch.join("home");
    let project = scratch.join("project.v1");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&project)?;
    let canonical_project = std::fs::canonicalize(&project)?;
    let key: String = to_slash_string(&canonical_project)
        .trim_start_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let canvas_dir = std::fs::canonicalize(&home)?
        .join(".cursor/projects")
        .join(key)
        .join("canvases");
    std::fs::create_dir_all(&canvas_dir)?;
    let source = canvas_dir.join("analysis.canvas.tsx");
    std::fs::write(&source, "export default function Canvas() {}")?;
    let data = canvas_dir.join("analysis.canvas.data.json");
    assert_eq!(
        cursor_canvas_artifact_in(&source, &project, &home),
        Some((source.clone(), source.clone()))
    );
    assert_eq!(
        cursor_canvas_artifact_in(&data, &project, &home),
        Some((data.clone(), source.clone()))
    );
    assert!(cursor_canvas_artifact_in(&canvas_dir.join("auth.json"), &project, &home).is_none());
    assert!(cursor_canvas_artifact_in(&source, &home, &home).is_none());
    #[cfg(unix)]
    {
        let private = home.join("private.txt");
        std::fs::write(&private, "private")?;
        std::os::unix::fs::symlink(&private, &data)?;
        assert!(cursor_canvas_artifact_in(&data, &project, &home).is_none());
    }
    std::fs::remove_dir_all(&scratch)?;
    Ok(())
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
        "分析完成，详见 [报告](file:///Users/me/notes/sub/triage.md) 与 /Users/me/code/demo-app/core.py".to_owned(),
    ];
    assert!(is_path_mentioned_in_texts(
        Path::new("/Users/me/code/demo-app/core.py"),
        "/Users/me/code/demo-app/core.py",
        &texts
    ));
    // 前缀子串不可误命中
    assert!(!is_path_mentioned_in_texts(
        Path::new("/Users/me/code/demo-app/core"),
        "/Users/me/code/demo-app/core",
        &texts
    ));
    // 精确同目录插图放行
    assert!(is_path_mentioned_in_texts(
        Path::new("/Users/me/notes/sub/chart.png"),
        "/Users/me/notes/sub/chart.png",
        &texts
    ));
    // 祖先目录图片绝不可放行
    assert!(!is_path_mentioned_in_texts(
        Path::new("/Users/me/notes/secret.png"),
        "/Users/me/notes/secret.png",
        &texts
    ));
    assert!(!is_path_mentioned_in_texts(
        Path::new("/Users/me/notes/sub/secret.txt"),
        "/Users/me/notes/sub/secret.txt",
        &texts
    ));
}
