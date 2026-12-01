# PORT-NOTES: minimal quickwit fork for IndexTables Cleanroom

Branch `cleanroom/upstream-main-minimal`, on upstream quickwit main `d49a208b`
(2026-11-30). This is the minimal re-fork of phase P2 of the IndexTables
upstream update (owner ruling UPSTREAM-UPDATE, decision doc
`docs/decisions/upstream-update.md`, tracking issue #405). It carries only the
changes the IndexTables core uses, one commit per FORK register row, and none
of the predecessor-era commits of the old fork (`cleanroom/tantivy-fork-17` at
`09f4b010`, on upstream `05c53301`).

Compiled and tested in the P2 round (2026-12-01, Rust 1.99.1, tantivy fork
`eb2b47c9`, then its head `f82f2bc0`, which adds only PORT-NOTES); results under *P2 results*. The PORT-CHECK list keeps each item
with its outcome.

## Carried changes

| Commit | Row | Change | Cleanroom call sites |
|---|---|---|---|
| `Allow serde_json's preserve_order...` | FORK-9 | No `serde_json_preserve_order_canary` in quickwit-storage; the doc mapper sorts a document's members by key at every level, `doc_to_json` returns key order, an object routing value hashes in key order, field mapping options serialize in key order. The predecessor commit `6a9c47ee` cherry-picked without conflict. | The Comet build of the core (DF-AD-CMT-1507/1508): Comet enables `preserve_order`. |
| `Export SendableAsync from quickwit-storage` | FORK-33 | `quickwit_storage::SendableAsync` re-exported. | `native/core/src/storage/qw.rs` (`QuickwitAdapter::copy_to`) and the other `Storage` implementations of the core. |
| `Export the hotcache builder...` | FORK-24 | `StaticDirectoryCacheBuilder` (`add_file`, `write`) and `StaticSliceCacheBuilder` (only `add_bytes` public) re-exported. | `native/core/src/split_format/write.rs` (`build_hotcache`), `search/companion/fast.rs`, tests `srch_scan_admission.rs`, `cf_release_interop.rs`. |
| `Export the leaf warmup...` | FORK-26 | `quickwit_search::{warmup, WarmupOutcome, WarmedHits, WarmedHitsInjector, SplitWarmupMemory}` re-exported; `warmup` keeps upstream's seven arguments; `SplitWarmupMemory::new` stays crate-private (callers pass `None`). | `native/core/src/search/scan.rs` (lines 2154 and 2222); the core must handle `WarmupOutcome::NoMatches` and install `WarmupOutcome::Ready` hitsets with `WarmedHitsInjector` (or keep cache nodes out of the AST so every automaton is warmed postings-only). |
| `Answer field presence on fast fields...` | FORK-27 | `FieldPresenceQuery` needs `_field_presence` only when a matched field is not fast (predecessor `8cbbb838`). | Presence queries through `quickwit_query` `build_tantivy_query` (`native/core/src/query/build.rs`): IndexQuery `field:*`, IS NULL / IS NOT NULL. The core's split schemas have no `_field_presence` field. |
| `Build quickwit-common without --cfg tokio_unstable` | FORK-28 | `Builder::disable_lifo_slot` and `RuntimeMetrics::worker_local_queue_depth` called through helpers gated on `cfg(tokio_unstable)`. | Every build of the core (it does not pass `--cfg tokio_unstable`). |
| `Make jitexpr and feuer optional...` | FORK-29 | Features `jitexpr` (quickwit-query, quickwit-doc-mapper, quickwit-search) and `feuer` (quickwit-storage, quickwit-search), on by default. | `native/Cargo.toml` turns both off (see below). |
| `Point the tantivy dependencies...` | FORK-3 | Workspace `tantivy` and `tantivy-common` from `indextables/tantivy` branch `cleanroom/upstream-main-rebase`. | Everything: one tantivy in the build. |
| `Size the search pool and guard warmup pool tasks` | FORK-37 | `quickwit_search::init_search_thread_pool(n)` sizes the search thread pool before it starts (`Err(count in effect)` once started); `search_thread_pool_num_threads()`. `quickwit_common::thread_pool::PoolTaskGuard` (`try_claim`) and `run_cpu_intensive_with_priority_and_guard`: a queued task whose receiver is gone is never claimed, a failed claim skips the closure, the guard drops after the result is sent. `quickwit_search::warmup` takes an eighth argument, `&WarmupHooks`, whose `WarmupTaskGuards` gives each warmup pool task (regex compile, postings executor, hitset fill) its guard. | `native/core/src/search/warmup.rs` (`warmup::run`), the host configure call that sizes the pool (CORE-SRCH-WARM-017/018, CORE-SRCH-RES-025/026/027). |
| `Compile query regexes through a RegexCompiler hook` | FORK-38 | `quickwit_query::query_ast::RegexCompiler`; `BuildTantivyAstContext::regex_compiler`; `RegexQuery`/`WildcardQuery` compile through it (`InvalidQuery` keeps the cause). `DocMapper::query_with_regex_compiler`; `WarmupHooks::regex_compiler` compiles warmup automatons (else the shared regex cache). Workspace `[patch.crates-io]` pins `tantivy-fst` to the `indextables/tantivy-fst` regex-budget fork (FORK-20) so one `tantivy-fst` is in the build. | `native/core/src/search/warmup.rs` (`warmup_input`), the per-split budgeted compiler; an embedder must carry the same `[patch.crates-io]` `tantivy-fst` entry (without it two `tantivy-fst` versions meet in `regex_extract_eq.rs` and the build fails). |

### The `jitexpr` / `feuer` feature design (FORK-29)

- Tantivy already keeps `jitexpr` behind its own off-by-default feature; quickwit's
  workspace switched it on for every crate. The workspace `tantivy` dependency no
  longer lists `jitexpr`.
- `quickwit-query`: `default = ["jitexpr"]`, `jitexpr = ["tantivy/jitexpr"]`. It
  gates `mod calc_field_query`, `CalcFieldQuery`, the `QueryAst::CalcField`
  variant, the visitor and transformer methods for it, and every match arm on
  it. `regex_extract_eq` stays (its FST regex cache is used by regex warmup) and
  allows dead code without the feature.
- `quickwit-doc-mapper`: `jitexpr = ["quickwit-query/jitexpr", "tantivy/jitexpr"]`,
  default on; gates its two `visit_calc_field` implementations, the tag pruning
  arm and its calc-field tests.
- `quickwit-storage`: `default = ["feuer"]`, `feuer = ["dep:feuer", "dep:mixtrics"]`.
  Gates `feuer_cache` and `storage_cache` (`FeuerIoQueues`,
  `open_storage_cache`, `wrap_storage_with_storage_cache`,
  `attach_storage_cache_access_trace`). Without it, `FeuerCache` comes from
  `feuer_cache_disabled.rs`: `memory`, `get` (always `None`) and `put` (drops).
- `quickwit-search`: `default = ["feuer", "jitexpr"]`,
  `feuer = ["dep:feuer", "quickwit-storage/feuer"]`,
  `jitexpr = ["quickwit-doc-mapper/jitexpr", "quickwit-query/jitexpr", "tantivy/jitexpr"]`.
  Without `feuer`: no `SearcherContext::storage_cache_opt` field,
  `initialize_storage_caches` is a no-op, the partial-request, predicate and
  list-fields caches are disabled (`PredicateCacheImpl::open` is absent).
  Without `jitexpr`: no expression compilation cache on opened indexes.
- The workspace declares `quickwit-query`, `quickwit-doc-mapper`,
  `quickwit-search` and `quickwit-storage` with `default-features = false`
  (members cannot turn off a workspace dependency's defaults). To keep
  quickwit's own builds unchanged, every member outside the library path
  (cli, serve, janitor, jaeger, lambda-server, lambda-client, compaction,
  index-management, ingest, integration-tests) and every dev-dependency line
  enables the features explicitly. The library-path members (config,
  directories, metastore, indexing, doc-mapper, search) do not enable them on
  their normal dependencies, so an embedder can build that path with both off.
- The cleanroom turns both off by declaring its quickwit dependencies with
  `default-features = false` (quickwit-query, quickwit-doc-mapper,
  quickwit-search, quickwit-storage; the others have no default features),
  and must not depend on quickwit-indexing (it is unused; P3 removes it with
  quickwit-config): quickwit-indexing pulls quickwit-ingest, whose normal
  dependency on quickwit-doc-mapper now enables `jitexpr`.

## Tantivy pin compatibility

Upstream quickwit `d49a208b` pins tantivy `c005b684`. The tantivy fork branch is
based on `c65588c2`, whose only commit after `c005b684` is #3298 (a plain codec
option for text and bytes fast fields). It adds public API (`StrColumnCodec`,
`set_fast_codec`, `get_fast_field_codec`), keeps the fast-field options wire
format backward compatible (`true` and `{"with_tokenizer": ...}` still parse),
and serializes columnar columns in key-code order. Nothing quickwit uses is
removed, so the base is compatible. The remaining risk is the fork's own
commits on top (FORK-1, 2, 4, 17, 30, 31, 32): see PORT-CHECK.

## PORT-CHECK (confirm at the first compile round)

1. DONE (`2e20e77e`). FORK-3: `Cargo.lock` still names `quickwit-oss/tantivy` `c005b684`; regenerate
   it (`cargo update -p tantivy -p tantivy-common`) once the tantivy branch is
   reachable, and replace `branch = ...` by the fork head's `rev`.
2. DONE: compiles, touched-crate tests pass. FORK-3: the tantivy fork's own commits compile against quickwit (FORK-17's
   budgeted sstable stream and FORK-2/4's columnar writer changes touch APIs
   quickwit's warmup and fast-field code call).
3. DONE (`41e58130`: two off-mode unused imports in quickwit-search fixed). FORK-29: build each library-path crate with `--no-default-features` and with
   defaults; check `unused_imports` / `dead_code` in the off configuration
   (quickwit-search `leaf_cache.rs`, `service.rs`; quickwit-query
   `regex_extract_eq.rs`, `regex_query::json_str_term_prefix`; quickwit-doc-mapper
   test imports such as `CacheNode` that only calc-field tests use).
4. DONE for the embedder build; the cleanroom repeats it in P3. FORK-29: `cargo tree -e features` for the cleanroom shows neither `feuer` nor
   `jitexpr`/cranelift; if one remains, find the edge that enables it.
5. FIXED (`41e58130`): `quickwit_query::if_jitexpr!` ties doc-mapper's calc-field code to the variant; tag pruning answers the variant `Uninformative` through an `#[allow(unreachable_patterns)]` catch-all. FORK-29: a crate that enables `quickwit-query/jitexpr` without
   `quickwit-doc-mapper/jitexpr` breaks quickwit-doc-mapper's exhaustive match
   in `tag_pruning.rs` (the variant is present, the arm is not). The defaults
   never do this; how the variant behaves with the feature off is settled with
   upstream when the change is offered.
6. DONE: builds warning-free both ways. FORK-29: the off-mode `#[cfg_attr(..., allow(unused_variables))]` on the
   `let` in `PredicateCacheImpl::get`, and the `cfg!(feature = "feuer")` metric
   switches in `LeafSearchCache::new` and `ListFieldsCache::new`.
7. DONE: no warning. FORK-26: making `warmup` and `SplitWarmupMemory` public must raise no
   `private_interfaces` or `missing_docs` warning.
8. DONE: both FORK-27 tests pass. FORK-27: the new test reads `ExistsQuery` from the `Debug` output of the
   tantivy query AST; adjust if the AST's `Debug` does not print it.
9. DONE: no `unexpected_cfgs` warning in either context. FORK-28: `cfg(tokio_unstable)` is not declared to `check-cfg`; quickwit-common
   already uses it, so any `unexpected_cfgs` warning is pre-existing.
10. DONE: 242 passed with `preserve_order`. FORK-9: the doc mapper code added upstream since `05c53301` (validation,
    tie-breaker fields) was checked for reliance on sorted `serde_json::Map`
    only by reading the diff; run quickwit-doc-mapper's tests with and without
    `--features serde_json/preserve_order`.
11. Left as is. `quickwit-lambda-client/Cargo.toml` still carries the comment about the
    removed `preserve_order` check (FORK-9); harmless, left as upstream wrote it.
12. Cleanroom (P3, CORE-SF-BUN-021). Split format: upstream `SplitPayloadBuilder::finalize` writes the split
    footer trailer only when `QW_ENABLE_SPLIT_FOOTER_TRAILER` is set; the core
    must never set it (guard CORE-SF-BUN-021).

## P2 results

- Library path (`quickwit-common`, `-directories`, `-proto`, `-query`,
  `-doc-mapper`, `-search`, `-storage`): `cargo check --all-targets` clean with
  `--no-default-features` and with defaults.
- Embedder context: a crate outside this workspace (no `.cargo/config.toml`, so
  no `--cfg tokio_unstable`) depending on the library path with
  `default-features = false` builds; it re-exports `warmup`, `WarmupOutcome`,
  `WarmedHits`, `WarmedHitsInjector`, `SplitWarmupMemory`, `SendableAsync`,
  `StaticDirectoryCacheBuilder`, `StaticSliceCacheBuilder`.
- Feature matrix: `quickwit-doc-mapper` and `quickwit-search` off with
  `quickwit-query/jitexpr` on; each of query, doc-mapper, search, storage with
  everything off; all with defaults. All build.
- Boundary: in the embedder, `cargo tree -e normal -i jitexpr`,
  `-i cranelift-codegen`, `-i feuer` find nothing and no `jitexpr` feature
  reaches tantivy; on quickwit's default build all three are present.
- Tests (defaults, `cargo test`): query, doc-mapper, search, storage,
  directories, common: 1028 passed, 3 failed. The three
  (`feuer_cache::startup_tests::{test_disk_failure_falls_back_to_memory,
  test_memory_only_cache_reports_no_fallback_without_runtime}`,
  `feuer_cache::tests::test_instances_share_queues_but_keep_contents_and_capacities_separate`)
  read a process-global metrics recorder and pass when each runs alone; quickwit
  runs them under nextest, one process per test. quickwit-doc-mapper with
  `serde_json/preserve_order`: 242 passed.

## Dropped from the old fork

None of the predecessor-era commits on `05c53301..09f4b010` is carried as such.
Re-made in upstream's form: `7d71bcad` (FORK-24 only), `ebb3f59f`
(FORK-26, now upstream's seven-argument warmup), `8cbbb838` (FORK-27),
`1fc14929` (FORK-28, a cfg gate instead of commented-out code), `0f675d5a`
(only its `SendableAsync` export, FORK-33), `6a9c47ee` (FORK-9), `09f4b010`
(FORK-3, new branch). Not carried:

- `BundleStorageFileOffsets` export: upstream exports it as `BundleFileRanges`
  (`open`, `get`, `exists`, public `files`); the core renames its two call sites
  (`search/searcher.rs`, tests `srch_support/mod.rs`). Its backtrace capture
  (FORK-19) has no upstream counterpart.
- `UnionDirectory::acquire_lock` delegation (`4854528e`): tantivy's default lock
  goes through the union's first, writable directory.
- S3 / Azure credential, batch-range and SDK changes (`96111d59`, `cd0bc069`,
  `30176e32`); search permit provider and standalone merge (`dd1fc5b1`,
  `2e77160a`, `6b0fddca`); leaf search visibility and parameters (`6dbad07f`,
  `a8510a59`, `77306272`, `10fe6f4c`, `45ed611b`, `116a42c6`, `928fd11e`,
  `da45fd1c`, `ec13e872`); split cache bound and disk-cache visibility
  (`53f23de1`, `0f675d5a` apart from `SendableAsync`); zero-copy leaf bytes
  (`7af2361e`); companion-mode leaf changes (`4854528e`); tokio runtime edits
  (`2d769995`); debug logging commits; the arrow/parquet bump (`1ef4eca6`);
  the predecessor branch's upstream merges and CI fixes.

No `native/**` call site needs any of the dropped changes: every `quickwit_*`
path the core names is public upstream or exported by a commit above.

FORK-25 (`list_index_files` export) is not carried: the cleanroom uses tantivy's public `IndexMeta::list_segment_files()` filtered to the bundle allow-list (UPSTREAM-UPDATE P0 decision).
