//! FORK-37: an embedder sizes the process-wide search thread pool before it starts; once it
//! has started, every size is refused, the size in effect included. (Its own test binary: the
//! pool is process-wide.)

#[test]
fn the_search_pool_takes_the_first_size_and_refuses_any_after_it_starts() {
    assert_eq!(
        quickwit_search::search_thread_pool_num_threads(),
        None,
        "not started yet"
    );
    assert_eq!(quickwit_search::init_search_thread_pool(3), Ok(()));
    assert_eq!(quickwit_search::search_thread_pool_num_threads(), Some(3));
    assert_eq!(
        quickwit_search::init_search_thread_pool(3),
        Err(quickwit_search::InitSearchThreadPoolError::Started(3)),
        "a repeat of the size in effect is refused"
    );
    assert_eq!(
        quickwit_search::init_search_thread_pool(5),
        Err(quickwit_search::InitSearchThreadPoolError::Started(3))
    );
}
