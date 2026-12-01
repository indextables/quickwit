// Copyright 2021-Present Datadog, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::fmt;

use quickwit_metrics::{LazyGauge, lazy_gauge};

mod simple;
pub mod with_priority;

pub use simple::{get_underlying_rayon_thread_pool, run_cpu_intensive};

pub(super) static THREAD_POOL_ONGOING_TASKS: LazyGauge = lazy_gauge!(
    name: "ongoing_tasks",
    description: "number of tasks being currently processed by threads in the thread pool",
    subsystem: "thread_pool",
);

pub(super) static THREAD_POOL_PENDING_TASKS: LazyGauge = lazy_gauge!(
    name: "pending_tasks",
    description: "number of tasks waiting in the queue before being processed by the thread pool",
    subsystem: "thread_pool",
);

/// Makes the next pool start fail as if a thread could not be started (test builds and the
/// `thread-pool-faults` feature only).
#[cfg(any(test, feature = "thread-pool-faults"))]
pub(crate) static FAIL_NEXT_POOL_START: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Makes the next [`with_priority::ThreadPoolWithPriority::try_new`] fail to start its first
/// thread, for tests of an embedder's handling of that failure.
#[cfg(any(test, feature = "thread-pool-faults"))]
pub fn fail_next_pool_start() {
    FAIL_NEXT_POOL_START.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Panicked;

impl fmt::Display for Panicked {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "scheduled task panicked")
    }
}

impl std::error::Error for Panicked {}
