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

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::{Future, TryFutureExt};
use quickwit_metrics::{Gauge, GaugeGuard, gauge, labels};
use tokio::sync::oneshot;
use tracing::error;

use super::{Panicked, THREAD_POOL_ONGOING_TASKS, THREAD_POOL_PENDING_TASKS};

/// An executor backed by a thread pool to run CPU-intensive tasks.
///
/// tokio::spawn_blocking should only used for IO-bound tasks, as it has not limit on its
/// thread count.
#[derive(Clone)]
pub struct ThreadPoolWithPriority {
    inner: Arc<ThreadPoolInner>,
}

struct ThreadPoolInner {
    thread_pool: Arc<rayon::ThreadPool>,
    max_running_tasks: usize,
    num_running_tasks: AtomicUsize,
    state: Mutex<State>,
    ongoing_tasks: Gauge,
    pending_tasks: Gauge,
}

struct State {
    /// High-priority tasks are served first, in FIFO order.
    high_priority_tasks: VecDeque<Box<dyn RunnableTask>>,
    /// Normal-priority tasks are served by priority, then by lowest estimated query cost,
    /// then in FIFO order.
    normal_priority_tasks: BinaryHeap<NormalQueueEntry>,
    /// Monotonically increasing counter stamped on each task entering
    /// `normal_priority_tasks`; used as a tie-breaker.
    next_normal_sequence: u64,
}

impl State {
    fn pop_next_task(&mut self) -> Option<Box<dyn RunnableTask>> {
        self.high_priority_tasks
            .pop_front()
            .or_else(|| self.normal_priority_tasks.pop().map(|entry| entry.task))
    }
}

/// A normal-priority task waiting to be scheduled on the thread pool.
///
/// The ordering is defined over `(priority, job_cost, sequence)`.
struct NormalQueueEntry {
    /// Lower values have higher priority.
    priority: i32,
    /// Within a priority, cheaper tasks are scheduled first.
    job_cost: usize,
    sequence: u64,
    task: Box<dyn RunnableTask>,
}

impl Ord for NormalQueueEntry {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        other
            .priority
            .cmp(&self.priority)
            .then_with(|| other.job_cost.cmp(&self.job_cost))
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for NormalQueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for NormalQueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for NormalQueueEntry {}

/// A guard an embedder attaches to a pool task. The worker that takes the task calls
/// [`PoolTaskGuard::try_claim`] after it has checked that the task's result is still wanted
/// and runs the closure only if the claim succeeds; the guard is dropped once the closure has
/// returned, or when the task is skipped. An embedder's cancellation that makes later claims
/// fail therefore stops every task not yet claimed, and anything the guard holds stays alive
/// while a claimed closure runs.
pub trait PoolTaskGuard: Send + Sync + 'static {
    /// Claims the task for the calling worker; `false` skips the closure.
    fn try_claim(&self) -> bool;
}

struct QueuedTask<F, R> {
    cpu_intensive_fn: F,
    tx: oneshot::Sender<R>,
    span: tracing::Span,
    pending_tasks_guard: GaugeGuard,
    guard: Option<Box<dyn PoolTaskGuard>>,
}

trait RunnableTask: Send {
    fn is_cancelled(&self) -> bool;

    fn run(self: Box<Self>, ongoing_tasks: Gauge);
}

impl<F, R> RunnableTask for QueuedTask<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    fn is_cancelled(&self) -> bool {
        self.tx.is_closed()
    }

    fn run(self: Box<Self>, ongoing_tasks: Gauge) {
        let QueuedTask {
            cpu_intensive_fn,
            tx,
            span,
            pending_tasks_guard,
            guard,
        } = *self;
        drop(pending_tasks_guard);
        if tx.is_closed() {
            return;
        }
        // Claimed after the receiver check, immediately before the closure; the guard lives
        // until the closure has returned.
        if let Some(guard) = &guard
            && !guard.try_claim()
        {
            return;
        }
        let _guard = span.enter();
        let _ongoing_task_guard = GaugeGuard::new(&ongoing_tasks, 1.0);
        let result = cpu_intensive_fn();
        let _ = tx.send(result);
        drop(guard);
    }
}

/// A claimed execution slot in the thread pool.
///
/// Dropping this permit decrements the running-task count and re-triggers scheduling so the
/// next queued task can fill the freed slot.
struct Permit(Arc<ThreadPoolInner>);

impl Permit {
    fn new(thread_pool_inner: Arc<ThreadPoolInner>) -> Self {
        thread_pool_inner
            .num_running_tasks
            .fetch_add(1, Ordering::AcqRel);
        Self(thread_pool_inner)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let prev = self.0.num_running_tasks.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "dropped more permits than were acquired");
        ThreadPoolInner::schedule(&self.0);
    }
}

/// The priority of a task submitted to a [`ThreadPoolWithPriority`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Priority {
    /// The default priority, carrying the priority and the estimated cost of the originating
    /// request.
    Normal {
        /// Lower values have higher priority.
        priority: i32,
        /// Within a priority, cheaper tasks are scheduled first.
        job_cost: usize,
    },
    /// A high-priority task is scheduled before normal-priority tasks that are still pending.
    /// This is reserved for short tasks sitting on the critical path of a request (e.g. merging
    /// partial results).
    High,
}

/// Default tasks have zero priority and cost so short operations, such as
/// list-fields result merging, run before split searches.
impl Default for Priority {
    fn default() -> Self {
        Priority::Normal {
            priority: 0,
            job_cost: 0,
        }
    }
}

impl ThreadPoolWithPriority {
    /// Starts a pool, panicking if its threads cannot be started; see [`Self::try_new`].
    pub fn new(name: &'static str, num_threads_opt: Option<usize>) -> ThreadPoolWithPriority {
        Self::try_new(name, num_threads_opt).expect("failed to spawn thread pool")
    }

    /// Starts a pool, returning the error when one of its threads cannot be started (the thread
    /// limit reached, say) instead of panicking.
    pub fn try_new(
        name: &'static str,
        num_threads_opt: Option<usize>,
    ) -> Result<ThreadPoolWithPriority, rayon::ThreadPoolBuildError> {
        #[cfg(any(test, feature = "thread-pool-faults"))]
        super::faults::starting(name);
        let mut rayon_pool_builder = rayon::ThreadPoolBuilder::new()
            .thread_name(move |thread_id| format!("quickwit-{name}-{thread_id}"))
            .panic_handler(move |_my_panic| {
                error!("task running in the quickwit {name} thread pool panicked");
            });
        if let Some(num_threads) = num_threads_opt {
            rayon_pool_builder = rayon_pool_builder.num_threads(num_threads);
        }
        #[cfg(any(test, feature = "thread-pool-faults"))]
        let rayon_pool_builder = rayon_pool_builder.spawn_handler(move |thread| {
            if super::faults::take_failure(name) {
                return Err(std::io::Error::other("injected thread start failure"));
            }
            let mut builder = std::thread::Builder::new();
            if let Some(name) = thread.name() {
                builder = builder.name(name.to_string());
            }
            if let Some(stack_size) = thread.stack_size() {
                builder = builder.stack_size(stack_size);
            }
            builder.spawn(|| thread.run())?;
            Ok(())
        });
        let thread_pool = rayon_pool_builder.build()?;
        let max_running_tasks = thread_pool.current_num_threads();
        let labels = labels!("pool" => name);
        let ongoing_tasks = gauge!(parent: THREAD_POOL_ONGOING_TASKS, labels: [labels]);
        let pending_tasks = gauge!(parent: THREAD_POOL_PENDING_TASKS, labels: [labels]);
        Ok(ThreadPoolWithPriority {
            inner: Arc::new(ThreadPoolInner {
                thread_pool: Arc::new(thread_pool),
                max_running_tasks,
                num_running_tasks: AtomicUsize::new(0),
                state: Mutex::new(State {
                    high_priority_tasks: VecDeque::new(),
                    normal_priority_tasks: BinaryHeap::new(),
                    next_normal_sequence: 0,
                }),
                ongoing_tasks,
                pending_tasks,
            }),
        })
    }

    pub fn num_threads(&self) -> usize {
        self.inner.max_running_tasks
    }

    /// Schedules a cpu intensive function with [`Priority::default`].
    /// If the result future is dropped before it is scheduled on the
    /// underlying thread pool, the task will be cancelled.
    pub fn run_cpu_intensive<F, R>(
        &self,
        cpu_intensive_fn: F,
    ) -> impl Future<Output = Result<R, Panicked>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.run_cpu_intensive_with_priority(Priority::default(), cpu_intensive_fn)
    }

    /// Function similar to [`Self::run_cpu_intensive`], but with explicit priority.
    pub fn run_cpu_intensive_with_priority<F, R>(
        &self,
        priority: Priority,
        cpu_intensive_fn: F,
    ) -> impl Future<Output = Result<R, Panicked>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.run_cpu_intensive_with_priority_and_guard(priority, None, cpu_intensive_fn)
    }

    /// Like [`Self::run_cpu_intensive_with_priority`], with a [`PoolTaskGuard`] that must claim
    /// the task before its closure runs and is dropped after it.
    pub fn run_cpu_intensive_with_priority_and_guard<F, R>(
        &self,
        priority: Priority,
        guard: Option<Box<dyn PoolTaskGuard>>,
        cpu_intensive_fn: F,
    ) -> impl Future<Output = Result<R, Panicked>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let span = tracing::Span::current();
        let pending_tasks_guard = GaugeGuard::new(&self.inner.pending_tasks, 1.0);
        let (tx, rx) = oneshot::channel();
        let task = QueuedTask {
            cpu_intensive_fn,
            tx,
            span,
            pending_tasks_guard,
            guard,
        };
        self.inner.enqueue(priority, Box::new(task));
        ThreadPoolInner::schedule(&self.inner);
        rx.map_err(|_| Panicked)
    }
}

impl ThreadPoolInner {
    fn enqueue(&self, priority: Priority, task: Box<dyn RunnableTask>) {
        let mut state = self.state.lock().unwrap();
        match priority {
            Priority::Normal { priority, job_cost } => {
                let sequence = state.next_normal_sequence;
                state.next_normal_sequence += 1;
                state.normal_priority_tasks.push(NormalQueueEntry {
                    priority,
                    job_cost,
                    sequence,
                    task,
                });
            }
            Priority::High => state.high_priority_tasks.push_back(task),
        }
    }

    fn schedule(inner: &Arc<Self>) {
        // Fast path: skip lock acquisition entirely when already at capacity.
        if inner.num_running_tasks.load(Ordering::Acquire) >= inner.max_running_tasks {
            return;
        }
        let mut state = inner.state.lock().unwrap();
        while inner.num_running_tasks.load(Ordering::Acquire) < inner.max_running_tasks {
            let Some(task) = state.pop_next_task() else {
                return;
            };
            if task.is_cancelled() {
                continue;
            }
            let permit = Permit::new(inner.clone());
            let ongoing_tasks = inner.ongoing_tasks.clone();
            inner.thread_pool.spawn(move || {
                task.run(ongoing_tasks);
                // We explicitly drop here to force the move of the permit into the closure.
                drop(permit);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pool_whose_thread_cannot_start_is_an_error_not_a_panic() {
        crate::thread_pool::fail_next_pool_start("faulty");
        assert!(ThreadPoolWithPriority::try_new("faulty", Some(2)).is_err());
        let pool =
            ThreadPoolWithPriority::try_new("faulty", Some(2)).expect("the next start succeeds");
        assert_eq!(pool.num_threads(), 2);
    }

    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;

    #[tokio::test]
    async fn test_run_cpu_intensive() {
        let thread_pool = ThreadPoolWithPriority::new("priority_basic_test", Some(1));
        assert_eq!(thread_pool.run_cpu_intensive(|| 1).await, Ok(1));
    }

    #[tokio::test]
    async fn test_run_cpu_intensive_panicks() {
        let thread_pool = ThreadPoolWithPriority::new("priority_panic_basic_test", Some(1));
        assert!(thread_pool.run_cpu_intensive(|| panic!("")).await.is_err());
    }

    #[tokio::test]
    async fn test_run_cpu_intensive_panicks_do_not_shrink_thread_pool() {
        let thread_pool = ThreadPoolWithPriority::new("priority_repeated_panic_test", Some(1));
        for _ in 0..100 {
            assert!(thread_pool.run_cpu_intensive(|| panic!("")).await.is_err());
        }
    }

    #[tokio::test]
    async fn test_run_cpu_intensive_abort() {
        let thread_pool = ThreadPoolWithPriority::new("priority_abort_test", Some(1));
        let counter: Arc<AtomicU64> = Default::default();
        let mut futures = Vec::new();
        for _ in 0..1_000 {
            let counter_clone = counter.clone();
            let fut = thread_pool.run_cpu_intensive(move || {
                std::thread::sleep(Duration::from_millis(5));
                counter_clone.fetch_add(1, Ordering::SeqCst)
            });
            futures.push(tokio::time::timeout(Duration::from_millis(1), fut));
        }
        futures::future::join_all(futures).await;
        assert!(counter.load(Ordering::SeqCst) < 100);
    }

    #[tokio::test]
    async fn test_run_cpu_intensive_high_priority_runs_before_pending_normal_priority_tasks() {
        let thread_pool = ThreadPoolWithPriority::new("priority_order_test", Some(1));
        let execution_order: Arc<std::sync::Mutex<Vec<u64>>> = Default::default();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let first_task = thread_pool.run_cpu_intensive(move || {
            let _ = started_tx.send(());
            release_rx.recv().unwrap();
        });
        started_rx.await.unwrap();

        let execution_order_clone = execution_order.clone();
        let normal_task_1 =
            thread_pool.run_cpu_intensive_with_priority(Priority::default(), move || {
                execution_order_clone.lock().unwrap().push(1);
            });

        let execution_order_clone = execution_order.clone();
        let normal_task_2 =
            thread_pool.run_cpu_intensive_with_priority(Priority::default(), move || {
                execution_order_clone.lock().unwrap().push(2);
            });

        let execution_order_clone = execution_order.clone();
        let high_priority_task =
            thread_pool.run_cpu_intensive_with_priority(Priority::High, move || {
                execution_order_clone.lock().unwrap().push(0);
            });

        release_tx.send(()).unwrap();
        first_task.await.unwrap();
        high_priority_task.await.unwrap();
        normal_task_1.await.unwrap();
        normal_task_2.await.unwrap();

        assert_eq!(*execution_order.lock().unwrap(), vec![0, 1, 2]);
    }

    /// Saturates a single-threaded pool, then enqueues `priorities` while
    /// the pool is busy, so they all pile up in the pending queue. Returns the order in which
    /// they were eventually executed, as indices into `priorities`.
    async fn execution_order_for_pending_priorities(
        name: &'static str,
        priorities: &[Priority],
    ) -> Vec<usize> {
        let thread_pool = ThreadPoolWithPriority::new(name, Some(1));
        let execution_order: Arc<std::sync::Mutex<Vec<usize>>> = Default::default();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        // Occupies the single thread of the pool, so every task below stays pending.
        let blocking_task = thread_pool.run_cpu_intensive(move || {
            let _ = started_tx.send(());
            release_rx.recv().unwrap();
        });
        started_rx.await.unwrap();

        let mut pending_tasks = Vec::new();
        for (index, &priority) in priorities.iter().enumerate() {
            let execution_order_clone = execution_order.clone();
            pending_tasks.push(
                thread_pool.run_cpu_intensive_with_priority(priority, move || {
                    execution_order_clone.lock().unwrap().push(index);
                }),
            );
        }

        release_tx.send(()).unwrap();
        blocking_task.await.unwrap();
        for pending_task in pending_tasks {
            pending_task.await.unwrap();
        }
        execution_order.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn test_normal_priority_tasks_are_served_by_priority() {
        let priorities = [5, -3, 0, 10, -8].map(|priority| Priority::Normal {
            priority,
            job_cost: 0,
        });
        let execution_order =
            execution_order_for_pending_priorities("priority_heap_order_test", &priorities).await;
        assert_eq!(execution_order, vec![4, 1, 2, 0, 3]);
    }

    #[tokio::test]
    async fn test_normal_tasks_order_by_priority_cost_then_fifo() {
        let priorities = [
            Priority::Normal {
                priority: 0,
                job_cost: 100,
            },
            Priority::Normal {
                priority: 0,
                job_cost: 10,
            },
            Priority::Normal {
                priority: -1,
                job_cost: 1000,
            },
            Priority::Normal {
                priority: 0,
                job_cost: 10,
            },
            Priority::default(),
        ];
        let execution_order =
            execution_order_for_pending_priorities("priority_heap_fifo_test", &priorities).await;

        assert_eq!(execution_order, vec![2, 4, 1, 3, 0]);
    }

    #[tokio::test]
    async fn test_run_cpu_intensive_with_priority_skips_cancelled_pending_task() {
        let thread_pool = ThreadPoolWithPriority::new("priority_cancellation_test", Some(1));
        let counter: Arc<AtomicU64> = Default::default();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let first_task = thread_pool.run_cpu_intensive(move || {
            let _ = started_tx.send(());
            release_rx.recv().unwrap();
        });
        started_rx.await.unwrap();

        let counter_clone = counter.clone();
        let cancelled_task =
            thread_pool.run_cpu_intensive_with_priority(Priority::High, move || {
                counter_clone.fetch_add(1, Ordering::SeqCst);
            });
        drop(cancelled_task);

        let counter_clone = counter.clone();
        let normal_task = thread_pool.run_cpu_intensive(move || {
            counter_clone.fetch_add(10, Ordering::SeqCst);
        });

        release_tx.send(()).unwrap();
        first_task.await.unwrap();
        normal_task.await.unwrap();

        assert_eq!(counter.load(Ordering::SeqCst), 10);
    }

    #[tokio::test]
    async fn test_run_cpu_intensive_panic_releases_scheduler_slot() {
        let thread_pool = ThreadPoolWithPriority::new("priority_panic_test", Some(1));
        assert!(
            thread_pool
                .run_cpu_intensive_with_priority(Priority::High, || panic!("expected panic"))
                .await
                .is_err()
        );

        let result =
            tokio::time::timeout(Duration::from_secs(1), thread_pool.run_cpu_intensive(|| 1))
                .await
                .unwrap();
        assert_eq!(result, Ok(1));
    }

    /// FORK-37: a guarded task runs its closure only once its guard's claim succeeds, after the
    /// receiver check; the guard is dropped after the closure ends, or when the task is skipped.
    struct RecordingGuard {
        claim: bool,
        events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    impl PoolTaskGuard for RecordingGuard {
        fn try_claim(&self) -> bool {
            self.events.lock().unwrap().push("claim");
            self.claim
        }
    }

    impl Drop for RecordingGuard {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("guard dropped");
        }
    }

    #[tokio::test]
    async fn test_a_claimed_task_runs_and_drops_its_guard_after_the_closure() {
        let pool = ThreadPoolWithPriority::new("guard_claim_test", Some(1));
        let events: Arc<std::sync::Mutex<Vec<&'static str>>> = Default::default();
        let guard = RecordingGuard {
            claim: true,
            events: events.clone(),
        };
        let e = events.clone();
        let result = pool
            .run_cpu_intensive_with_priority_and_guard(
                Priority::default(),
                Some(Box::new(guard)),
                move || {
                    e.lock().unwrap().push("closure");
                    7
                },
            )
            .await;
        assert_eq!(result, Ok(7));
        // The guard drops on the worker once the closure has returned.
        for _ in 0..100 {
            if events.lock().unwrap().len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec!["claim", "closure", "guard dropped"]
        );
    }

    #[tokio::test]
    async fn test_a_failed_claim_skips_the_closure() {
        let pool = ThreadPoolWithPriority::new("guard_failed_claim_test", Some(1));
        let events: Arc<std::sync::Mutex<Vec<&'static str>>> = Default::default();
        let guard = RecordingGuard {
            claim: false,
            events: events.clone(),
        };
        let e = events.clone();
        let result = pool
            .run_cpu_intensive_with_priority_and_guard(
                Priority::default(),
                Some(Box::new(guard)),
                move || {
                    e.lock().unwrap().push("closure");
                },
            )
            .await;
        assert!(result.is_err(), "no result without the closure");
        assert_eq!(*events.lock().unwrap(), vec!["claim", "guard dropped"]);
    }

    /// A task whose receiver closed before a worker took it is skipped before any claim.
    #[tokio::test]
    async fn test_a_task_whose_receiver_closed_is_never_claimed() {
        let pool = ThreadPoolWithPriority::new("guard_receiver_closed_test", Some(1));
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let blocker = pool.run_cpu_intensive(move || {
            let _ = hold_rx.recv();
        });
        let events: Arc<std::sync::Mutex<Vec<&'static str>>> = Default::default();
        let guard = RecordingGuard {
            claim: true,
            events: events.clone(),
        };
        let e = events.clone();
        let queued = pool.run_cpu_intensive_with_priority_and_guard(
            Priority::default(),
            Some(Box::new(guard)),
            move || {
                e.lock().unwrap().push("closure");
            },
        );
        drop(queued);
        hold_tx.send(()).unwrap();
        blocker.await.unwrap();
        for _ in 0..100 {
            if !events.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*events.lock().unwrap(), vec!["guard dropped"]);
    }
}
