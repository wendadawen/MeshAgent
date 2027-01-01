//! 仓库夹具只使用临时仓库配置，不继承调用者的 Git 环境与签名、换行设置。

use std::path::Path;
use std::process::Command;

pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(dir)
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=false"])
        .args(["-c", "user.name=Test", "-c", "user.email=test@local"]);
    cmd
}

pub fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = command(dir)
        .args(args)
        .output()
        .map_err(|err| format!("执行 git {args:?} 失败: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}
