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

/// 工作区文件只读预览载荷（超大文本自动截断，图片与 PDF 按预览上限返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FileContent {
    pub path: String,
    pub content: String,
    pub truncated: bool,
    pub binary: bool,
    pub total_lines: u32,
    #[ts(type = "number")]
    pub size: u64,
    /// 图片等可渲染二进制文件的 MIME 类型（如 `image/png`、`image/svg+xml`）。
    #[serde(default)]
    pub mime_type: Option<String>,
    /// 图片文件的 Base64 编码字节（仅在体积合规时下发）。
    #[serde(default)]
    pub data_base64: Option<String>,
    // 仅管理员预览需单独授权的外部文件时返回其共享状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub shared_with_write: Option<bool>,
}

/// 原始文件的有界分片。revision 在整个下载期间必须一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct FileChunk {
    pub file_name: String,
    pub mime_type: String,
    #[ts(type = "number")]
    pub size: u64,
    pub revision: String,
    #[ts(type = "number")]
    pub offset: u64,
    pub data_base64: String,
}

/// Hub 浏览器下载状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WebDownloadStatus {
    Downloading,
    Completed,
    Canceled,
}

/// 浏览器通过自身登录态取得的附件。文件 ID 仅在所属根会话内有效。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebDownloadInfo {
    pub id: String,
    pub file_name: String,
    #[ts(type = "number")]
    pub received_bytes: u64,
    #[ts(type = "number")]
    pub total_bytes: u64,
    pub status: WebDownloadStatus,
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

/// Git 分支简要信息（含本地与远程分支，以及相对上游的领先/落后提交数）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitBranchInfo {
    pub name: String,
    pub current: bool,
    pub head_sha: String,
    #[serde(default)]
    pub remote: bool,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
}

/// 工作区未提交改动条目（供 Git 标签只读列表与点击查看 diff）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitStatusFile {
    pub path: String,
    /// 变更状态标识（如 `M` / `A` / `D` / `R` / `?`）。
    pub status: String,
    pub staged: bool,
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

/// 当前会话关联的真实操作系统进程树节点（Agent CLI 及其派生子进程、该会话终端子进程）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    /// 来源类别：`"agent"` 或 `"terminal"`。
    pub source: String,
    pub command: String,
    /// CPU 占用（单位 0.1%，如 `125` 表示 `12.5%`）。
    pub cpu_percent_tenths: u32,
    #[ts(type = "number")]
    pub memory_bytes: u64,
    pub elapsed: String,
    /// 是否为 Agent 主进程或终端根壳进程（禁止直接通过子进程终止按钮误杀）。
    pub is_root: bool,
}

/// Hub 宿主机真实浏览器实况状态（自动发现已有调试浏览器或按需拉起本机 Chrome）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebBrowserInfo {
    pub port: u16,
    pub cdp_url: String,
    pub browser_name: String,
    pub managed: bool,
    pub targets: Vec<CdpTargetInfo>,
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
    MouseDown {
        x: i32,
        y: i32,
        button: String,
        click_count: u8,
    },
    MouseMove {
        x: i32,
        y: i32,
        buttons: u8,
    },
    MouseUp {
        x: i32,
        y: i32,
        button: String,
        click_count: u8,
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
    Shortcut {
        key: String,
        modifiers: u8,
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
    Forward,
    Reload,
}

/// 托管后台任务类型（后台命令或定时唤醒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum BgTaskKind {
    Command,
    Timer,
}

/// 托管后台任务运行态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum BgTaskStatus {
    Running,
    Completed,
    Failed,
    Stopped,
}

/// 单个 Hub 托管后台任务 / 定时唤醒快照（展示在「进程」标签页，结束时自动唤醒对应会话）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct BgTaskInfo {
    pub id: String,
    pub name: String,
    pub kind: BgTaskKind,
    /// 命令正文或定时唤醒提示语。
    pub command: String,
    pub status: BgTaskStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    #[ts(type = "number")]
    pub started_at: i64,
    #[ts(type = "number | null")]
    pub finished_at: Option<i64>,
    #[ts(type = "number | null")]
    pub fire_at: Option<i64>,
    pub log_preview: String,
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
