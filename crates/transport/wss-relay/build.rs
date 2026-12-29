//! 编译期从根 `Cargo.toml` 注入 `MESHAGENT_BUILD_VERSION`。

include!("../../build_version.rs");

fn main() {
    emit_workspace_version("../../../Cargo.toml", "../../build_version.rs");
}
