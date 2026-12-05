//! 自主设计的设备配对码与权限校验模块（占位骨架，由服务端核心子代理落地）。

use mesh_protocol::DeviceLevel;

/// 当前连接的已认证身份。
#[derive(Debug, Clone)]
pub struct Principal {
    pub device_id: String,
    pub level: DeviceLevel,
    pub is_local_admin: bool,
}
