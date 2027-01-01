//! 编译期从根 `Cargo.toml` 注入 `MESHAGENT_BUILD_VERSION`。

include!("../build_version.rs");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    emit_workspace_version("../../Cargo.toml", "../build_version.rs");
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../clients/desktop/package.json"))?;
    let lock: serde_json::Value =
        serde_json::from_str(include_str!("../../clients/package-lock.json"))?;
    let version = manifest["dependencies"]["@playwright/mcp"]
        .as_str()
        .ok_or("未设置浏览器工具版本")?;
    if lock["packages"]["node_modules/@playwright/mcp"]["version"] != version {
        return Err("浏览器工具必须与锁文件中的精确版本一致".into());
    }
    println!("cargo:rustc-env=PLAYWRIGHT_MCP_VERSION={version}");
    Ok(())
}
