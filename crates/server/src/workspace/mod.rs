//! 本机项目工作区能力：与 AI 对话内核彻底解耦，仅向上层提供抽象操作。

pub mod bg_tasks;
pub mod files;
pub mod git;
pub mod git_graph;
pub mod terminal;
pub mod traits;
pub mod web;
mod web_http;

pub use bg_tasks::BgTaskManager;
pub use files::LocalFileSystem;
pub use git::LocalGitOps;
pub use terminal::TerminalManager;
pub use traits::{
    DirListing, FileSystem, GitGraphData, GitOps, WorkspaceError, WorktreeHandle, WorktreeSummary,
};
pub use web::WebPreviewManager;
