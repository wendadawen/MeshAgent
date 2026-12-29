//! 桌面核心本地系统指令单元测试（路径校验、UNC/越界拦截、Windows 参数与外链校验）。

use super::{
    canonicalize_within, escapes_root_lexically, format_windows_explorer_arg,
    is_windows_unc_or_device_path, normalized_abs_within, should_reveal_in_finder,
    strip_windows_verbatim_str, validate_external_url, windows_system_binary_path,
};
use mesh_protocol::ErrorCode;
use std::path::Path;

#[test]
fn macos_open_reveals_files_and_executable_bundles() {
    assert!(should_reveal_in_finder(Path::new("/tmp/a.log"), true));
    for ext in [
        "app", "APP", "pkg", "mpkg", "workflow", "scptd", "action", "prefPane", "saver", "appex",
        "plugin", "bundle",
    ] {
        let p = format!("/tmp/Evil.{ext}");
        assert!(should_reveal_in_finder(Path::new(&p), false), "{p}");
    }
    assert!(!should_reveal_in_finder(Path::new("/tmp/logs"), false));
}

#[test]
fn strips_windows_verbatim_and_formats_explorer_select_arg() {
    for (raw, expected) in [
        (
            r"\\?\UNC\server\share\dir\file.rs",
            r"\\server\share\dir\file.rs",
        ),
        (r"\\?\C:\Users\dev\project", r"C:\Users\dev\project"),
        ("/tmp/a/b", "/tmp/a/b"),
    ] {
        assert_eq!(strip_windows_verbatim_str(raw), expected, "raw={raw}");
    }
    // 长度 >= 260 或含尾随空格/点号段时必须保留 \\?\ 前缀。
    let long_path = format!(r"\\?\C:\{}", "a".repeat(260));
    assert_eq!(strip_windows_verbatim_str(&long_path), long_path);
    let trailing_space = r"\\?\C:\Users\dev\foo ";
    assert_eq!(strip_windows_verbatim_str(trailing_space), trailing_space);
    let trailing_dot = r"\\?\C:\Users\dev\foo.\bar";
    assert_eq!(strip_windows_verbatim_str(trailing_dot), trailing_dot);

    // explorer.exe 参数单参数格式化（含目录 ,/= 防劈裂与根盘符反斜杠转义）及引号/控制字符拦截。
    assert_eq!(
        format_windows_explorer_arg(r"\\?\C:\My Dir\file.rs", true).as_deref(),
        Some(r#"/select,"C:\My Dir\file.rs""#)
    );
    assert_eq!(
        format_windows_explorer_arg(r"\\?\C:\Users\dev\a,b=c", false).as_deref(),
        Some(r#""C:\Users\dev\a,b=c""#)
    );
    assert_eq!(
        format_windows_explorer_arg(r"\\?\C:\", false).as_deref(),
        Some(r#""C:\\""#)
    );
    assert_eq!(
        format_windows_explorer_arg(r#"C:\bad"quote.rs"#, true),
        None
    );
    assert_eq!(format_windows_explorer_arg(r#"C:\bad"dir"#, false), None);
    assert_eq!(format_windows_explorer_arg("C:\\bad\0null.rs", true), None);
    assert_eq!(format_windows_explorer_arg("C:\\bad\0null", false), None);

    // Windows 系统二进制绝对路径解析与非法 %SystemRoot% 回退。
    assert_eq!(
        windows_system_binary_path(Some(r"D:\Windows\"), "explorer.exe"),
        r"D:\Windows\explorer.exe"
    );
    assert_eq!(
        windows_system_binary_path(Some(r"D:\Windows"), r"System32\rundll32.exe"),
        r"D:\Windows\System32\rundll32.exe"
    );
    for bad in [None, Some(""), Some("   "), Some(r".\fake"), Some("bad\0")] {
        assert_eq!(
            windows_system_binary_path(bad, r"System32\rundll32.exe"),
            r"C:\Windows\System32\rundll32.exe"
        );
    }
}

#[test]
fn validate_external_url_blocks_bidi_and_bare_at() {
    assert!(validate_external_url("https://example.com/docs").is_ok());
    assert!(validate_external_url("http://127.0.0.1:8080/a").is_ok());
    assert!(validate_external_url("https://example.com/\u{202e}fdp.exe").is_err());
    assert!(validate_external_url("https://@example.com/").is_err());
    assert!(validate_external_url("file:///etc/passwd").is_err());
}

#[test]
fn canonicalize_within_blocks_unc_device_and_lexical_escape() -> std::io::Result<()> {
    for bad in [
        r"\\server\share\file",
        "//server/share/file",
        r"\\?\UNC\server\share",
        r"//?/UNC/server/share",
        r"\\?\GLOBALROOT\Device\Harddisk0",
        r"\\.\pipe\mesh",
        r"\\.\C:\foo",
        r"\/server\share",
        r"/\server/share",
    ] {
        assert!(is_windows_unc_or_device_path(bad), "bad={bad}");
    }
    for ok in [
        "/tmp/a/b",
        "///tmp/a/b",
        r"C:\Users\dev",
        r"\\?\C:\Users\dev",
        r"//?/D:/workspace",
    ] {
        assert!(!is_windows_unc_or_device_path(ok), "ok={ok}");
    }

    // 词法归一化：Windows 盘符/段大小写不敏感与 \\?\ 剥离，POSIX /// 等价 /，绝对路径含 .. 拦截。
    assert!(normalized_abs_within(
        r"C:\Users\Dev\Mesh",
        r"\\?\c:\users\dev\mesh\sub\..\ok.rs",
        true
    ));
    assert!(!normalized_abs_within(
        r"\\?\C:\Users\Dev\Mesh",
        r"\\?\C:\Users\Dev\Mesh\..\..\Windows\System32\cmd.exe",
        true
    ));
    assert!(normalized_abs_within("/tmp/mesh", "///tmp/mesh/a", false));
    assert!(!normalized_abs_within(
        "/tmp/mesh",
        "/tmp/mesh/../../../etc/nonexistent",
        false
    ));
    // 直接验证 escapes_root_lexically：放行合法 \\?\C:\root\file，拦截 \\?\C:foo 与 \Windows\nonexistent。
    assert!(!escapes_root_lexically(
        Path::new(r"C:\root"),
        Path::new(r"\\?\C:\root"),
        Path::new(r"\\?\C:\root\file")
    ));
    assert!(escapes_root_lexically(
        Path::new(r"C:\root"),
        Path::new(r"\\?\C:\root"),
        Path::new(r"\\?\C:foo")
    ));
    assert!(escapes_root_lexically(
        Path::new(r"C:\root"),
        Path::new(r"\\?\C:\root"),
        Path::new(r"\Windows\nonexistent")
    ));

    let dir = tempfile::tempdir()?;
    let spaced = dir.path().join("foo ");
    std::fs::write(&spaced, b"ok")?;
    let (canon_root, canon_target) = canonicalize_within(
        dir.path(),
        Some(Path::new("foo ")),
        ErrorCode::Workspace,
        "root",
        ErrorCode::PathNotFound,
        "forbidden",
    )
    .map_err(|err| std::io::Error::other(err.detail))?;
    assert_eq!(canon_target, canon_root.join("foo "));

    let abs_escape = format!(
        "{}/../../../etc/nonexistent-mesh-probe",
        dir.path().display()
    );
    let abs_sibling = format!("{}/../sibling-nonexistent-probe", dir.path().display());
    for escaped in [
        r"\\server\share\x",
        "//server/share/x",
        r"\\?\UNC\server\share\x",
        r"\\.\pipe\test",
        "C:foo",
        r"C:..\secret",
        "C:",
        "  C:foo",
        r"\Windows\nonexistent",
        r"  \Windows\nonexistent",
        "/etc/nonexistent-mesh-probe",
        "../../etc/nonexistent-mesh-probe",
        abs_escape.as_str(),
        abs_sibling.as_str(),
    ] {
        let err = canonicalize_within(
            dir.path(),
            Some(Path::new(escaped)),
            ErrorCode::Workspace,
            "root",
            ErrorCode::PathNotFound,
            "forbidden",
        )
        .expect_err("应前置拦截 UNC/设备/越界路径并返回 Forbidden");
        assert_eq!(err.code, ErrorCode::Forbidden, "escaped={escaped}");
    }
    Ok(())
}
