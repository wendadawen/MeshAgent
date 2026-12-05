//! 本机设备名：作为 Link 配对时的默认名称（macOS 取「关于本机」里的电脑名）。

pub fn device_name() -> String {
    computer_name()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "MeshAgent Link".to_owned())
}

/// GUI 拉起的进程没有 `HOSTNAME` 环境变量，macOS 需向系统查询电脑名。
#[cfg(target_os = "macos")]
fn computer_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn computer_name() -> Option<String> {
    std::fs::read_to_string("/etc/hostname").ok()
}
