// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::sync::OnceLock;

use tokio::sync::{Semaphore, SemaphorePermit};

use crate::services::system_metrics::memory_limit_bytes;

const MIB: u64 = 1024 * 1024;
const MIN_API_HEADROOM: u64 = 256 * MIB;
const UNKNOWN_MEMORY: u64 = 4096 * MIB;

// glibc keeps freed buffers of up to 32 MiB for reuse, scattered over many arenas, so a few large
// files would leave the API several times larger. Buffers this big go straight back instead; lower
// values slow down ordinary requests, whose responses can be hundreds of kilobytes.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn return_large_buffers_when_freed() {
    // SAFETY: mallopt only changes allocator settings; it runs before any other thread starts.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1024 * 1024);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn return_large_buffers_when_freed() {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn return_freed_memory() {
    // SAFETY: malloc_trim only releases memory that is already free, and is thread-safe.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn return_freed_memory() {}

pub struct Reservation<'a> {
    _permit: SemaphorePermit<'a>,
}

// The permit is released after this, so the next holder starts from memory that is really free.
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        return_freed_memory();
    }
}

pub struct MemoryBudget {
    free_mib: Semaphore,
    total_mib: u32,
}

impl MemoryBudget {
    fn new(bytes: u64) -> Self {
        let total_mib = u32::try_from(bytes / MIB).unwrap_or(u32::MAX).max(1);
        Self {
            free_mib: Semaphore::new(total_mib as usize),
            total_mib,
        }
    }

    // A request larger than the whole budget takes all of it: it runs alone instead of never.
    pub async fn reserve(&self, bytes: u64) -> Reservation<'_> {
        let mib = u32::try_from(bytes.div_ceil(MIB)).unwrap_or(u32::MAX);
        let permit = self
            .free_mib
            .acquire_many(mib.clamp(1, self.total_mib))
            .await
            .expect("a memory budget is never closed");
        Reservation { _permit: permit }
    }
}

struct Budgets {
    children: MemoryBudget,
    file_contents: MemoryBudget,
}

impl Budgets {
    // Children share what the API leaves over. File contents live inside the API, so their share
    // comes out of its headroom; a slow model reading a file then never blocks the children.
    fn for_memory(limit: Option<u64>) -> Self {
        let limit = limit.unwrap_or(UNKNOWN_MEMORY);
        let headroom = (limit / 4).max(MIN_API_HEADROOM);
        Self {
            children: MemoryBudget::new(limit.saturating_sub(headroom)),
            file_contents: MemoryBudget::new(limit / 8),
        }
    }
}

fn budgets() -> &'static Budgets {
    static BUDGETS: OnceLock<Budgets> = OnceLock::new();
    BUDGETS.get_or_init(|| Budgets::for_memory(memory_limit_bytes()))
}

pub fn children() -> &'static MemoryBudget {
    &budgets().children
}

pub fn file_contents() -> &'static MemoryBudget {
    &budgets().file_contents
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;
    use crate::services::child_limits::MEMORY_PER_CHILD;

    #[test]
    fn children_and_file_contents_leave_room_for_the_api() {
        for (memory, children) in [
            (Some(256 * MIB), 1),
            (Some(512 * MIB), 1),
            (Some(1024 * MIB), 1),
            (Some(2048 * MIB), 3),
            (Some(4096 * MIB), 6),
            (None, 6),
        ] {
            let budgets = Budgets::for_memory(memory);
            let running: Vec<_> =
                std::iter::from_fn(|| budgets.children.reserve(MEMORY_PER_CHILD).now_or_never())
                    .collect();
            assert_eq!(running.len(), children, "{memory:?}");
            if let Some(memory) = memory.filter(|memory| *memory >= 1024 * MIB) {
                let reserved = running.len() as u64 * MEMORY_PER_CHILD
                    + u64::from(budgets.file_contents.total_mib) * MIB;
                assert!(memory - reserved >= 128 * MIB, "{memory}");
            }
        }
    }

    #[test]
    fn a_reservation_waits_for_room_and_an_oversized_one_runs_alone() {
        let budget = MemoryBudget::new(100 * MIB);
        let small = budget.reserve(1).now_or_never().expect("room");
        assert!(budget.reserve(500 * MIB).now_or_never().is_none());
        drop(small);
        let alone = budget.reserve(500 * MIB).now_or_never().expect("room");
        assert!(budget.reserve(1).now_or_never().is_none());
        drop(alone);
        assert!(budget.reserve(100 * MIB).now_or_never().is_some());
    }
}
