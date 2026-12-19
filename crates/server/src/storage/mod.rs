//! 数据持久化层：对外仅暴露 `Store` 抽象接口。

pub mod sqlite;
pub mod traits;

pub use sqlite::SqliteStore;
pub use traits::{AgentProfile, Store, StoreError, StoredLink};
