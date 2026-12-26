//! 编译期从根 `Cargo.toml` 读取 `[workspace.metadata.meshagent].version` 并注入 `MESHAGENT_BUILD_VERSION`，
//! 保证 `mesh-wss-relay --version` 与全仓发版版本号单一真源一致。

use std::io::ErrorKind;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../../Cargo.toml");

    let root_cargo = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .as_deref()
        .and_then(|dir| dir.parent())
        .and_then(|dir| dir.parent())
        .and_then(|dir| dir.parent())
        .map(|root| root.join("Cargo.toml"));

    let version = match root_cargo.as_deref() {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(manifest) => match parse_workspace_release_version(&manifest) {
                Some(ver) => ver,
                None => {
                    eprintln!(
                        "无法从 {} 解析 [workspace.metadata.meshagent].version",
                        path.display()
                    );
                    std::process::exit(1);
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => fallback_pkg_version(),
            Err(err) => {
                eprintln!("读取根 Cargo.toml（{}）失败: {err}", path.display());
                std::process::exit(1);
            }
        },
        None => fallback_pkg_version(),
    };

    println!("cargo:rustc-env=MESHAGENT_BUILD_VERSION={version}");
}

fn fallback_pkg_version() -> String {
    std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned())
}

fn parse_workspace_release_version(manifest: &str) -> Option<String> {
    let mut in_target = false;
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|s| s.split('#').next())
            .map(str::trim)
            .and_then(|s| s.strip_suffix(']'))
        {
            in_target = section == "workspace.metadata.meshagent";
            continue;
        }
        if in_target
            && let Some((key, val)) = line.split_once('=')
            && key.trim() == "version"
        {
            let val = val.split('#').next().unwrap_or("").trim();
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
            let ver = unquoted.trim();
            return (!ver.is_empty()).then(|| ver.to_owned());
        }
    }
    None
}
