//! 桌面端本机 `mesh-server` 启停控制器（仅桌面端存在，负责拉起、探测与停止本机后台）。

use serde::Serialize;

use crate::HostTargetDto;

/// 本机后台状态返回给前端的结构。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDaemonStatus {
    pub supported: bool,
    pub running: bool,
    pub ws_url: Option<String>,
    pub node_name: Option<String>,
}

/// 本机守护进程管理器（由前端与桌面壳子代理完整落地子进程探测与启停逻辑）。
#[derive(Debug, Default)]
pub struct LocalDaemonManager;

impl LocalDaemonManager {
    pub fn new() -> Self {
        Self
    }

    pub async fn status(&self) -> LocalDaemonStatus {
        LocalDaemonStatus {
            supported: true,
            running: false,
            ws_url: None,
            node_name: None,
        }
    }

    pub async fn start(&self) -> Result<HostTargetDto, String> {
        Err("本机后台启动逻辑尚未实现".into())
    }

    pub async fn stop(&self) -> Result<(), String> {
        Ok(())
    }
}
