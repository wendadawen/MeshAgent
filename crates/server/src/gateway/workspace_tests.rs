use super::*;
use crate::workspace::test_support::TestDir;

#[tokio::test]
async fn resolve_file_allows_relative_parent_external_and_symlink_but_blocks_secrets()
-> Result<(), Box<dyn std::error::Error>> {
    let root_dir = TestDir::new("gw-files");
    let root = root_dir.path();
    let project = root.join("workspace/demo");
    let external = root.join("shared");
    let data_dir = root.join("hub-data");
    tokio::fs::create_dir_all(&project).await?;
    tokio::fs::create_dir_all(&external).await?;
    tokio::fs::create_dir_all(data_dir.join("secrets")).await?;

    tokio::fs::write(project.join("main.rs"), "fn main() {}\n").await?;
    tokio::fs::write(project.join(".env"), "TOKEN=secret").await?;
    tokio::fs::write(external.join("p900_exec.py"), "print('ok')\n").await?;
    tokio::fs::write(external.join("id_ed25519"), "PRIVATE KEY").await?;
    tokio::fs::write(data_dir.join("secrets/hub.key"), "hub-secret").await?;

    // 1. 项目内相对路径返回相对展示名
    let inside = resolve_file_with_root(&project, &data_dir, "main.rs")
        .await
        .map_err(|e| e.detail)?;
    assert_eq!(inside.display_path, "main.rs");

    // 2. 跨目录相对路径 `../../shared/p900_exec.py` 正常解析放行，展示为规范化绝对路径
    let parent_rel = resolve_file_with_root(&project, &data_dir, "../../shared/p900_exec.py")
        .await
        .map_err(|e| e.detail)?;
    assert!(parent_rel.display_path.ends_with("/shared/p900_exec.py"));

    // 3. 绝对路径直接放行
    let abs_raw = external.join("p900_exec.py").to_string_lossy().into_owned();
    let abs_ok = resolve_file_with_root(&project, &data_dir, &abs_raw)
        .await
        .map_err(|e| e.detail)?;
    assert_eq!(abs_ok.path, parent_rel.path);

    // 4. 指向项目外用户文件（含 .env 与私钥）的软链与路径全部放行；指向 Hub 内部运行态或软链环一律拦截
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(external.join("p900_exec.py"), project.join("ext-link.py"))?;
        std::os::unix::fs::symlink(&external, project.join(".agents"))?;
        std::os::unix::fs::symlink(
            data_dir.join("secrets/hub.key"),
            project.join("hub-link.txt"),
        )?;
        let sym_ok = resolve_file_with_root(&project, &data_dir, "ext-link.py")
            .await
            .map_err(|e| e.detail)?;
        assert_eq!(sym_ok.path, parent_rel.path);
        assert_eq!(sym_ok.display_path, "ext-link.py");

        let dir_sym_ok = resolve_file_with_root(&project, &data_dir, ".agents/p900_exec.py")
            .await
            .map_err(|e| e.detail)?;
        assert_eq!(dir_sym_ok.path, parent_rel.path);
        assert_eq!(dir_sym_ok.display_path, ".agents/p900_exec.py");

        let sym_err = resolve_file_with_root(&project, &data_dir, "hub-link.txt")
            .await
            .err()
            .ok_or("指向 Hub 内部密钥的软链必须被拦截")?;
        assert_eq!(sym_err.code, ErrorCode::FileAccessDenied);

        tokio::fs::create_dir_all(project.join("loop_a")).await?;
        tokio::fs::create_dir_all(project.join("loop_b")).await?;
        tokio::fs::write(project.join("loop_a/note.md"), "ok").await?;
        std::os::unix::fs::symlink("../loop_b", project.join("loop_a/to_b"))?;
        std::os::unix::fs::symlink("../loop_a", project.join("loop_b/to_a"))?;
        let loop_err = resolve_file_with_root(&project, &data_dir, "loop_a/to_b/to_a/note.md")
            .await
            .err()
            .ok_or("多跳互指目录软链环必须被拦截")?;
        assert_eq!(loop_err.code, ErrorCode::InvalidInput);
    }

    for allowed in [".env", "../../shared/id_ed25519"] {
        resolve_file_with_root(&project, &data_dir, allowed)
            .await
            .map_err(|e| format!("用户文件应放行 {allowed}: {}", e.detail))?;
    }

    let hub_err = resolve_file_with_root(&project, &data_dir, "../../hub-data/secrets/hub.key")
        .await
        .err()
        .ok_or("Hub 内部路径必须被拦截")?;
    assert_eq!(hub_err.code, ErrorCode::FileAccessDenied);

    let oversized = "a".repeat(MAX_FILE_PATH_BYTES + 1);
    for invalid in ["", "a\0b", oversized.as_str()] {
        let err = resolve_file_with_root(&project, &data_dir, invalid)
            .await
            .err()
            .ok_or_else(|| format!("非法路径必须被拒绝: {invalid:?}"))?;
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }
    Ok(())
}
