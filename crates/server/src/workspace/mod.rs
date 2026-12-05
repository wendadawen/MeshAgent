//! 本机项目工作区能力：与 AI 对话内核彻底解耦，仅向上层提供抽象操作。

pub mod files;
pub mod traits;

pub use files::LocalFileSystem;
pub use traits::{DirListing, FileSystem, GitOps, TerminalHost, WorkspaceError, WorktreeHandle};
