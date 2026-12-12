//! 会话回归共用一个入口。需要改 HOME、PATH 或 CLI 的用例仍在独立进程中运行。

#[path = "../common/mod.rs"]
mod common;

const DRIVERS: mesh_server::DriverSet = mesh_server::DriverSet::NativeAndMock;

mod background_path;
mod codex_ownership;
mod cursor_continuity;
mod execution_scope;
mod history_access;
mod native_profiles;
mod native_steer;

// libtest 的 --exact 写错名称也会以 0 退出，必须核对确有一个用例通过。
#[cfg(unix)]
async fn run_worker(
    case: &str,
    limit: std::time::Duration,
    command: &mut tokio::process::Command,
) -> Result<(), Box<dyn std::error::Error>> {
    let out = tokio::time::timeout(
        limit,
        command
            .args(["--exact", case, "--nocapture", "--format=pretty"])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "隔离进程未成功执行 {case}：{}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
