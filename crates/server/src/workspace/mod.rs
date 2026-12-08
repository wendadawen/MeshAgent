//! 本机项目工作区能力：与 AI 对话内核彻底解耦，仅向上层提供抽象操作。

pub mod browser_mcp;
pub mod files;
pub mod git;
pub mod git_graph;
pub mod proc_tree;
pub mod terminal;
pub mod traits;
pub mod web;
mod web_browser;
mod web_cdp;
mod web_http;

pub use files::LocalFileSystem;
pub use git::LocalGitOps;
pub use terminal::TerminalManager;
pub use traits::{
    DirListing, FileSystem, GitGraphData, GitOps, WorkspaceError, WorktreeHandle, WorktreeSummary,
};
pub use web::WebPreviewManager;
pub use web_cdp::CdpViewport;
