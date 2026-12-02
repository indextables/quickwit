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

/// Fault injection and observation of pool starts, by pool name, for tests of an embedder's
/// handling of a start (test builds and the `thread-pool-faults` feature only). Each hook names
/// the pool it applies to, so a test acts only on the starts of its own pool, whatever other
/// pools a concurrent test starts in the same process.
#[cfg(any(test, feature = "thread-pool-faults"))]
pub(crate) mod faults {
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex};

    #[derive(Default)]
    struct State {
        fail_next: Vec<&'static str>,
        held: Vec<&'static str>,
        waiting: HashMap<&'static str, usize>,
        starts: HashMap<&'static str, usize>,
    }

    static STATE: Mutex<Option<State>> = Mutex::new(None);
    static CHANGED: Condvar = Condvar::new();

    fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(state.get_or_insert_with(State::default))
    }

    /// At the start of a pool named `name`: counts the start, then waits while the pool's starts
    /// are held.
    pub(crate) fn starting(name: &'static str) {
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let st = state.get_or_insert_with(State::default);
        *st.starts.entry(name).or_default() += 1;
        if !st.held.contains(&name) {
            return;
        }
        *st.waiting.entry(name).or_default() += 1;
        CHANGED.notify_all();
        while state.as_ref().is_some_and(|st| st.held.contains(&name)) {
            state = CHANGED
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if let Some(st) = state.as_mut() {
            *st.waiting.entry(name).or_default() -= 1;
        }
    }

    /// Whether this thread start of the pool named `name` is the injected failure.
    pub(crate) fn take_failure(name: &'static str) -> bool {
        with(|st| match st.fail_next.iter().position(|n| *n == name) {
            Some(i) => {
                st.fail_next.remove(i);
                true
            }
            None => false,
        })
    }

    pub(super) fn fail_next(name: &'static str) {
        with(|st| st.fail_next.push(name));
    }

    pub(super) fn hold(name: &'static str) {
        with(|st| st.held.push(name));
    }

    pub(super) fn release(name: &'static str) {
        with(|st| st.held.retain(|n| *n != name));
        CHANGED.notify_all();
    }

    pub(super) fn waiting(name: &'static str) -> usize {
        with(|st| st.waiting.get(name).copied().unwrap_or(0))
    }

    pub(super) fn starts(name: &'static str) -> usize {
        with(|st| st.starts.get(name).copied().unwrap_or(0))
    }
}

/// Makes the next start of the pool named `name` fail to start its first thread, as if a thread
/// could not be started, for tests of an embedder's handling of that failure.
#[cfg(any(test, feature = "thread-pool-faults"))]
pub fn fail_next_pool_start(name: &'static str) {
    faults::fail_next(name);
}

/// Holds every start of the pool named `name` at its beginning, before any thread of it starts,
/// until [`release_pool_starts`].
#[cfg(any(test, feature = "thread-pool-faults"))]
pub fn hold_pool_starts(name: &'static str) {
    faults::hold(name);
}

/// Releases the starts of the pool named `name` that [`hold_pool_starts`] holds.
#[cfg(any(test, feature = "thread-pool-faults"))]
pub fn release_pool_starts(name: &'static str) {
    faults::release(name);
}

/// The starts of the pool named `name` held right now.
#[cfg(any(test, feature = "thread-pool-faults"))]
pub fn held_pool_starts(name: &'static str) -> usize {
    faults::waiting(name)
}

/// The starts of the pool named `name` begun so far, failed ones included.
#[cfg(any(test, feature = "thread-pool-faults"))]
pub fn pool_starts(name: &'static str) -> usize {
    faults::starts(name)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Panicked;

impl fmt::Display for Panicked {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "scheduled task panicked")
    }
}

impl std::error::Error for Panicked {}
