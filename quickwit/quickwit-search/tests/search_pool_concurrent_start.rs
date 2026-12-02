//! FORK-37: an embedder's start of the process-wide search thread pool and a first use racing
//! it build one pool, never two: while the embedder's start is held after it began, a first use
//! waits for it and runs on the pool it starts, with its number of threads. (Its own test binary:
//! the pool is process-wide.)

use std::time::{Duration, Instant};

use quickwit_common::thread_pool::{
    held_pool_starts, hold_pool_starts, pool_starts, release_pool_starts,
};

#[test]
fn an_embedders_start_and_a_racing_first_use_build_one_pool() {
    hold_pool_starts("search");
    let embedder = std::thread::spawn(|| quickwit_search::init_search_thread_pool(2));
    let deadline = Instant::now() + Duration::from_secs(10);
    while held_pool_starts("search") == 0 {
        assert!(Instant::now() < deadline, "the embedder's start is held");
        std::thread::sleep(Duration::from_millis(5));
    }
    let first_use = std::thread::spawn(quickwit_search::start_search_thread_pool_as_first_use);
    std::thread::sleep(Duration::from_millis(300));
    let starts_while_held = pool_starts("search");
    release_pool_starts("search");
    assert_eq!(
        embedder.join().unwrap(),
        Ok(()),
        "the embedder's start succeeds"
    );
    assert_eq!(
        first_use.join().unwrap(),
        2,
        "the first use runs on the embedder's pool"
    );
    assert_eq!(
        starts_while_held, 1,
        "the first use began no pool start of its own while the embedder's was held"
    );
    assert_eq!(pool_starts("search"), 1, "one search pool was built");
}
