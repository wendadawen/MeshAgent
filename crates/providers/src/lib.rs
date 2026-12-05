//! Agent 厂商驱动与运行环境隔离层。
//!
//! 所有厂商 CLI 的协议差异、参数怪癖与环境变量清理都锁死在本包内部，
//! 上层仅依赖 `traits.rs` 中的极简抽象接口。

pub mod cursor;
pub mod mock;
pub mod registry;
pub mod traits;

pub use cursor::CursorDriver;
pub use mock::MockDriver;
pub use registry::ProviderRegistry;
pub use traits::{
    AccountProvider, CliInstaller, CliProbe, DriverEvent, DriverSession, EgressPolicy,
    EgressResolver, ProviderError, QuotaSnapshot, ResolvedProxy, SessionDriver, SessionLaunchSpec,
};
