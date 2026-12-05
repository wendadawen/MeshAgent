//! 数据持久化层：对外仅暴露 `Store` 与 `BlobStore` 抽象接口。

pub mod sqlite;
pub mod traits;

pub use sqlite::SqliteStore;
pub use traits::{BlobStore, StoredDevice, Store, StoreError};
