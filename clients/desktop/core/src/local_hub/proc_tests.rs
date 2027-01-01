//! 同机 Hub 发现文件读取、监听地址归一、可执行路径查找与 PID 身份缓存单元测试。

use super::{ServerFile, normalize_listen_addr};

#[test]
fn websocket_host_handles_case_query_fragment_and_userinfo() {
    assert_eq!(
        super::websocket_host("WS://127.0.0.1:8080/ws"),
        Some("127.0.0.1:8080".into())
    );
    assert_eq!(
        super::websocket_host("WSS://user:pass@127.0.0.1:8443?token=abc#frag"),
        Some("127.0.0.1:8443".into())
    );
    assert_eq!(
        super::websocket_host("ws://127.0.0.1:9000#onlyfrag"),
        Some("127.0.0.1:9000".into())
    );
    assert_eq!(
        super::websocket_host("ws://[::1]:9000?a=1"),
        Some("[::1]:9000".into())
    );
    assert_eq!(super::websocket_host("ws://user@"), None);
    assert_eq!(super::websocket_host("http://127.0.0.1:80"), None);
}

#[tokio::test]
async fn read_pairing_code_and_server_reject_symlinks_and_oversized_files() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let outside = tempfile::tempdir().map_err(|e| e.to_string())?;
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOPSECRET").map_err(|e| e.to_string())?;

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, dir.path().join(super::PAIRING_FILE))
            .map_err(|e| e.to_string())?;
        assert_eq!(super::read_pairing_code(dir.path()).await, None);
        std::fs::remove_file(dir.path().join(super::PAIRING_FILE)).map_err(|e| e.to_string())?;

        std::os::unix::fs::symlink(&secret, dir.path().join("server.json"))
            .map_err(|e| e.to_string())?;
        assert!(matches!(
            super::read_server_state(dir.path()).await,
            super::ServerRead::Corrupt
        ));
        std::fs::remove_file(dir.path().join("server.json")).map_err(|e| e.to_string())?;
    }

    let huge_code = "A".repeat(super::MAX_PAIRING_CODE_BYTES as usize + 10);
    std::fs::write(dir.path().join(super::PAIRING_FILE), huge_code).map_err(|e| e.to_string())?;
    assert_eq!(super::read_pairing_code(dir.path()).await, None);

    std::fs::write(dir.path().join(super::PAIRING_FILE), " 123456 \n")
        .map_err(|e| e.to_string())?;
    assert_eq!(
        super::read_pairing_code(dir.path()).await,
        Some("123456".into())
    );

    let huge_json = format!(
        r#"{{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1","pid":1,"pad":"{}"}}"#,
        "x".repeat(super::MAX_SERVER_JSON_BYTES as usize + 10)
    );
    std::fs::write(dir.path().join("server.json"), huge_json).map_err(|e| e.to_string())?;
    assert!(matches!(
        super::read_server_state(dir.path()).await,
        super::ServerRead::Corrupt
    ));

    std::fs::write(dir.path().join("server.json"), "{broken").map_err(|e| e.to_string())?;
    assert!(matches!(
        super::read_server_state(dir.path()).await,
        super::ServerRead::Corrupt
    ));
    Ok(())
}

#[test]
fn maps_wildcard_addresses_to_loopback() {
    assert_eq!(normalize_listen_addr("0.0.0.0:9"), "127.0.0.1:9");
    assert_eq!(normalize_listen_addr("[::]:9"), "[::1]:9");
    assert_eq!(normalize_listen_addr("127.0.0.1:9"), "127.0.0.1:9");
}

#[test]
fn server_file_requires_pid() -> Result<(), String> {
    let without_pid = serde_json::from_str::<ServerFile>(
        r#"{"ws_url":"ws://127.0.0.1:9/ws","listen_addr":"127.0.0.1:9"}"#,
    );
    assert!(without_pid.is_err());

    let with_pid: ServerFile = serde_json::from_str(
        r#"{"ws_url":"ws://127.0.0.1:9/ws","listen_addr":"127.0.0.1:9","pid":4242}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(with_pid.pid, 4242);
    Ok(())
}

#[cfg(unix)]
#[test]
fn executable_check_requires_execute_bit_on_unix() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let plain = dir.path().join("plain-mesh-server");
    std::fs::write(&plain, b"#!/bin/sh\n").map_err(|e| e.to_string())?;
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| e.to_string())?;
    assert!(!super::is_executable_file(&plain));
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    assert!(super::is_executable_file(&plain));

    let bin = dir.path().join(super::server_file_name());
    std::fs::write(&bin, b"#!/bin/sh\n").map_err(|e| e.to_string())?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    let bad = std::env::join_paths([
        std::path::Path::new(""),
        std::path::Path::new("rel/bin"),
        std::path::Path::new(r"\\server\share\bin"),
    ])
    .map_err(|e| e.to_string())?;
    assert_eq!(super::path_binary_in(Some(bad.as_os_str())), None);
    let good = std::env::join_paths([std::path::Path::new("rel/bin"), dir.path()])
        .map_err(|e| e.to_string())?;
    assert_eq!(super::path_binary_in(Some(good.as_os_str())), Some(bin));
    for bad_target in ["", "rel/target", r"\\server\target"] {
        assert_eq!(
            super::cargo_debug_binary_in(Some(std::ffi::OsStr::new(bad_target))),
            None
        );
    }
    Ok(())
}

#[tokio::test]
async fn is_ready_rejects_stale_and_unrelated_alive_pid_and_waits_port_release()
-> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let server_json = dir.path().join("server.json");

    let stale = format!(r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":99999999}}"#);
    std::fs::write(&server_json, stale).map_err(|e| e.to_string())?;
    assert!(!super::is_ready(dir.path(), None, None).await);

    let alive = format!(
        r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":{}}}"#,
        std::process::id()
    );
    std::fs::write(&server_json, alive).map_err(|e| e.to_string())?;
    assert!(!super::is_ready(dir.path(), None, None).await);

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    assert!(super::is_ready(dir.path(), Some(&current_exe), None).await);
    assert!(super::is_ready(dir.path(), None, Some(std::process::id())).await);

    // 验证已核验身份命中缓存，端口断开后立即驱逐缓存。
    let stamp = super::read_server_file_stamp(dir.path())
        .await
        .ok_or("missing stamp")?;
    assert!(super::super::stop::is_pid_verified_cached(
        std::process::id(),
        stamp,
        Some(&current_exe),
        None
    ));

    let addr_str = addr.to_string();
    assert!(
        !super::wait_port_released(&addr_str, std::time::Duration::from_millis(80)).await,
        "端口仍被监听时必须返回 false"
    );
    drop(listener);
    assert!(
        super::wait_port_released(&addr_str, std::time::Duration::from_secs(1)).await,
        "监听释放后应返回 true"
    );
    assert!(!super::is_ready(dir.path(), Some(&current_exe), None).await);
    assert!(!super::super::stop::is_pid_verified_cached(
        std::process::id(),
        stamp,
        Some(&current_exe),
        None
    ));
    Ok(())
}
