//! 第 5 期工作区与用量排行协议模型（文件、Git 提交图、远程 PTY 终端、后台任务、网页代理/CDP 与会话排行）。

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::model::ProviderKind;

/// 工作区目录树条目（路径一律相对会话根目录，严格防越界）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FileEntry {
    pub name: String,
    /// 相对会话根目录的正斜杠路径（如 `src/main.rs`）。
    pub path: String,
    pub is_dir: bool,
    #[ts(type = "number")]
    pub size: u64,
}

/// 工作区源码/文本只读预览载荷（超大文件自动截断，二进制文件安全标记不传乱码）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FileContent {
    pub path: String,
    pub content: String,
    pub truncated: bool,
    pub binary: bool,
    pub total_lines: u32,
    #[ts(type = "number")]
    pub size: u64,
}

/// 工作区文件名或内容搜索命中项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FileSearchMatch {
    pub path: String,
    /// 内容搜索时返回 1-based 行号；文件名搜索时为空。
    pub line: Option<u32>,
    /// 内容搜索命中的单行预览片段。
    pub preview: Option<String>,
}

/// Git 分支简要信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitBranchInfo {
    pub name: String,
    pub current: bool,
    pub head_sha: String,
}

/// Git 提交图单个节点（按拓扑顺序返回，含父提交列表与分支/标签引用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitCommitInfo {
    pub sha: String,
    pub short_sha: String,
    pub parents: Vec<String>,
    pub author: String,
    #[ts(type = "number")]
    pub timestamp: i64,
    pub message: String,
    pub refs: Vec<String>,
}

/// 单次提交改动的文件统计项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitFileChange {
    pub path: String,
    /// 变更状态标识（如 `M` / `A` / `D` / `R`）。
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
}

/// 单次提交详情与有界 diff 原文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitCommitDetail {
    pub sha: String,
    pub author: String,
    #[ts(type = "number")]
    pub timestamp: i64,
    pub message: String,
    pub files: Vec<GitFileChange>,
    pub diff: String,
    pub truncated: bool,
}

/// 会话隔离的远程 PTY 终端元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TerminalInfo {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub cols: u16,
    pub rows: u16,
    pub exited: bool,
    pub exit_code: Option<i32>,
    #[ts(type = "number")]
    pub created_at: i64,
}

/// 会话级后台长任务（开发服务器、watch、测试脚本等）状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct BgTaskInfo {
    pub id: String,
    pub session_id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub running: bool,
    pub exit_code: Option<i32>,
    #[ts(type = "number")]
    pub started_at: i64,
    #[ts(type = "number | null")]
    pub finished_at: Option<i64>,
}

/// Hub 本机开发端口代理抓取的 HTTP 响应（严格限定 loopback，防 SSRF）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebProxyResponse {
    pub status: u16,
    pub content_type: String,
    /// UTF-8 HTML/文本或经 Base64 编码的二进制响应体。
    pub body: String,
    pub is_base64: bool,
    pub final_url: String,
}

/// Hub 本机 CDP 浏览器可附着页面目标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CdpTargetInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub ws_url: String,
}

/// 网页标签 CDP 远程键鼠输入事件（人与 Agent 同屏无锁协作）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebCdpInputEvent {
    Click {
        x: i32,
        y: i32,
        button: String,
    },
    Wheel {
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
    },
    Key {
        key: String,
    },
    Text {
        text: String,
    },
}

/// 网页标签 CDP 导航动作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebCdpNavAction {
    Goto { url: String },
    Back,
    Reload,
}

/// 按会话聚合的近 N 天花费与 Token 排行项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionUsageRank {
    pub session_id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub cache_read_tokens: u64,
    pub turns: u32,
    #[ts(type = "number")]
    pub cost_usd_micros: u64,
}
