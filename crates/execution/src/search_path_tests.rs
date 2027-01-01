//! `search_path` PATH 补全与跨平台可执行文件查找单元测试。

use super::*;

#[test]
fn path_priority_and_deduplication() -> std::io::Result<()> {
    let home = std::env::temp_dir();
    let local = home.join(".local/bin");
    let pinned = home.join("pinned");
    let base = std::env::join_paths([&pinned, &local, &pinned]).map_err(std::io::Error::other)?;
    for (prefer, first) in [(true, &local), (false, &pinned)] {
        let path = augment_path(Some(&base), Some(&home), prefer)
            .ok_or_else(|| std::io::Error::other("缺少 PATH"))?;
        let dirs: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(dirs.first(), Some(first));
        assert_eq!(dirs.iter().filter(|dir| *dir == &pinned).count(), 1);
        assert_eq!(dirs.iter().filter(|dir| *dir == &local).count(), 1);
        assert!(dirs.iter().all(|p| !p.as_os_str().is_empty()));
    }
    Ok(())
}

#[test]
fn collect_extra_bin_dirs_picks_newest_nvm_version() {
    let dir = std::env::temp_dir().join(format!("mesh-path-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(std::fs::create_dir(&dir).is_ok());
    let old_bin = dir.join(".nvm/versions/node/v18.20.0/bin");
    let new_bin = dir.join(".nvm/versions/node/v22.14.0/bin");
    let cargo_bin = dir.join(".cargo/bin");
    assert!(std::fs::create_dir_all(&old_bin).is_ok());
    assert!(std::fs::create_dir_all(&new_bin).is_ok());
    assert!(std::fs::create_dir_all(&cargo_bin).is_ok());

    let found = collect_extra_bin_dirs(&dir);
    assert!(found.contains(&cargo_bin));
    assert!(found.contains(&new_bin));
    assert!(!found.contains(&old_bin));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_home_falls_back_to_userprofile_when_home_empty_or_missing() {
    assert_eq!(
        resolve_home_env(None, Some(OsString::from("C:\\Users\\demo"))),
        Some(OsString::from("C:\\Users\\demo"))
    );
    assert_eq!(
        resolve_home_env(
            Some(OsString::new()),
            Some(OsString::from("C:\\Users\\demo"))
        ),
        Some(OsString::from("C:\\Users\\demo"))
    );
    assert_eq!(
        resolve_home_env(
            Some(OsString::from("/Users/demo")),
            Some(OsString::from("C:\\Users\\demo"))
        ),
        Some(OsString::from("/Users/demo"))
    );
}

#[cfg(unix)]
#[test]
fn empty_or_colon_only_path_falls_back_to_unix_system_dirs() {
    for raw in ["", ":::"] {
        let path =
            augment_path(Some(OsStr::new(raw)), None, false).expect("空 PATH 应兜底系统目录");
        let dirs: Vec<_> = std::env::split_paths(&path).collect();
        assert!(dirs.contains(&PathBuf::from("/usr/bin")));
        assert!(dirs.contains(&PathBuf::from("/bin")));
    }
}

#[test]
fn collect_extra_bin_dirs_includes_default_mise_and_asdf_shims_before_nvm_fallback() {
    let dir = std::env::temp_dir().join(format!("mesh-path-shims-default-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mise_shims = dir.join(".local/share/mise/shims");
    let asdf_shims = dir.join(".asdf/shims");
    let nvm_bin = dir.join(".nvm/versions/node/v22.14.0/bin");
    assert!(std::fs::create_dir_all(&mise_shims).is_ok());
    assert!(std::fs::create_dir_all(&asdf_shims).is_ok());
    assert!(std::fs::create_dir_all(&nvm_bin).is_ok());

    let found = collect_extra_bin_dirs(&dir);
    let mise_pos = found.iter().position(|p| p == &mise_shims);
    let asdf_pos = found.iter().position(|p| p == &asdf_shims);
    let nvm_pos = found.iter().position(|p| p == &nvm_bin);
    assert!(mise_pos.is_some());
    assert!(asdf_pos.is_some());
    assert!(nvm_pos.is_some());
    assert!(mise_pos < asdf_pos && asdf_pos < nvm_pos);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mise_and_asdf_data_dir_env_override_defaults_and_deduplicate() -> std::io::Result<()> {
    let root = std::env::temp_dir().join(format!("mesh-path-shims-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let default_mise = home.join(".local/share/mise/shims");
    let default_asdf = home.join(".asdf/shims");
    let custom_mise = root.join("custom-mise");
    let custom_mise_shims = custom_mise.join("shims");
    let custom_asdf = root.join("custom-asdf");
    let custom_asdf_shims = custom_asdf.join("shims");
    for p in [
        &default_mise,
        &default_asdf,
        &custom_mise_shims,
        &custom_asdf_shims,
    ] {
        std::fs::create_dir_all(p)?;
    }

    // 自定义绝对路径覆盖默认目录，且相对路径/空值回退默认目录。
    let found = collect_extra_bin_dirs_with_env(
        Some(&home),
        Some(custom_mise.as_os_str()),
        Some(custom_asdf.as_os_str()),
    );
    assert!(found.contains(&custom_mise_shims));
    assert!(found.contains(&custom_asdf_shims));
    assert!(!found.contains(&default_mise));
    assert!(!found.contains(&default_asdf));

    let fallback = collect_extra_bin_dirs_with_env(
        Some(&home),
        Some(OsStr::new("relative/mise")),
        Some(OsStr::new("")),
    );
    assert!(fallback.contains(&default_mise));
    assert!(fallback.contains(&default_asdf));

    // 已在 PATH 中存在的 shims 保持原优先级且不重复追加。
    let pinned = root.join("pinned");
    let base = std::env::join_paths([&custom_mise_shims, &pinned, &custom_mise_shims])
        .map_err(std::io::Error::other)?;
    let merged = augment_path_with_env(
        Some(&base),
        Some(&home),
        Some(custom_mise.as_os_str()),
        Some(custom_asdf.as_os_str()),
        false,
    )
    .ok_or_else(|| std::io::Error::other("缺少合并后 PATH"))?;
    let dirs: Vec<_> = std::env::split_paths(&merged).collect();
    assert_eq!(dirs.first(), Some(&custom_mise_shims));
    assert_eq!(dirs.iter().filter(|d| *d == &custom_mise_shims).count(), 1);
    assert_eq!(dirs.iter().filter(|d| *d == &custom_asdf_shims).count(), 1);

    // 无 HOME 时仍可通过绝对路径 MISE_DATA_DIR/ASDF_DATA_DIR 补齐。
    let no_home = collect_extra_bin_dirs_with_env(
        None,
        Some(custom_mise.as_os_str()),
        Some(custom_asdf.as_os_str()),
    );
    assert_eq!(no_home, vec![custom_mise_shims, custom_asdf_shims]);

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[cfg(unix)]
#[test]
fn is_executable_and_find_binary_respect_unix_exec_bit_and_symlinks() -> std::io::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = std::env::temp_dir().join(format!("mesh-find-bin-unix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir1 = root.join("first");
    let dir2 = root.join("second");
    let sub_dir = dir1.join("tool");
    std::fs::create_dir_all(&sub_dir)?;
    std::fs::create_dir_all(&dir2)?;

    // 同名目录与不可执行普通文件必须被跳过。
    let non_exec = dir1.join("mycli");
    std::fs::write(&non_exec, "#!/bin/sh\n")?;
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644))?;
    assert!(!is_executable(&sub_dir));
    assert!(!is_executable(&non_exec));

    // 属主无执行位但 other 有执行位（0o601）时，当前属主无权执行，不得误判或遮蔽后续有效命令。
    let owner_no_exec = dir1.join("owner-blocked");
    std::fs::write(&owner_no_exec, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&owner_no_exec, std::fs::Permissions::from_mode(0o601))?;
    let real_owner_exec = dir2.join("owner-blocked");
    std::fs::write(&real_owner_exec, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&real_owner_exec, std::fs::Permissions::from_mode(0o755))?;
    assert!(!is_executable(&owner_no_exec));
    assert!(is_executable(&real_owner_exec));

    // dir2 中真正具备可执行权限位的目标与指向它的软链应命中。
    let real_exec = dir2.join("mycli");
    std::fs::write(&real_exec, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&real_exec, std::fs::Permissions::from_mode(0o755))?;
    let link_exec = dir1.join("linked-cli");
    symlink(&real_exec, &link_exec)?;
    assert!(is_executable(&real_exec));
    assert!(is_executable(&link_exec));
    std::fs::create_dir_all(dir2.join("lib"))?;
    symlink(dir2.join("lib"), root.join("active"))?;
    let linked = root.join("active/..");
    let path = augment_path(Some(linked.as_os_str()), None, false).expect("path");
    assert_eq!(
        std::fs::canonicalize(find_binary_in_path("mycli", &path).expect("软链后的父目录"))?,
        std::fs::canonicalize(&real_exec)?
    );

    let search = std::env::join_paths([&dir1, &dir2]).map_err(std::io::Error::other)?;
    assert_eq!(
        find_binary_in_path("mycli", &search),
        Some(real_exec.clone())
    );
    assert_eq!(
        find_binary_in_path("owner-blocked", &search),
        Some(real_owner_exec)
    );
    assert_eq!(find_binary_in_path("tool", &search), None);
    assert_eq!(find_binary_in_path("linked-cli", &search), Some(link_exec));
    assert_eq!(find_binary_in_path("", &search), None);

    // 显式路径不依赖 PATH，直接校验可执行位；系统 `/bin/sh` 可经默认 `find_binary` 命中。
    assert_eq!(
        find_binary(real_exec.to_str().expect("utf8 path")),
        Some(real_exec)
    );
    assert_eq!(find_binary(non_exec.to_str().expect("utf8 path")), None);
    assert!(find_binary("sh").is_some());

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn pathext_resolution_skips_extensionless_shims_and_matches_exe_cmd_bat() -> std::io::Result<()> {
    let root = std::env::temp_dir().join(format!("mesh-find-bin-pathext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let npm_dir = root.join("npm");
    let custom_dir = root.join("custom");
    std::fs::create_dir_all(&npm_dir)?;
    std::fs::create_dir_all(&custom_dir)?;

    // 模拟 Windows npm 目录：同时存在无扩展名的 POSIX bash shim 与 `.cmd` 入口。
    let shim = npm_dir.join("npx");
    let npx_cmd = npm_dir.join("npx.cmd");
    let tool_bat = custom_dir.join("deploy.bat");
    let upper_exe = custom_dir.join("NODE.EXE");
    let dotted_exe = custom_dir.join("tool.v2.exe");
    for f in [&shim, &npx_cmd, &tool_bat, &upper_exe, &dotted_exe] {
        std::fs::write(f, "@echo off\n")?;
    }

    let default_exts = parse_pathext(None);
    assert_eq!(default_exts, vec![".COM", ".EXE", ".BAT", ".CMD"]);
    assert_eq!(
        parse_pathext(Some("  ; .exe ; .JS ; .VBS ; .CMD ; .exe ; bad ; . ")),
        vec![".exe", ".CMD"]
    );
    assert_eq!(parse_pathext(Some(".JS;.VBS;.WSH;.MSC")), default_exts);
    assert_eq!(parse_pathext(Some(";;;")), default_exts);

    // 即使 PATHEXT 包含 .JS/.VBS，也必须拒绝脚本后缀，仅解析 CreateProcessW 直接可执行文件。
    let script_js = npm_dir.join("onlyscript.js");
    let script_vbs = npm_dir.join("onlyscript.vbs");
    std::fs::write(&script_js, "console.log(1);\n")?;
    std::fs::write(&script_vbs, "WScript.Echo 1\n")?;
    let filtered_exts = parse_pathext(Some(".JS;.VBS;.CMD;.EXE"));

    let search = std::env::join_paths([&npm_dir, &custom_dir]).map_err(std::io::Error::other)?;
    let is_file = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
    assert_eq!(
        find_in_path_with_exts("onlyscript", &search, Some(&filtered_exts), is_file),
        None
    );
    assert!(!has_windows_executable_ext(&script_js));
    assert!(!has_windows_executable_ext(&script_vbs));

    // 已带合法可执行扩展名但本体不存在时直接返回 None，绝不二次拼出双后缀 `missing.exe.cmd`；
    // 且即便 PATHEXT 仅含 `.CMD`，显式查询已存在的 `NODE.EXE` 仍对照固定白名单命中。
    let double_ext = custom_dir.join("missing.exe.cmd");
    std::fs::write(&double_ext, "@echo off\n")?;
    let cmd_only = parse_pathext(Some(".CMD"));
    assert_eq!(
        find_in_path_with_exts("missing.exe", &search, Some(&cmd_only), is_file),
        None
    );
    assert_eq!(
        find_in_path_with_exts("NODE.EXE", &search, Some(&cmd_only), is_file),
        Some(upper_exe.clone())
    );
    // 尾部含目录分隔符（如 `npx/`）视为显式路径，绝不拼到 PATH 目录误命中。
    assert_eq!(
        find_in_path_with_exts("npx/", &search, Some(&default_exts), is_file),
        None
    );
    assert!(has_path_components("npx/", Path::new("npx/")));

    // 必须跳过无扩展名 POSIX shim，命中 `.cmd`。
    assert_eq!(
        find_in_path_with_exts("npx", &search, Some(&default_exts), is_file),
        Some(npx_cmd.clone())
    );
    assert_eq!(
        find_in_path_with_exts("deploy", &search, Some(&default_exts), is_file),
        Some(tool_bat)
    );
    // 兼容大写 `.EXE` 文件名（兼顾大小写敏感与不敏感文件系统）、已带扩展名查询及含点号命令名。
    let found_node = find_in_path_with_exts("NODE", &search, Some(&default_exts), is_file)
        .expect("应按 PATHEXT 命中 NODE.EXE");
    assert_eq!(
        std::fs::canonicalize(&found_node)?,
        std::fs::canonicalize(&upper_exe)?
    );
    assert_eq!(
        resolve_candidate_with_exts(&upper_exe, Some(&default_exts), is_file),
        Some(upper_exe.clone())
    );
    assert_eq!(
        find_in_path_with_exts("tool.v2", &search, Some(&default_exts), is_file),
        Some(dotted_exe)
    );
    assert_eq!(
        find_in_path_with_exts(
            npx_cmd.to_str().expect("utf8 path"),
            OsStr::new(""),
            Some(&default_exts),
            is_file,
        ),
        Some(npx_cmd)
    );
    // 显式指向无扩展名 shim 时，仍自动按 PATHEXT 解析到 `.cmd`。
    assert_eq!(
        resolve_candidate_with_exts(&shim, Some(&default_exts), is_file),
        Some(npm_dir.join("npx.cmd"))
    );
    assert!(has_windows_executable_ext(&upper_exe));
    assert!(!has_windows_executable_ext(&shim));

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[cfg(unix)]
#[test]
fn colon_in_extra_dir_does_not_wipe_other_augmented_paths() -> std::io::Result<()> {
    let root = std::env::temp_dir().join(format!("mesh-path-colon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let bad_mise = root.join("mise:bad");
    let good_asdf = root.join("asdf-ok");
    std::fs::create_dir_all(home.join(".local/bin"))?;
    std::fs::create_dir_all(bad_mise.join("shims"))?;
    std::fs::create_dir_all(good_asdf.join("shims"))?;

    let merged = augment_path_with_env(
        None,
        Some(&home),
        Some(bad_mise.as_os_str()),
        Some(good_asdf.as_os_str()),
        true,
    )
    .expect("含冒号的补全目录应被跳过而不清空其余补全路径");
    let dirs: Vec<_> = std::env::split_paths(&merged).collect();
    assert!(dirs.contains(&home.join(".local/bin")));
    assert!(dirs.contains(&PathBuf::from("/usr/bin")));
    assert!(dirs.contains(&PathBuf::from("/bin")));
    assert!(dirs.contains(&good_asdf.join("shims")));
    assert!(!dirs.contains(&bad_mise.join("shims")));

    // HOME 自身包含冒号时，也必须保留系统兜底目录。
    let colon_home = root.join("home:colon");
    std::fs::create_dir_all(colon_home.join(".local/bin"))?;
    let fallback = augment_path_with_env(None, Some(&colon_home), None, None, true)
        .expect("HOME 含冒号时仍应保留 /usr/bin 与 /bin");
    let fallback_dirs: Vec<_> = std::env::split_paths(&fallback).collect();
    assert!(fallback_dirs.contains(&PathBuf::from("/usr/bin")));
    assert!(fallback_dirs.contains(&PathBuf::from("/bin")));

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn latest_nvm_node_bin_ranks_stable_above_prerelease_of_same_version() -> std::io::Result<()> {
    let root = std::env::temp_dir().join(format!("mesh-nvm-semver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let node_root = root.join(".nvm/versions/node");
    for ver in [
        "v22.14.0-alpha.1",
        "v22.14.0-beta.2",
        "v22.14.0-rc.1",
        "v22.14.0-rc.10",
        "v22.14.0",
        "v22.13.9",
        "not-a-version",
    ] {
        std::fs::create_dir_all(node_root.join(ver).join("bin"))?;
    }
    assert_eq!(
        latest_nvm_node_bin(&root),
        Some(node_root.join("v22.14.0/bin"))
    );

    // 仅存在同版本预发布时按 SemVer 比较：rc.10 > rc.2 > rc.1 > beta.2 > alpha.1。
    std::fs::remove_dir_all(node_root.join("v22.14.0"))?;
    std::fs::create_dir_all(node_root.join("v22.14.0-rc.2/bin"))?;
    assert_eq!(
        latest_nvm_node_bin(&root),
        Some(node_root.join("v22.14.0-rc.10/bin"))
    );

    // 更高修订号的预发布仍高于较低修订号的正式版。
    std::fs::create_dir_all(node_root.join("v22.14.1-rc.1/bin"))?;
    assert_eq!(
        latest_nvm_node_bin(&root),
        Some(node_root.join("v22.14.1-rc.1/bin"))
    );

    // 严格 SemVer 2.0.0：拒绝多重 `v`、短版本、前导零预发布、空预发布及非法构建元数据。
    for invalid in [
        "vvv99.0.0",
        "v2026",
        "v22.14",
        "v22.14.0.1",
        "v022.14.0",
        "v22.14.0-rc.02",
        "v22.14.0-",
        "v22.14.0-rc..1",
        "v22.14.0+",
        "v22.14.0+bad_meta",
    ] {
        assert_eq!(
            parse_nvm_version(invalid),
            None,
            "应拒绝非法版本: {invalid}"
        );
        std::fs::create_dir_all(node_root.join(invalid).join("bin"))?;
    }
    // 合法构建元数据与单个 0 预发布仍应正常解析。
    assert!(parse_nvm_version("v22.14.1+build.1").is_some());
    assert!(parse_nvm_version("v22.14.1-rc.0").is_some());
    assert_eq!(
        latest_nvm_node_bin(&root),
        Some(node_root.join("v22.14.1-rc.1/bin"))
    );

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[cfg(unix)]
#[test]
fn relative_blank_and_missing_base_path_segments_fall_back_safely() {
    // relative PATH（`.` 与 `./bin`）必须被过滤，不出现在增强后的 PATH 中，也不被 find_in_path_with_exts 探测。
    let rel_path = OsStr::new(".:./bin:relative/dir:   :/nonexistent/mesh-missing-dir");
    let augmented = augment_path(Some(rel_path), None, false).expect("应兜底 Unix 系统目录");
    let dirs: Vec<_> = std::env::split_paths(&augmented).collect();
    assert!(
        dirs.iter().all(|d| d.is_absolute()),
        "不得保留相对路径段: {dirs:?}"
    );
    assert!(dirs.contains(&PathBuf::from("/usr/bin")));
    assert!(dirs.contains(&PathBuf::from("/bin")));
    assert_eq!(find_binary_in_path("sh", &augmented), find_binary("sh"));

    // 纯空白或仅含不存在绝对目录的 PATH 均须兜底 `/usr/bin` 与 `/bin`，保证 `sh` 可查找。
    for raw in ["   ", "\t  \t", "/nonexistent/mesh-missing-dir"] {
        let out = augment_path(Some(OsStr::new(raw)), None, false).expect("应兜底系统目录");
        let out_dirs: Vec<_> = std::env::split_paths(&out).collect();
        assert!(out_dirs.contains(&PathBuf::from("/usr/bin")));
        assert!(out_dirs.contains(&PathBuf::from("/bin")));
    }

    // 即使检查闭包对任意路径返 true，相对目录也不得被探测。
    let probed = std::cell::RefCell::new(Vec::new());
    let found = find_in_path_with_exts("evil", OsStr::new(".:./bin:rel"), None, |p| {
        probed.borrow_mut().push(p.to_path_buf());
        true
    });
    assert_eq!(found, None);
    assert!(
        probed.borrow().is_empty(),
        "相对 PATH 段不得被访问: {:?}",
        probed.borrow()
    );
}

#[cfg(unix)]
#[test]
fn augment_path_dedups_dotdot_segments_and_drops_control_chars() {
    let base = OsStr::new("/usr/bin:/usr/bin/../bin:/usr/./bin:/bad\ndir:/esc\x1bdir:/bin");
    let out = augment_path(Some(base), None, false).expect("应保留合法系统目录");
    let dirs: Vec<_> = std::env::split_paths(&out).collect();
    assert_eq!(
        dirs.iter().filter(|d| *d == Path::new("/usr/bin")).count(),
        1
    );
    assert!(dirs.contains(&PathBuf::from("/bin")));
    assert!(
        dirs.iter().all(|d| !d
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|&b| b < 0x20 || b == 0x7f)),
        "PATH 不得透传控制符: {dirs:?}"
    );
}

#[test]
fn search_path_cache_invalidates_when_tool_dir_created_within_ttl() -> std::io::Result<()> {
    let root = std::env::temp_dir().join(format!("mesh-path-cache-ttl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home)?;
    let cargo_bin = home.join(".cargo/bin");

    let cache = Mutex::new(Vec::new());
    let key = PathCacheKey {
        prefer_local: false,
        base: None,
        home: Some(home.as_os_str().to_os_string()),
        mise_data_dir: None,
        asdf_data_dir: None,
    };
    let t0 = Instant::now();

    let first = search_path_with_cache(&cache, key.clone(), t0).expect("首次构造 PATH");
    assert!(!std::env::split_paths(&first).any(|d| d == cargo_bin));

    // 在 60s TTL 内新建 ~/.cargo/bin，缓存必须立即失效并补齐新目录。
    std::fs::create_dir_all(&cargo_bin)?;
    let second = search_path_with_cache(&cache, key.clone(), t0 + Duration::from_secs(1))
        .expect("创建工具目录后应刷新 PATH");
    assert!(std::env::split_paths(&second).any(|d| d == cargo_bin));

    // 删除该目录后也须在 TTL 内立即失效。
    std::fs::remove_dir_all(&cargo_bin)?;
    let third = search_path_with_cache(&cache, key, t0 + Duration::from_secs(2))
        .expect("删除工具目录后应刷新 PATH");
    assert!(!std::env::split_paths(&third).any(|d| d == cargo_bin));

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
