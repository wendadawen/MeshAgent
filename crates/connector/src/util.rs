//! 连接器内部共用的小工具。

use std::sync::{Mutex, MutexGuard, PoisonError};

/// 获取互斥锁；锁中毒时仍取回内部数据，与其它模块的锁策略一致。
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
