//! 移动端壳本地预览入口（正式 Android / iOS 打包走 `lib.rs` 的 `mobile_entry_point`）。

fn main() {
    mesh_mobile_lib::run();
}
