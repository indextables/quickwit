//! An embedder's start of the process-wide search thread pool whose threads cannot be started
//! fails with an error instead of panicking, and leaves the pool unstarted, so a later call can
//! start it. (Its own test binary: the pool is process-wide.)

#[test]
fn a_failed_pool_start_is_an_error_and_a_later_start_succeeds() {
    quickwit_common::thread_pool::fail_next_pool_start("search");
    assert!(matches!(
        quickwit_search::init_search_thread_pool(2),
        Err(quickwit_search::InitSearchThreadPoolError::Spawn(_))
    ));
    assert_eq!(
        quickwit_search::search_thread_pool_num_threads(),
        None,
        "the pool has not started"
    );
    assert_eq!(quickwit_search::init_search_thread_pool(2), Ok(()));
    assert_eq!(quickwit_search::search_thread_pool_num_threads(), Some(2));
}
