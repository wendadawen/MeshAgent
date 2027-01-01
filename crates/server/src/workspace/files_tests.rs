use super::*;
use crate::workspace::test_support::TestDir;

type TestRes = Result<(), Box<dyn std::error::Error>>;

#[test]
fn ensure_safe_rel_path_accepts_special_names_and_rejects_traversal() {
    for ok in ["docs/v1..v2.md", "-notes.txt", ":draft.md", "src/lib.rs"] {
        assert_eq!(ensure_safe_rel_path(ok).ok(), Some(ok));
    }
    for bad in ["", "../etc", "a/../b", "/etc/passwd", "a\0b"] {
        assert!(ensure_safe_rel_path(bad).is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn list_files_skips_ancestor_and_self_directory_symlinks() -> TestRes {
    let dir = TestDir::new("fs-loop");
    let root = dir.path();
    tokio::fs::create_dir_all(root.join("a/sub")).await?;
    tokio::fs::create_dir_all(root.join("sibling")).await?;
    tokio::fs::write(root.join("a/keep.txt"), "ok").await?;
    std::os::unix::fs::symlink("..", root.join("a/back"))?;
    std::os::unix::fs::symlink(".", root.join("a/sub/self"))?;
    std::os::unix::fs::symlink("../..", root.join("a/sub/up"))?;
    std::os::unix::fs::symlink("../sibling", root.join("a/to_sibling"))?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let a_names: Vec<_> = fs
        .list_files(root, Some("a"))
        .await?
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(!a_names.contains(&"back".to_owned()));
    assert!(a_names.contains(&"sub".to_owned()));
    assert!(a_names.contains(&"to_sibling".to_owned()));
    assert!(a_names.contains(&"keep.txt".to_owned()));

    let sub_entries = fs.list_files(root, Some("a/sub")).await?;
    assert!(sub_entries.is_empty(), "自指与祖先目录软链应全部跳过");

    // 多跳互指目录软链环（p/to_q -> ../q 且 q/to_p -> ../p）：展开 p/to_q 时必须隐藏 to_p，直查多跳环直接拒绝。
    tokio::fs::create_dir_all(root.join("p")).await?;
    tokio::fs::create_dir_all(root.join("q")).await?;
    tokio::fs::write(root.join("q/leaf.txt"), "ok").await?;
    std::os::unix::fs::symlink("../q", root.join("p/to_q"))?;
    std::os::unix::fs::symlink("../p", root.join("q/to_p"))?;

    let pq_names: Vec<_> = fs
        .list_files(root, Some("p/to_q"))
        .await?
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(pq_names, vec!["leaf.txt".to_owned()]);
    assert!(matches!(
        fs.list_files(root, Some("p/to_q/to_p")).await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    Ok(())
}

#[tokio::test]
async fn lists_reads_searches_and_blocks_traversal() -> TestRes {
    let dir = TestDir::new("fs");
    let root = dir.path();
    tokio::fs::create_dir_all(root.join("src")).await?;
    tokio::fs::create_dir_all(root.join("node_modules/pkg")).await?;
    tokio::fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    println!(\"hello_mesh\");\n}\n",
    )
    .await?;
    tokio::fs::write(root.join("bin.dat"), [0u8, 1, 2, 3]).await?;
    tokio::fs::write(root.join("node_modules/pkg/a.js"), "hello_mesh").await?;
    tokio::fs::write(root.join(".env"), "API_KEY=hello_mesh_env").await?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let top = fs.list_files(root, None).await?;
    assert!(top.iter().any(|e| e.path == "src" && e.is_dir));
    assert!(top.iter().any(|e| e.path == "bin.dat" && !e.is_dir));
    // 越界访问必须被拦截
    assert!(fs.list_files(root, Some("../etc")).await.is_err());

    let main_rs = tokio::fs::canonicalize(root.join("src/main.rs")).await?;
    let rs = fs.read_external_file(&main_rs).await?;
    assert!(!rs.binary && !rs.truncated && rs.content.lines().count() == 3);
    assert!(rs.content.contains("hello_mesh"));

    let bin_dat = tokio::fs::canonicalize(root.join("bin.dat")).await?;
    let bin = fs.read_external_file(&bin_dat).await?;
    assert!(bin.binary);

    let by_name = fs.search_files(root, "main.rs").await?;
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].path, "src/main.rs");
    assert_eq!(by_name[0].line, None);

    // 工作区搜索放开用户 .env 文件，同时继续跳过 node_modules。
    let by_content = fs.search_files(root, "hello_mesh").await?;
    assert!(
        by_content
            .iter()
            .any(|m| m.path == "src/main.rs" && m.line == Some(2))
    );
    assert!(
        by_content
            .iter()
            .any(|m| m.path == ".env" && m.line == Some(1))
    );
    assert!(by_content.iter().all(|m| !m.path.contains("node_modules")));

    let spaced = root.join(" 含空格 ");
    tokio::fs::create_dir(&spaced).await?;
    tokio::fs::write(spaced.join(" 图.svg"), "<svg/>").await?;
    let entries = fs.list_files(root, Some(" 含空格 ")).await?;
    assert_eq!(entries[0].path, " 含空格 / 图.svg");
    let svg_path = tokio::fs::canonicalize(spaced.join(" 图.svg")).await?;
    let svg = fs.read_external_file(&svg_path).await?;
    assert_eq!(svg.content, "<svg/>");
    assert_eq!(svg.mime_type.as_deref(), Some("image/svg+xml"));
    assert!(svg.data_base64.is_none());

    // PDF 按二进制 Base64 预览返回 application/pdf
    tokio::fs::write(root.join("paper.pdf"), b"%PDF-1.7\n").await?;
    let pdf_path = tokio::fs::canonicalize(root.join("paper.pdf")).await?;
    let pdf = fs.read_external_file(&pdf_path).await?;
    assert!(pdf.binary && !pdf.truncated);
    assert_eq!(pdf.mime_type.as_deref(), Some("application/pdf"));
    assert!(pdf.data_base64.is_some());

    // `~` 路径跳转应正确展开到用户主目录
    let home_list = fs.list_dirs(Some("~")).await?;
    assert!(!home_list.current.is_empty() && !home_list.current.contains('~'));
    Ok(())
}

#[tokio::test]
async fn unified_search_prioritizes_filenames_and_enforces_bounds_and_security() -> TestRes {
    let dir = TestDir::new("fs-unified");
    let outside = TestDir::new("fs-outside");
    let root = dir.path();
    tokio::fs::create_dir_all(root.join("sub")).await?;
    // 字母序更靠前的纯内容命中文件 + 同时命中文件名与内容的文件 + 纯文件名命中文件。
    tokio::fs::write(
        root.join("a_content_only.rs"),
        "let x = \"alpha_token\";\nlet y = 1;\n",
    )
    .await?;
    tokio::fs::write(
        root.join("z_alpha_token.rs"),
        "fn alpha_token() {\n    // alpha_token detail\n}\n",
    )
    .await?;
    tokio::fs::write(root.join("sub/alpha_token_only.md"), "无正文关键词\n").await?;
    // 指向工作区外的软链（文件与目录）与 Hub 内部状态文件持续拦截；工作区自身 .env 可正常搜到。
    let hub_data = TestDir::new("fs-unified-hub");
    tokio::fs::create_dir_all(hub_data.path().join("secrets")).await?;
    tokio::fs::write(
        hub_data.path().join("secrets/alpha_token.txt"),
        "alpha_token",
    )
    .await?;
    tokio::fs::write(root.join(".env"), "ENV_VAL=alpha_token\n").await?;
    tokio::fs::write(outside.join("leak.rs"), "alpha_token_outside").await?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("leak.rs"), root.join("alpha_token_link.rs"))?;
        std::os::unix::fs::symlink(outside.path(), root.join("alpha_token_dir"))?;
        std::os::unix::fs::symlink(
            hub_data.path().join("secrets/alpha_token.txt"),
            root.join("hub_alpha_token.txt"),
        )?;
    }
    // 大文件（超过单文件内容扫描上限）不读正文，但文件名仍可命中。
    let oversized = vec![b'a'; (MAX_SEARCH_FILE_BYTES as usize) + 128];
    tokio::fs::write(root.join("big_alpha_token.txt"), oversized).await?;

    let fs = LocalFileSystem::with_data_dir(hub_data.path().to_path_buf());
    assert!(fs.search_files(root, "   ").await?.is_empty());

    let hits = fs.search_files(root, "ALPHA_TOKEN").await?;
    // 不得泄露 Hub 内部文件或工作区外软链目标；工作区内 .env 正常命中。
    assert!(hits.iter().any(|m| m.path == ".env" && m.line == Some(1)));
    assert!(hits.iter().all(|m| {
        !m.path.contains("hub_alpha_token") && !m.path.contains("link") && !m.path.contains("leak")
    }));
    // 所有文件名命中（line = None）必须严格排在所有内容命中（line = Some）之前。
    let first_content_idx = hits
        .iter()
        .position(|m| m.line.is_some())
        .ok_or("应包含内容命中")?;
    assert!(first_content_idx >= 3, "应至少包含 3 条文件名命中");
    assert!(hits[..first_content_idx].iter().all(|m| m.line.is_none()));
    assert!(hits[first_content_idx..].iter().all(|m| m.line.is_some()));
    // 同时命中文件名与内容的 z_alpha_token.rs：文件名条目在前，正文行号条目在后且互不混淆。
    assert!(
        hits[..first_content_idx]
            .iter()
            .any(|m| m.path == "z_alpha_token.rs" && m.line.is_none() && m.preview.is_none())
    );
    assert!(
        hits[..first_content_idx]
            .iter()
            .any(|m| m.path == "big_alpha_token.txt" && m.line.is_none())
    );
    let z_content: Vec<u32> = hits[first_content_idx..]
        .iter()
        .filter(|m| m.path == "z_alpha_token.rs")
        .filter_map(|m| m.line)
        .collect();
    assert_eq!(z_content, vec![1, 2]);

    // 大量正文命中挤满上限时，后扫描到的文件名命中仍必须优先排在最前且总条数受控。
    let many_lines = "cap_burst_kw line\n".repeat(MAX_SEARCH_MATCHES + 30);
    tokio::fs::write(root.join("a_many_hits.txt"), many_lines).await?;
    tokio::fs::write(root.join("zz_cap_burst_kw.rs"), "no body match\n").await?;
    let capped = fs.search_files(root, "cap_burst_kw").await?;
    assert_eq!(capped.len(), MAX_SEARCH_MATCHES);
    assert_eq!(capped[0].path, "zz_cap_burst_kw.rs");
    assert_eq!(capped[0].line, None);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn directory_alias_invalid_names_and_git_pointer() -> TestRes {
    use std::os::unix::ffi::OsStringExt;
    let dir = TestDir::new("fs-alias");
    let root = dir.path();
    std::fs::create_dir_all(root.join("real"))?;
    std::os::unix::fs::symlink("real", root.join("alias"))?;
    std::fs::write(root.join("real/ok"), "yes")?;
    let invalid = std::ffi::OsString::from_vec(vec![255]);
    assert!(to_slash_path(Path::new(&invalid)).is_none());
    // APFS 拒绝创建非 UTF-8 目录项；在支持原始字节文件名的文件系统额外覆盖真实遍历。
    #[cfg(target_os = "linux")]
    std::fs::write(root.join("real").join(invalid), "hidden-needle")?;
    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    for bad in ["/", "/real", "C:\\real"] {
        assert!(fs.list_files(root, Some(bad)).await.is_err());
    }
    let items = fs.list_files(root, Some("alias")).await?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path, "alias/ok");
    std::fs::write(root.join("real/.git"), "hidden-needle")?;
    assert!(fs.search_files(root, "hidden-needle").await?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn list_files_allows_non_sensitive_external_symlinks_and_blocks_sensitive_ones() -> TestRes {
    let dir = TestDir::new("fs-ext-link");
    let ext = TestDir::new("fs-ext-target");
    let data = TestDir::new("fs-ext-data");
    tokio::fs::create_dir_all(ext.path().join("skills")).await?;
    tokio::fs::write(ext.path().join("skills/guide.md"), "# guide\n").await?;
    tokio::fs::create_dir_all(data.path().join("secrets")).await?;
    tokio::fs::write(data.path().join("secrets/hub.key"), "secret").await?;

    std::os::unix::fs::symlink(ext.path().join("skills"), dir.path().join(".agents"))?;
    std::os::unix::fs::symlink(data.path().join("secrets"), dir.path().join("bad-secrets"))?;

    let fs = LocalFileSystem::with_data_dir(data.path().to_path_buf());
    let top = fs.list_files(dir.path(), None).await?;
    assert!(top.iter().any(|e| e.name == ".agents" && e.is_dir));
    assert!(!top.iter().any(|e| e.name == "bad-secrets"));

    let skills = fs.list_files(dir.path(), Some(".agents")).await?;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].path, ".agents/guide.md");

    assert!(matches!(
        fs.list_files(dir.path(), Some("bad-secrets")).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    Ok(())
}

#[tokio::test]
async fn list_files_and_list_dirs_unconditionally_filter_hub_internals_under_root() -> TestRes {
    let base = TestDir::new("fs-root-data");
    let data = base.path().join("hub_data");
    tokio::fs::create_dir_all(data.join("secrets")).await?;
    tokio::fs::create_dir_all(data.join("runtime/bg-tasks")).await?;
    tokio::fs::create_dir_all(data.join("public_dir")).await?;
    tokio::fs::write(data.join("secrets/hub.key"), "secret").await?;
    tokio::fs::write(data.join("hub.lock"), "123").await?;
    tokio::fs::write(data.join("mesh.db"), "db").await?;
    tokio::fs::write(data.join("readme.txt"), "ok").await?;

    #[cfg(unix)]
    std::os::unix::fs::symlink(data.join("secrets"), base.path().join("sneaky_dir"))?;

    let fs = LocalFileSystem::with_data_dir(data.clone());
    // 当工作区根与 data_dir 重合时，非软链敏感目录/文件也必须无条件隐藏与拒绝进入。
    let top_names: Vec<_> = fs
        .list_files(&data, None)
        .await?
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(top_names.contains(&"public_dir".to_owned()));
    assert!(top_names.contains(&"readme.txt".to_owned()));
    for blocked in ["secrets", "runtime", "hub.lock", "mesh.db"] {
        assert!(!top_names.contains(&blocked.to_owned()), "应隐藏 {blocked}");
    }
    assert!(matches!(
        fs.list_files(&data, Some("secrets")).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    assert!(matches!(
        fs.list_files(&data.join("secrets"), None).await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));

    // list_dirs 同样拦截直接进入与列出敏感子目录（含指向敏感目录的软链）。
    let dir_names: Vec<_> = fs
        .list_dirs(Some(&data.to_string_lossy()))
        .await?
        .entries
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(dir_names, vec!["public_dir".to_owned()]);
    assert!(matches!(
        fs.list_dirs(Some(&data.join("secrets").to_string_lossy()))
            .await,
        Err(WorkspaceError::FileAccessDenied(_))
    ));
    #[cfg(unix)]
    {
        let parent_dirs: Vec<_> = fs
            .list_dirs(Some(&base.path().to_string_lossy()))
            .await?
            .entries
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(!parent_dirs.contains(&"sneaky_dir".to_owned()));
        assert!(matches!(
            fs.list_dirs(Some(&base.path().join("sneaky_dir").to_string_lossy()))
                .await,
            Err(WorkspaceError::FileAccessDenied(_))
        ));
    }
    Ok(())
}

#[test]
fn ensure_safe_rel_path_uses_native_components() {
    #[cfg(unix)]
    for name in [
        r"..\secret",
        r"a\..\b",
        "C:foo",
        r"C:\Windows\win.ini",
        r"\\server\share\secret",
    ] {
        assert_eq!(ensure_safe_rel_path(name).unwrap(), name);
    }
    for bad in ["../secret", "a/../b", "/etc/passwd", "a\0b"] {
        assert!(
            ensure_safe_rel_path(bad).is_err(),
            "跨平台必须拒绝非法相对路径: {bad}"
        );
    }
    assert!(ensure_safe_rel_path("A:工作").is_ok());
    assert!(ensure_safe_rel_path("src/main.rs").is_ok());
    assert!(ensure_safe_rel_path("./src/main.rs").is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn list_files_hides_sensitive_hardlinks_and_rejects_nul_list_dirs()
-> Result<(), WorkspaceError> {
    let base = TestDir::new("files-hl-nul");
    let data = base.path().join("hub-data");
    let ws = base.path().join("ws");
    std::fs::create_dir_all(data.join("secrets")).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::create_dir_all(&ws).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    let secret = data.join("secrets/noise.key");
    std::fs::write(&secret, "SECRET_KEY_BYTES").map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::hard_link(&secret, ws.join("decoy.txt"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    let benign = base.path().join("benign.txt");
    std::fs::write(&benign, "BENIGN_SHARED").map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::hard_link(&benign, ws.join("shared_ok.txt"))
        .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::write(ws.join("normal.txt"), "ok").map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let fs = LocalFileSystem::with_data_dir(data);
    let names: Vec<String> = fs
        .list_files(&ws, None)
        .await?
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        names,
        vec!["normal.txt".to_owned(), "shared_ok.txt".to_owned()]
    );
    assert!(matches!(
        fs.list_dirs(Some("/tmp/a\0b")).await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    Ok(())
}

#[tokio::test]
async fn list_dirs_truncates_at_max_list_entries() -> Result<(), WorkspaceError> {
    let base = TestDir::new("files-list-dirs-cap");
    let data = base.path().join("data");
    let root = base.path().join("dirs");
    std::fs::create_dir_all(&data).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::create_dir_all(&root).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    for i in 0..(MAX_LIST_ENTRIES + 5) {
        std::fs::create_dir(root.join(format!("d{i:04}")))
            .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    }
    let fs = LocalFileSystem::with_data_dir(data);
    let listing = fs.list_dirs(Some(&root.to_string_lossy())).await?;
    assert_eq!(listing.entries.len(), MAX_LIST_ENTRIES);
    let page = fs
        .dirs_page(Some(&root.to_string_lossy()), listing.next)
        .await?;
    assert_eq!(page.entries.len(), 5);
    assert_eq!(page.entries[0].name, "d2000");
    assert_eq!(listing.entries[0].name, "d0000");
    assert_eq!(listing.entries[MAX_LIST_ENTRIES - 1].name, "d1999");
    Ok(())
}

#[tokio::test]
async fn list_files_keeps_sorted_top_k_and_excludes_sensitive_hardlinks_before_truncating()
-> Result<(), WorkspaceError> {
    let base = TestDir::new("files-list-topk");
    let data = base.path().join("data");
    let ws = base.path().join("ws");
    std::fs::create_dir_all(data.join("secrets")).map_err(|e| WorkspaceError::Io(e.to_string()))?;
    std::fs::create_dir_all(&ws).map_err(|e| WorkspaceError::Io(e.to_string()))?;

    let secret = data.join("secrets/k.pem");
    std::fs::write(&secret, "SECRET").map_err(|e| WorkspaceError::Io(e.to_string()))?;
    for i in 0..4 {
        std::fs::hard_link(&secret, ws.join(format!("aaa_hl_{i}.txt")))
            .map_err(|e| WorkspaceError::Io(e.to_string()))?;
    }
    for name in ["zzz_1.txt", "mmm_2.txt", "bbb_3.txt"] {
        std::fs::write(ws.join(name), "ok").map_err(|e| WorkspaceError::Io(e.to_string()))?;
    }
    let fs = LocalFileSystem::with_data_dir(data);
    // 恰好等于 limit 且敏感硬链接先过滤，不得误报截断且保留全部 3 个合法文件。
    let (exact, exact_trunc) = fs.list_files_with_limit(&ws, None, 3, None).await?;
    assert!(exact_trunc.is_none(), "恰好达到上限不应误报截断");
    let exact_names: Vec<&str> = exact.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(exact_names, vec!["bbb_3.txt", "mmm_2.txt", "zzz_1.txt"]);

    // 超出 limit 时返回确定性的字典序前 2 项并准确标记截断。
    let (capped, capped_trunc) = fs.list_files_with_limit(&ws, None, 2, None).await?;
    assert!(capped_trunc.is_some());
    let (more, end) = fs.list_files_with_limit(&ws, None, 2, capped_trunc).await?;
    assert_eq!(more, exact[2..]);
    assert!(end.is_none());
    let capped_names: Vec<&str> = capped.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(capped_names, vec!["bbb_3.txt", "mmm_2.txt"]);
    Ok(())
}
