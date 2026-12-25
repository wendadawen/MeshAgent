//! 本机项目工作区能力：与 AI 对话内核彻底解耦，仅向上层提供抽象操作。

pub mod bg_mcp;
pub mod bg_tasks;
mod bg_util;
pub mod browser_mcp;
pub mod external_files;
mod file_content;
mod file_search;
pub mod files;
mod files_git;
pub mod git;
mod git_diff_filter;
mod git_file_diff;
mod git_graph;
pub(crate) mod keep_awake;
pub(crate) mod loopback_mcp;
pub(crate) mod proc_tree;
#[cfg(test)]
pub(crate) mod test_support;
pub mod traits;
pub mod web;
mod web_browser;
mod web_browser_lock;
mod web_cdp;
mod web_control;
pub mod web_dialog;
mod web_http;
pub mod web_proxy;
mod web_stream;
#[cfg(test)]
mod web_test_support;
mod web_window;

pub use bg_mcp::{BG_MCP_NAME, BgMcpServer, is_safe_bg_tool, run_bg_mcp};
pub use bg_tasks::{BackgroundTaskManager, BgWakeNotice};
pub use files::LocalFileSystem;
pub use git::LocalGitOps;
pub use traits::{DirListing, GitDiffQuery, GitDiffResult, GitGraphData, WorkspaceError};
pub use web::WebPreviewManager;
pub use web_cdp::CdpViewport;
pub use web_proxy::WebCdpProxy;
pub use web_stream::CdpControl;
pub(crate) use web_stream::WebFrames;
