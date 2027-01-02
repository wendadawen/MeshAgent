//! 工作区协议模型：文件、Git、后台任务和网页。

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

/// 工作区目录树条目（路径一律相对会话根目录，严格防越界）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct FileEntry {
    pub name: String,
    /// 相对会话根目录的正斜杠路径（如 `src/main.rs`）。
    pub path: String,
    pub is_dir: bool,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub size: u64,
    /// Git 变更状态（文件直出或目录子树冒泡聚合）：`"M"` / `"A"` / `"U"` / `"R"` / `"D"` / `"C"`，无改动时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub git_status: Option<String>,
    /// 是否命中 `.gitignore` 忽略规则（用于目录树置灰降噪）。
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub git_ignored: bool,
    /// 当文件仅存在暂存区改动（无工作区未暂存修改）时为 true，供单文件预览直切 Diff 精准选择对比基准。
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub git_staged: bool,
    /// 相对 Git 仓库根目录的路径（仅当会话根目录位于仓库子目录且条目存在改动时下发，供预览页直查 Diff）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub git_path: Option<String>,
}

/// 工作区文件只读预览载荷（超大文本自动截断，图片与 PDF 按预览上限返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct FileContent {
    pub path: String,
    pub content: String,
    pub truncated: bool,
    pub binary: bool,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub size: u64,
    /// 图片等可渲染二进制文件的 MIME 类型（如 `image/png`、`image/svg+xml`）。
    #[serde(default)]
    pub mime_type: Option<String>,
    /// 图片文件的 Base64 编码字节（仅在体积合规时下发）。
    #[serde(default)]
    pub data_base64: Option<String>,
    /// Git 变更状态（仅工作区内已跟踪改动或未跟踪文件下发），避免前端依赖目录树展开缓存。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub git_status: Option<String>,
    /// 当文件仅存在暂存区改动（无工作区未暂存修改）时为 true。
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub git_staged: bool,
    /// 相对 Git 仓库根目录的路径（仅会话位于仓库子目录且文件在当前仓库内时下发）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub git_path: Option<String>,
}

/// 原始文件的有界分片。revision 在整个下载期间必须一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct FileChunk {
    pub file_name: String,
    pub mime_type: String,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub size: u64,
    pub revision: String,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub offset: u64,
    pub data_base64: String,
}

/// 文件某一版本从 `start` 起的连续若干行；`total`、`size` 是整个文件的行数与字节数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct FileLines {
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub start: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub total: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub size: u64,
    pub lines: Vec<String>,
    /// 首行长过单段上限，只给了开头。
    pub clipped: bool,
}

/// 工作区文件名或内容搜索命中项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct FileSearchMatch {
    pub path: String,
    /// 内容搜索时返回 1-based 行号；文件名搜索时为空。
    pub line: Option<u32>,
    /// 内容搜索命中的单行预览片段。
    pub preview: Option<String>,
}

/// Git 分支简要信息（含本地与远程分支，以及相对上游的领先/落后提交数）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitBranchInfo {
    pub name: String,
    pub current: bool,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub remote: bool,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub ahead: u32,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub behind: u32,
    /// 上游分支名；没有上游或上游已删除时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub upstream: Option<String>,
}

/// 工作区未提交改动条目（供 Git 标签只读列表与点击查看 diff）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitStatusFile {
    pub path: String,
    /// 变更状态标识（如 `M` / `A` / `D` / `R` / `?`）。
    pub status: String,
    pub staged: bool,
    /// 这一侧的增删行数；二进制文件两项都为 0。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    #[cfg_attr(test, ts(as = "Option<u32>", optional))]
    pub additions: u32,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    #[cfg_attr(test, ts(as = "Option<u32>", optional))]
    pub deletions: u32,
}

/// Git 提交图单个节点（按拓扑顺序返回，含父提交列表与分支/标签引用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitCommitInfo {
    pub sha: String,
    pub short_sha: String,
    pub parents: Vec<String>,
    pub author: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub timestamp: i64,
    pub message: String,
    pub refs: Vec<String>,
    /// 任何远端分支都到不了它，即还没有推送。
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub unpushed: bool,
}

/// 单次提交改动的文件统计项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitFileChange {
    pub path: String,
    /// 变更状态标识（如 `M` / `A` / `D` / `R`）。
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
}

/// 单文件或工作区 Diff 查询范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum GitDiffScope {
    /// 工作区未暂存改动（含未跟踪新文件预览）。
    #[default]
    Unstaged,
    /// 暂存区改动（`git diff --cached`）。
    Staged,
    /// 相对 `HEAD` 的全部未提交改动（合并暂存与未暂存）。
    Head,
    /// 仅查看本轮区间，无有效锚点时不返回其他改动。
    Turn,
    /// 自动选择：优先未提交改动（双侧均有改动时看相对 `HEAD` 总变更），无未提交改动时回落回合提交区间或该文件最近一次提交。
    Auto,
}

/// `WorkspaceGitDiff` 实际命中的差异来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum GitDiffSource {
    #[default]
    Empty,
    Unstaged,
    Staged,
    Head,
    /// 来自本轮记录的提交范围（`base_sha..head_sha` 或首提交 `head_sha`）。
    TurnCommit,
    /// 工作区无未提交改动且无回合区间时，回退命中该文件最近一次提交。
    LastCommit,
}

/// Diff 命中已提交记录时的提交摘要，供顶栏展示与一键跳转至 Git 提交详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitDiffCommitRef {
    pub sha: String,
    pub short_sha: String,
    pub message: String,
    /// 当区间包含多笔提交时记录起点短哈希，便于展示 `base..head`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub base_short_sha: Option<String>,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub commit_count: u32,
}

/// 单次提交详情与有界 diff 原文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitCommitDetail {
    pub sha: String,
    pub author: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub timestamp: i64,
    pub message: String,
    pub files: Vec<GitFileChange>,
    pub diff: String,
    pub truncated: bool,
}

/// 当前分支相对基线分支（切出点 `merge-base` 至当前工作区）的总体净改动。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct GitCompare {
    pub current_branch: Option<String>,
    /// 实际对比的基线分支名（手动指定或自动探测切出分支）。
    pub base_ref: Option<String>,
    /// 当前分支比基线多出的提交数。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub commit_count: u32,
    /// 基线上有而当前分支没有的提交数。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub behind_count: u32,
    /// 按文件聚合的净改动清单（含已提交、暂存、未暂存与未跟踪新文件）。
    pub files: Vec<GitFileChange>,
    /// 有界 unified diff（按需返回单文件或全量净改动）。
    pub diff: String,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub note: Option<String>,
}

/// 当前会话的进程树节点。CPU 占用以 0.1% 为单位；is_root 标识不可由子进程按钮终止的 Agent 主进程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct SessionProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,
    pub cpu_percent_tenths: u32,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub memory_bytes: u64,
    pub elapsed: String,
    pub is_root: bool,
    /// 该进程当前正在监听的本机 TCP 端口列表（升序去重，仅按需查询会话进程树时采集）。
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<Vec<u16>>", optional))]
    pub listening_ports: Vec<u16>,
}

/// 托管后台任务类型（后台命令或定时唤醒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum BgTaskKind {
    Command,
    Timer,
}

/// 托管后台任务运行态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum BgTaskStatus {
    Running,
    Pending,
    Completed,
    Failed,
    Stopped,
}

/// 单个 Hub 托管后台任务 / 定时唤醒快照（展示在「进程」标签页，结束时自动唤醒对应会话）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct BgTaskInfo {
    pub id: String,
    pub name: String,
    pub kind: BgTaskKind,
    /// 命令正文或定时唤醒提示语。
    pub command: String,
    pub status: BgTaskStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    #[cfg_attr(test, ts(type = "number"))]
    pub started_at: i64,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub finished_at: Option<i64>,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub fire_at: Option<i64>,
}

/// 移动端远程只读观看桌面端浏览器时的单个会话标签页摘要。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct RemoteBrowserTab {
    pub crashed: bool,
    pub id: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

/// 移动端远程只读观看桌面端 Agent 正在操控网页的画面快照（按会话严格隔离）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct RemoteBrowserSnapshot {
    /// 桌面端内置浏览器当前是否已注册在线。
    pub available: bool,
    /// 当前会话归属的标签页列表。
    pub tabs: Vec<RemoteBrowserTab>,
    /// 本帧画面对应的标签页 ID（会话尚无打开网页时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub active_tab_id: Option<String>,
    pub title: String,
    pub url: String,
    pub mime_type: String,
    pub image_base64: String,
    pub width: u32,
    pub height: u32,
}
