// SPDX-License-Identifier: MIT
use std::sync::{Mutex, MutexGuard};

/// Lock a mutex, recovering the inner value if a thread ever panicked while holding it.
/// Prevents secondary cascading panics across unrelated control-plane tasks.
#[inline]
pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
