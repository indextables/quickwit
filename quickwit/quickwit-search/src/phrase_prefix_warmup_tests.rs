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

//! FORK-22 tests: the phrase-prefix range warmup with its cap lifted.
//!
//! These tests state the warmer's contract with no IndexTables core type, so they can go
//! upstream with the change: for a caller that does not ask for all completions the reads,
//! their order and their concurrency are today's; a caller that asks gets every term of the
//! range in term order, per segment, with keys; the list's footprint is charged to the caller's
//! budget from the first entry on; and the completions beyond the 50th are taken and fetched
//! only once every leading lookup has found a term.
//!
//! Harness (H-fork-q of the slice 49 scenario list):
//! - [`RecordingStorage`]: a `Storage` wrapper that records each ranged read (file, start, end,
//!   start and finish order) and can hold one chosen read until the test releases it.
//! - [`ScriptedListBudget`]: a list budget that scripts its answer by callback index and
//!   records every ask's bytes.
//! - The split is built in a `RamDirectory`, its files copied one by one into a `RamStorage`,
//!   and opened cold as `leaf.rs` opens a split: `HotDirectory` (with the split's hotcache) over
//!   `CachingDirectory` over `StorageDirectory`. A production split is one bundle file; here
//!   every index file is its own storage object, so a read names its file directly. The
//!   schema has one indexed field (`msg`), so the field's slice of each composite file starts at
//!   offset 0 and a `TermInfo` range is the file range storage sees.
//!
//! ASSUMED API (FORK-22 is not yet made; every name below is an assumption the change has to
//! provide, or these tests have to follow):
//! - `crate::leaf::PhrasePrefixWarmupRequest { field: Field, leading_terms: Vec<Term>, prefix:
//!   Term, with_positions: bool, all_completions: bool }`: one phrase-prefix node. The prefix
//!   range is `[prefix, prefix_end(prefix))`. The leading terms stay in the warmup input's
//!   `terms_grouped_by_field` (their postings and positions are warmed through those entries)
//!   and the request names them so the warmer can wait on their lookups; the node contributes
//!   no `term_ranges_grouped_by_field` entry of its own.
//! - `crate::leaf::warmup_phrase_prefix(searcher: &Searcher, warmup_info: &WarmupInfo,
//!   requests: &[PhrasePrefixWarmupRequest], budget: Arc<dyn PhrasePrefixListBudget>) ->
//!   anyhow::Result<Vec<PhrasePrefixWarmupOutcome>>`: `warmup` plus the nodes, one outcome per
//!   request in request order. With `all_completions: false` the node is warmed exactly as the
//!   capped `TermRange { limit: Some(50) }` entry is today and the budget is never asked.
//! - `crate::leaf::PhrasePrefixWarmupOutcome { per_segment: Vec<SegmentCompletions> }` and
//!   `crate::leaf::SegmentCompletions { segment_ord: u32, leading_terms_found: bool,
//!   completions: Vec<(Vec<u8>, TermInfo)> }`: the walk's list per segment, in
//!   `searcher.segment_readers()` order, keys as the dictionary stores them (no field prefix).
//!   When a leading term is not a term of the segment, `leading_terms_found` is false and
//!   `completions` is empty.
//! - `crate::leaf::PhrasePrefixListBudget` (`Send + Sync`): `charge_slots(&self, segment_ord:
//!   u32, new_capacity: usize, bytes: usize) -> bool`, asked before the list grows to
//!   `new_capacity` slots for the growth's bytes; `charge_entry(&self, segment_ord: u32,
//!   entry_index: usize, bytes: usize) -> bool`, asked once per retained entry before it is
//!   held, for its key bytes and its separately allocated dictionary record; `release(&self,
//!   bytes: usize)`, giving back bytes it was granted. `false` is a refusal.
//! - `crate::leaf::PhrasePrefixListRefused { request_index: usize, segment_ord: u32,
//!   terms_taken: usize }`: the error (`anyhow` downcast) a refusal that stands produces when
//!   every leading term was found. A refusal while a leading term is absent is dropped and the
//!   outcome is `Ok`.

use std::collections::BTreeMap;
use std::ops::{Bound, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use quickwit_common::uri::Uri;
use quickwit_directories::{
    CachingDirectory, HotDirectory, StorageDirectory, list_index_files, write_hotcache,
};
use quickwit_doc_mapper::{TermRange, WarmupInfo};
use quickwit_storage::{
    BulkDeleteError, OwnedBytes, PutPayload, RamStorage, SendableAsync, Storage, StorageResult,
};
use tantivy::collector::Count;
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{Directory, RamDirectory};
use tantivy::indexer::NoMergePolicy;
use tantivy::postings::TermInfo;
use tantivy::query::PhrasePrefixQuery;
use tantivy::schema::{Field, Schema, TEXT};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term};
use tokio::sync::watch;

// Assumed FORK-22 API (see the module documentation).
use crate::leaf::{
    PhrasePrefixListBudget, PhrasePrefixListRefused, PhrasePrefixWarmupOutcome,
    PhrasePrefixWarmupRequest, SegmentCompletions, warmup, warmup_phrase_prefix,
};

const CAP: usize = 50;
const SETTLE_STEP: Duration = Duration::from_millis(50);
const WAIT_LIMIT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------------------------
// Recording storage with a per-read gate.
// ---------------------------------------------------------------------------------------------

/// One ranged read as storage saw it. `start_seq` and `finish_seq` share one counter, so
/// `a.finish_seq < b.start_seq` means `b` was sent after `a`'s bytes arrived.
#[derive(Clone, Debug)]
struct ReadRecord {
    path: PathBuf,
    range: Range<usize>,
    start_seq: u64,
    finish_seq: Option<u64>,
}

impl ReadRecord {
    fn ext(&self) -> &str {
        ext_of(&self.path)
    }

    fn key(&self) -> (PathBuf, usize, usize) {
        (self.path.clone(), self.range.start, self.range.end)
    }
}

fn ext_of(path: &Path) -> &str {
    path.extension().and_then(|ext| ext.to_str()).unwrap_or("")
}

type ReadMatcher = Box<dyn Fn(&Path, &Range<usize>) -> bool + Send + Sync>;

struct Hold {
    matches: ReadMatcher,
    taken: AtomicBool,
    arrived: watch::Sender<bool>,
    release: watch::Receiver<bool>,
}

/// The test's side of a held read.
struct HoldHandle {
    arrived: watch::Receiver<bool>,
    release: watch::Sender<bool>,
}

impl HoldHandle {
    async fn wait_arrived(&mut self) {
        tokio::time::timeout(WAIT_LIMIT, self.arrived.wait_for(|arrived| *arrived))
            .await
            .expect("the held read was never sent")
            .expect("the storage dropped the hold");
    }

    fn release(&self) {
        self.release.send_replace(true);
    }
}

struct RecordingStorage {
    inner: Arc<dyn Storage>,
    seq: AtomicU64,
    reads: Mutex<Vec<ReadRecord>>,
    holds: Mutex<Vec<Arc<Hold>>>,
}

impl std::fmt::Debug for RecordingStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingStorage").finish()
    }
}

impl RecordingStorage {
    fn new(inner: Arc<dyn Storage>) -> Self {
        RecordingStorage {
            inner,
            seq: AtomicU64::new(0),
            reads: Mutex::new(Vec::new()),
            holds: Mutex::new(Vec::new()),
        }
    }

    /// Holds the first read for which `matches` is true until the handle is released.
    fn hold(&self, matches: impl Fn(&Path, &Range<usize>) -> bool + Send + Sync + 'static) -> HoldHandle {
        let (arrived_tx, arrived_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        self.holds.lock().unwrap().push(Arc::new(Hold {
            matches: Box::new(matches),
            taken: AtomicBool::new(false),
            arrived: arrived_tx,
            release: release_rx,
        }));
        HoldHandle {
            arrived: arrived_rx,
            release: release_tx,
        }
    }

    fn reads(&self) -> Vec<ReadRecord> {
        let mut reads = self.reads.lock().unwrap().clone();
        reads.sort_by_key(|read| read.start_seq);
        reads
    }

    fn clear(&self) {
        self.reads.lock().unwrap().clear();
    }

    async fn recorded_slice(&self, path: &Path, range: Range<usize>) -> StorageResult<OwnedBytes> {
        let start_seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let index = {
            let mut reads = self.reads.lock().unwrap();
            reads.push(ReadRecord {
                path: path.to_path_buf(),
                range: range.clone(),
                start_seq,
                finish_seq: None,
            });
            reads.len() - 1
        };
        let hold_opt = self
            .holds
            .lock()
            .unwrap()
            .iter()
            .find(|hold| (hold.matches)(path, &range) && !hold.taken.load(Ordering::SeqCst))
            .cloned();
        if let Some(hold) = hold_opt {
            if !hold.taken.swap(true, Ordering::SeqCst) {
                hold.arrived.send_replace(true);
                let mut release = hold.release.clone();
                let _ = release.wait_for(|released| *released).await;
            }
        }
        let result = self.inner.get_slice(path, range).await;
        let finish_seq = self.seq.fetch_add(1, Ordering::SeqCst);
        if let Some(read) = self.reads.lock().unwrap().get_mut(index) {
            read.finish_seq = Some(finish_seq);
        }
        result
    }
}

#[async_trait]
impl Storage for RecordingStorage {
    async fn check_connectivity(&self) -> anyhow::Result<()> {
        self.inner.check_connectivity().await
    }

    async fn put(&self, path: &Path, payload: Box<dyn PutPayload>) -> StorageResult<()> {
        self.inner.put(path, payload).await
    }

    async fn copy_to(&self, path: &Path, output: &mut dyn SendableAsync) -> StorageResult<()> {
        self.inner.copy_to(path, output).await
    }

    async fn get_slice(&self, path: &Path, range: Range<usize>) -> StorageResult<OwnedBytes> {
        self.recorded_slice(path, range).await
    }

    async fn get_slice_stream(
        &self,
        path: &Path,
        range: Range<usize>,
    ) -> StorageResult<Box<dyn tokio::io::AsyncRead + Send + Unpin>> {
        let bytes = self.recorded_slice(path, range).await?;
        Ok(Box::new(std::io::Cursor::new(bytes)))
    }

    async fn get_all(&self, path: &Path) -> StorageResult<OwnedBytes> {
        let num_bytes = self.inner.file_num_bytes(path).await? as usize;
        self.recorded_slice(path, 0..num_bytes).await
    }

    async fn delete(&self, path: &Path) -> StorageResult<()> {
        self.inner.delete(path).await
    }

    async fn bulk_delete<'a>(&self, paths: &[&'a Path]) -> Result<(), BulkDeleteError> {
        self.inner.bulk_delete(paths).await
    }

    async fn file_num_bytes(&self, path: &Path) -> StorageResult<u64> {
        self.inner.file_num_bytes(path).await
    }

    fn uri(&self) -> &Uri {
        self.inner.uri()
    }
}

/// Waits until no read has been sent or finished for one step.
async fn settle(storage: &RecordingStorage) {
    let mut last = (usize::MAX, usize::MAX);
    loop {
        let reads = storage.reads();
        let now = (
            reads.len(),
            reads.iter().filter(|read| read.finish_seq.is_some()).count(),
        );
        if now == last {
            return;
        }
        last = now;
        tokio::time::sleep(SETTLE_STEP).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Scripted list budget.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ask {
    Slots {
        segment_ord: u32,
        new_capacity: usize,
        bytes: usize,
    },
    Entry {
        segment_ord: u32,
        entry_index: usize,
        bytes: usize,
    },
    Release {
        bytes: usize,
    },
}

/// Answers each charge by its callback index (0-based, slots and entries counted together):
/// `refuse(index, &ask)` true refuses it. Records every ask, the refused ones included.
struct ScriptedListBudget {
    asks: Mutex<Vec<(Ask, bool)>>,
    next_index: AtomicU64,
    refuse: Box<dyn Fn(usize, &Ask) -> bool + Send + Sync>,
}

impl ScriptedListBudget {
    fn granting() -> Arc<Self> {
        Self::refusing(|_, _| false)
    }

    fn refusing(refuse: impl Fn(usize, &Ask) -> bool + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(ScriptedListBudget {
            asks: Mutex::new(Vec::new()),
            next_index: AtomicU64::new(0),
            refuse: Box::new(refuse),
        })
    }

    fn charge(&self, ask: Ask) -> bool {
        let index = self.next_index.fetch_add(1, Ordering::SeqCst) as usize;
        let refused = (self.refuse)(index, &ask);
        self.asks.lock().unwrap().push((ask, !refused));
        !refused
    }

    fn asks(&self) -> Vec<(Ask, bool)> {
        self.asks.lock().unwrap().clone()
    }

    /// Bytes granted and not given back.
    fn outstanding(&self) -> i64 {
        self.asks()
            .iter()
            .map(|(ask, granted)| match ask {
                Ask::Slots { bytes, .. } | Ask::Entry { bytes, .. } if *granted => *bytes as i64,
                Ask::Release { bytes } => -(*bytes as i64),
                _ => 0,
            })
            .sum()
    }
}

impl PhrasePrefixListBudget for ScriptedListBudget {
    fn charge_slots(&self, segment_ord: u32, new_capacity: usize, bytes: usize) -> bool {
        self.charge(Ask::Slots {
            segment_ord,
            new_capacity,
            bytes,
        })
    }

    fn charge_entry(&self, segment_ord: u32, entry_index: usize, bytes: usize) -> bool {
        self.charge(Ask::Entry {
            segment_ord,
            entry_index,
            bytes,
        })
    }

    fn release(&self, bytes: usize) {
        self.asks.lock().unwrap().push((Ask::Release { bytes }, true));
    }
}

// ---------------------------------------------------------------------------------------------
// Fixtures.
// ---------------------------------------------------------------------------------------------

/// Filler terms (`m00000`..) sort between the `bro` range and `quick`/`swift`, so the leading
/// lookup and the prefix range read different dictionary blocks (an sstable block holds about
/// 4,000 bytes) and a held read can be chosen by its range.
const FILLER_TERMS: usize = 3_000;

struct Fixture {
    index: Index,
    field: Field,
    files: Vec<(PathBuf, Vec<u8>)>,
    hotcache: Vec<u8>,
}

/// B(N) of the scenario list, fork form: document i < N is `<leading> bro%05d`; then
/// documents `lorem m%05d` for the filler terms; with several segments, document i is in
/// segment i mod `segments`. `leading` is `quick` (the query's leading
/// token, present) or `swift` (B(N, absent): `quick` is not a term).
fn b_fixture(num_completions: usize, leading: &str, segments: usize) -> Fixture {
    let mut docs: Vec<String> = (0..num_completions)
        .map(|i| format!("{leading} bro{i:05}"))
        .collect();
    docs.extend((0..FILLER_TERMS).map(|i| format!("lorem m{i:05}")));
    build_split(&docs, segments)
}

fn build_split(docs: &[String], segments: usize) -> Fixture {
    let mut schema_builder = Schema::builder();
    let field = schema_builder.add_text_field("msg", TEXT);
    let schema = schema_builder.build();
    let ram_directory = RamDirectory::create();
    let index = Index::open_or_create(ram_directory.clone(), schema).unwrap();
    {
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000).unwrap();
        writer.set_merge_policy(Box::new(NoMergePolicy));
        // Document i goes to segment i mod `segments`, so every segment holds completions.
        let segments = segments.max(1);
        for segment in 0..segments {
            for text in docs.iter().skip(segment).step_by(segments) {
                let mut doc = TantivyDocument::default();
                doc.add_text(field, text);
                writer.add_document(doc).unwrap();
            }
            writer.commit().unwrap();
        }
        writer.wait_merging_threads().unwrap();
    }
    let mut hotcache = Vec::new();
    write_hotcache(ram_directory.clone(), &mut hotcache).unwrap();
    let mut files = Vec::new();
    for path in list_index_files(&index).unwrap() {
        match ram_directory.open_read(&path) {
            Ok(file_slice) => {
                files.push((path, file_slice.read_bytes().unwrap().as_slice().to_vec()));
            }
            Err(OpenReadError::FileDoesNotExist(_)) => continue,
            Err(error) => panic!("cannot read {path:?}: {error}"),
        }
    }
    Fixture {
        index,
        field,
        files,
        hotcache,
    }
}

/// Opens the split cold over a fresh recording storage, as `leaf.rs` opens a split, and
/// clears the reads opening made.
fn open_cold(fixture: &Fixture) -> (Searcher, Arc<RecordingStorage>) {
    let mut builder = RamStorage::builder();
    for (path, bytes) in &fixture.files {
        builder = builder.put(path.to_str().unwrap(), bytes);
    }
    let storage = Arc::new(RecordingStorage::new(Arc::new(builder.build())));
    let directory = StorageDirectory::new(storage.clone());
    let caching_directory = CachingDirectory::new_unbounded(Arc::new(directory));
    let hot_directory =
        HotDirectory::open(caching_directory, OwnedBytes::new(fixture.hotcache.clone())).unwrap();
    let index = Index::open(hot_directory).unwrap();
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    let searcher = reader.searcher();
    storage.clear();
    (searcher, storage)
}

fn term(field: Field, text: &str) -> Term {
    Term::from_field_text(field, text)
}

fn prefix_end_term(field: Field, prefix: &str) -> Term {
    let mut end = prefix.as_bytes().to_vec();
    let last = end.last_mut().expect("empty prefix");
    assert!(*last < u8::MAX);
    *last += 1;
    let mut end_term = term(field, prefix);
    end_term.set_bytes(&end);
    end_term
}

/// Every term of the range per segment, in term order, with its dictionary record, read
/// synchronously from the in-memory index (the walk the reported list must equal).
fn range_terms(fixture: &Fixture, prefix: &str) -> Vec<Vec<(Vec<u8>, TermInfo)>> {
    let end = prefix_end_term(fixture.field, prefix);
    let searcher = fixture.index.reader().unwrap().searcher();
    searcher
        .segment_readers()
        .iter()
        .map(|segment_reader| {
            let inverted_index = segment_reader.inverted_index(fixture.field).unwrap();
            let mut stream = inverted_index
                .terms()
                .range()
                .ge(prefix.as_bytes())
                .lt(end.serialized_value_bytes())
                .into_stream()
                .unwrap();
            let mut terms = Vec::new();
            while stream.advance() {
                terms.push((stream.key().to_vec(), stream.value().clone()));
            }
            terms
        })
        .collect()
}

fn term_info(fixture: &Fixture, segment_ord: usize, text: &str) -> Option<TermInfo> {
    let searcher = fixture.index.reader().unwrap().searcher();
    searcher.segment_readers()[segment_ord]
        .inverted_index(fixture.field)
        .unwrap()
        .get_term_info(&term(fixture.field, text))
        .unwrap()
}

/// The warmup input a capped phrase-prefix node `"<leading…> <prefix>"*` gives today
/// (`quickwit-doc-mapper` `ExtractPrefixTermRanges::visit_phrase_prefix` and the query's
/// terms): the leading terms with positions, the prefix range with `limit: Some(50)`.
fn capped_info(field: Field, leading: &[&str], prefix: &str) -> WarmupInfo {
    let mut info = leading_only_info(field, leading);
    info.term_ranges_grouped_by_field
        .entry(field)
        .or_default()
        .insert(capped_range(field, prefix), true);
    info
}

fn capped_range(field: Field, prefix: &str) -> TermRange {
    TermRange {
        start: Bound::Included(term(field, prefix)),
        end: Bound::Excluded(prefix_end_term(field, prefix)),
        limit: Some(CAP as u64),
    }
}

fn leading_only_info(field: Field, leading: &[&str]) -> WarmupInfo {
    let mut info = WarmupInfo::default();
    let terms = info.terms_grouped_by_field.entry(field).or_default();
    for text in leading {
        terms.insert(term(field, text), true);
    }
    info
}

fn range_only_info(field: Field, prefix: &str) -> WarmupInfo {
    let mut info = WarmupInfo::default();
    info.term_ranges_grouped_by_field
        .entry(field)
        .or_default()
        .insert(capped_range(field, prefix), true);
    info
}

fn node_request(
    field: Field,
    leading: &[&str],
    prefix: &str,
    all_completions: bool,
) -> PhrasePrefixWarmupRequest {
    PhrasePrefixWarmupRequest {
        field,
        leading_terms: leading.iter().map(|text| term(field, text)).collect(),
        prefix: term(field, prefix),
        with_positions: true,
        all_completions,
    }
}

// ---------------------------------------------------------------------------------------------
// Runs.
// ---------------------------------------------------------------------------------------------

/// H-capped: the pinned warmer's reads for `info` on a fresh cold open.
async fn reference_reads(fixture: &Fixture, info: &WarmupInfo) -> Vec<ReadRecord> {
    let (searcher, storage) = open_cold(fixture);
    warmup(&searcher, info).await.unwrap();
    storage.reads()
}

struct NodeRun {
    searcher: Searcher,
    storage: Arc<RecordingStorage>,
    outcome: anyhow::Result<Vec<PhrasePrefixWarmupOutcome>>,
}

/// The node `"quick bro"*` (or `leading`) warmed through the FORK-22 entry, with its leading
/// terms in the warmup input and no range entry of its own.
async fn run_node(
    fixture: &Fixture,
    leading: &[&str],
    prefix: &str,
    all_completions: bool,
    budget: Arc<ScriptedListBudget>,
) -> NodeRun {
    let (searcher, storage) = open_cold(fixture);
    let info = leading_only_info(fixture.field, leading);
    let requests = vec![node_request(fixture.field, leading, prefix, all_completions)];
    let outcome = warmup_phrase_prefix(&searcher, &info, &requests, budget).await;
    NodeRun {
        searcher,
        storage,
        outcome,
    }
}

/// Multiset of (file, start, end).
fn request_set(reads: &[ReadRecord]) -> BTreeMap<(PathBuf, usize, usize), usize> {
    let mut set = BTreeMap::new();
    for read in reads {
        *set.entry(read.key()).or_insert(0) += 1;
    }
    set
}

/// Per file, the ranges in the order they were sent.
fn per_file_order(reads: &[ReadRecord]) -> BTreeMap<PathBuf, Vec<Range<usize>>> {
    let mut order: BTreeMap<PathBuf, Vec<Range<usize>>> = BTreeMap::new();
    for read in reads {
        order.entry(read.path.clone()).or_default().push(read.range.clone());
    }
    order
}

/// Reads of `reads` beyond the multiset `base`.
fn extra_reads(reads: &[ReadRecord], base: &[ReadRecord]) -> Vec<ReadRecord> {
    let mut remaining = request_set(base);
    let mut extra = Vec::new();
    for read in reads {
        match remaining.get_mut(&read.key()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => extra.push(read.clone()),
        }
    }
    extra
}

fn of_ext<'a>(reads: &'a [ReadRecord], ext: &'a str) -> impl Iterator<Item = &'a ReadRecord> + 'a {
    reads.iter().filter(move |read| read.ext() == ext)
}

fn find_read<'a>(reads: &'a [ReadRecord], ext: &str, range: &Range<usize>) -> Option<&'a ReadRecord> {
    reads
        .iter()
        .find(|read| read.ext() == ext && read.range == *range)
}

/// The dictionary read of the leading lookup: the `.term` read the pinned warmer makes for the
/// leading terms alone.
async fn leading_dictionary_reads(fixture: &Fixture, leading: &[&str]) -> Vec<ReadRecord> {
    let reads = reference_reads(fixture, &leading_only_info(fixture.field, leading)).await;
    of_ext(&reads, "term").cloned().collect()
}

async fn range_dictionary_reads(fixture: &Fixture, prefix: &str) -> Vec<ReadRecord> {
    let reads = reference_reads(fixture, &range_only_info(fixture.field, prefix)).await;
    of_ext(&reads, "term").cloned().collect()
}

fn covered(reads: &[&ReadRecord], range: &Range<usize>) -> bool {
    let mut ranges: Vec<Range<usize>> = reads.iter().map(|read| read.range.clone()).collect();
    ranges.sort_by_key(|range| range.start);
    let mut reached = range.start;
    for candidate in ranges {
        if candidate.start <= reached && candidate.end > reached {
            reached = candidate.end;
        }
    }
    reached >= range.end
}

fn assert_list_equals_walk(outcome: &PhrasePrefixWarmupOutcome, expected: &[Vec<(Vec<u8>, TermInfo)>]) {
    assert_eq!(outcome.per_segment.len(), expected.len(), "one list per segment");
    for (segment_ord, (segment, expected_terms)) in
        outcome.per_segment.iter().zip(expected).enumerate()
    {
        let segment: &SegmentCompletions = segment;
        assert_eq!(segment.segment_ord as usize, segment_ord);
        assert!(segment.leading_terms_found);
        assert_eq!(
            &segment.completions, expected_terms,
            "segment {segment_ord}: every term of the range, in term order, with keys and records"
        );
    }
}

/// The budget was asked before each list growth for the capacity it grows to, and once per
/// entry, from the first entry on, per segment; no slot byte asked twice.
fn assert_list_charges(asks: &[(Ask, bool)], expected: &[Vec<(Vec<u8>, TermInfo)>]) {
    for (segment_ord, expected_terms) in expected.iter().enumerate() {
        let segment_ord = segment_ord as u32;
        let mut capacity = 0usize;
        let mut slot_bytes = 0usize;
        let mut slot_size: Option<usize> = None;
        let mut next_entry = 0usize;
        for (ask, granted) in asks {
            assert!(*granted, "the granting budget refused nothing");
            match ask {
                Ask::Slots {
                    segment_ord: ord,
                    new_capacity,
                    bytes,
                } if *ord == segment_ord => {
                    assert!(*new_capacity > capacity, "a growth asks for a larger capacity");
                    let grown = new_capacity - capacity;
                    let size = bytes / grown;
                    assert_eq!(size * grown, *bytes, "a growth is charged by whole slots");
                    assert_eq!(*slot_size.get_or_insert(size), size, "one slot size");
                    slot_bytes += bytes;
                    capacity = *new_capacity;
                }
                Ask::Entry {
                    segment_ord: ord,
                    entry_index,
                    bytes,
                } if *ord == segment_ord => {
                    assert_eq!(*entry_index, next_entry, "one ask per entry, in term order");
                    assert!(
                        *entry_index < capacity,
                        "the entry's slot was charged before the entry"
                    );
                    let key_len = expected_terms[*entry_index].0.len();
                    assert!(*bytes >= key_len, "the entry's ask covers its key bytes");
                    next_entry += 1;
                }
                _ => {}
            }
        }
        assert_eq!(next_entry, expected_terms.len(), "an ask for every entry");
        if let Some(size) = slot_size {
            assert_eq!(slot_bytes, capacity * size, "slot storage charged by capacity, once");
        } else {
            assert!(expected_terms.is_empty());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// S49-38: the warmer at the limit.
// ---------------------------------------------------------------------------------------------

const S49_38_SIZES: [usize; 6] = [0, 1, 49, 50, 51, 20_000];

// @spec FORK-22, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_38_not_asking_keeps_todays_requests_and_order() {
    for &n in &S49_38_SIZES {
        let fixture = b_fixture(n, "quick", 1);
        let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
        let budget = ScriptedListBudget::granting();
        let run = run_node(&fixture, &["quick"], "bro", false, budget.clone()).await;
        run.outcome.unwrap();
        let reads = run.storage.reads();
        assert_eq!(request_set(&reads), request_set(&capped), "n = {n}: today's requests");
        assert_eq!(per_file_order(&reads), per_file_order(&capped), "n = {n}: today's order");
        assert!(budget.asks().is_empty(), "n = {n}: a caller not asking is not charged");
    }
}

// @spec FORK-22, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_38_asking_reports_every_term_in_order_per_segment() {
    for &n in &S49_38_SIZES {
        for segments in [1, 2] {
            let fixture = b_fixture(n, "quick", segments);
            let expected = range_terms(&fixture, "bro");
            assert_eq!(expected.iter().map(Vec::len).sum::<usize>(), n);
            let budget = ScriptedListBudget::granting();
            let run = run_node(&fixture, &["quick"], "bro", true, budget.clone()).await;
            let outcomes = run.outcome.unwrap();
            assert_eq!(outcomes.len(), 1);
            assert_list_equals_walk(&outcomes[0], &expected);
            assert_list_charges(&budget.asks(), &expected);
        }
    }
}

// @spec FORK-22, CORE-SRCH-WARM-015, CORE-QRY-IQ-045
#[tokio::test]
async fn s49_38_asking_up_to_50_issues_the_capped_requests() {
    for n in [0, 1, 49, 50] {
        let fixture = b_fixture(n, "quick", 1);
        let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
        let run = run_node(&fixture, &["quick"], "bro", true, ScriptedListBudget::granting()).await;
        run.outcome.unwrap();
        assert_eq!(
            request_set(&run.storage.reads()),
            request_set(&capped),
            "n = {n}: the capped warmer's requests, file and range"
        );
    }
}

// @spec FORK-22, CORE-SRCH-WARM-015, CORE-QRY-IQ-040
#[tokio::test]
async fn s49_38_asking_beyond_50_reads_the_rest_after_the_leading_lookup() {
    for n in [51, 20_000] {
        let fixture = b_fixture(n, "quick", 1);
        let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
        let leading_term_reads = leading_dictionary_reads(&fixture, &["quick"]).await;
        assert_eq!(leading_term_reads.len(), 1, "fixture: one block holds `quick`");
        let leading_range = leading_term_reads[0].range.clone();
        let terms = &range_terms(&fixture, "bro")[0];
        let first_50_postings = terms[0].1.postings_range.start..terms[CAP - 1].1.postings_range.end;
        let first_50_positions =
            terms[0].1.positions_range.start..terms[CAP - 1].1.positions_range.end;
        let rest_postings = terms[CAP].1.postings_range.start..terms[n - 1].1.postings_range.end;
        let rest_positions = terms[CAP].1.positions_range.start..terms[n - 1].1.positions_range.end;

        // Hold the leading lookup: nothing beyond the capped requests is sent, and the first
        // 50 completions' reads are sent without waiting on it.
        let (searcher, storage) = open_cold(&fixture);
        let mut hold = storage.hold(move |path, range| ext_of(path) == "term" && *range == leading_range);
        let info = leading_only_info(fixture.field, &["quick"]);
        let requests = vec![node_request(fixture.field, &["quick"], "bro", true)];
        let budget = ScriptedListBudget::granting();
        let task = {
            let searcher = searcher.clone();
            let budget = budget.clone();
            tokio::spawn(async move {
                warmup_phrase_prefix(&searcher, &info, &requests, budget).await
            })
        };
        hold.wait_arrived().await;
        settle(&storage).await;
        let while_held = storage.reads();
        assert!(
            extra_reads(&while_held, &capped).is_empty(),
            "n = {n}: only capped requests before the leading lookup returns"
        );
        assert!(
            find_read(&while_held, "idx", &first_50_postings).is_some(),
            "n = {n}: the first 50 postings in the capped warmer's one read, not waiting"
        );
        assert!(
            find_read(&while_held, "pos", &first_50_positions).is_some(),
            "n = {n}: the first 50 positions in the capped warmer's one read, not waiting"
        );
        assert!(
            budget.asks().iter().all(|(ask, _)| match ask {
                Ask::Entry { entry_index, .. } => *entry_index < CAP,
                _ => true,
            }),
            "n = {n}: no entry beyond the 50th is taken before the leading lookup returns"
        );
        hold.release();
        let outcomes = task.await.unwrap().unwrap();
        assert_list_equals_walk(&outcomes[0], &range_terms(&fixture, "bro"));

        let reads = storage.reads();
        let leading_read = reads
            .iter()
            .find(|read| read.ext() == "term" && read.range == leading_term_reads[0].range)
            .unwrap();
        let leading_finished = leading_read.finish_seq.unwrap();
        let extra = extra_reads(&reads, &capped);
        assert!(!extra.is_empty());
        for read in &extra {
            assert!(
                read.start_seq > leading_finished,
                "n = {n}: {read:?} was sent before the leading lookup's read ended"
            );
        }
        let extra_postings: Vec<&ReadRecord> = of_ext(&extra, "idx").collect();
        let extra_positions: Vec<&ReadRecord> = of_ext(&extra, "pos").collect();
        assert!(covered(&extra_postings, &rest_postings), "n = {n}: the rest's postings");
        assert!(covered(&extra_positions, &rest_positions), "n = {n}: the rest's positions");
        drop(searcher);
    }
}

// ---------------------------------------------------------------------------------------------
// S49-41 (fork form): the 50th completion ends a dictionary block. Owner ruling SCEN-49-COORD
// (Q6): B(50) whose 50th completion is the last key of its block issues exactly the capped
// query's requests; no further dictionary block is read.
// ---------------------------------------------------------------------------------------------

/// Completion keys padded to 35 bytes (under the default tokenizer's 40-byte limit) so that
/// prefix compression keeps little of them.
const BLOCK_END_PAD: usize = 27;

fn padded_completion(i: usize) -> String {
    format!("bro{i:05}{}", "x".repeat(BLOCK_END_PAD))
}

/// B(N) with `a_fillers` padded terms sorting before `bro` in the first dictionary block, so
/// their number moves the block boundary across the range.
fn b_fixture_shifted(num_completions: usize, a_fillers: usize) -> Fixture {
    let mut docs: Vec<String> = (0..a_fillers)
        .map(|i| format!("lorem a{i:05}{}", "y".repeat(BLOCK_END_PAD)))
        .collect();
    docs.extend((0..num_completions).map(|i| format!("quick {}", padded_completion(i))));
    docs.extend((0..FILLER_TERMS).map(|i| format!("lorem m{i:05}")));
    build_split(&docs, 1)
}

/// Whether two keys lie in one sstable block of segment 0's dictionary.
fn same_block(fixture: &Fixture, left: &[u8], right: &[u8]) -> bool {
    let searcher = fixture.index.reader().unwrap().searcher();
    let inverted_index = searcher.segment_readers()[0]
        .inverted_index(fixture.field)
        .unwrap();
    let block_of = |key: &[u8]| {
        inverted_index
            .terms()
            .file_slice_for_range((Bound::Included(key), Bound::Included(key)), None)
            .read_bytes()
            .unwrap()
            .as_slice()
            .to_vec()
    };
    block_of(left) == block_of(right)
}

/// The B(N) whose 50th completion is the last key of its block: the first filler count for
/// which the 50th completion and the key after it lie in different blocks while the 49th and
/// the 50th share one.
fn b_fixture_block_end(num_completions: usize) -> Fixture {
    let fiftieth = padded_completion(CAP - 1);
    let forty_ninth = padded_completion(CAP - 2);
    let next_key = if num_completions > CAP {
        padded_completion(CAP)
    } else {
        "lorem".to_string()
    };
    for a_fillers in 0..400 {
        let fixture = b_fixture_shifted(num_completions, a_fillers);
        if same_block(&fixture, forty_ninth.as_bytes(), fiftieth.as_bytes())
            && !same_block(&fixture, fiftieth.as_bytes(), next_key.as_bytes())
        {
            return fixture;
        }
    }
    panic!("no filler count puts the 50th completion at the end of its block");
}

// @spec FORK-22, CORE-QRY-IQ-045, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_41_fiftieth_completion_ending_a_block_reads_no_further_block() {
    let fixture = b_fixture_block_end(50);
    let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
    let budget = ScriptedListBudget::granting();
    let run = run_node(&fixture, &["quick"], "bro", true, budget.clone()).await;
    let outcomes = run.outcome.unwrap();
    let expected = range_terms(&fixture, "bro");
    assert_eq!(expected[0].len(), 50);
    assert_list_equals_walk(&outcomes[0], &expected);
    assert_list_charges(&budget.asks(), &expected);
    let reads = run.storage.reads();
    assert_eq!(
        request_set(&reads),
        request_set(&capped),
        "exactly the capped query's requests, file and range"
    );
    assert_eq!(
        of_ext(&reads, "term").count(),
        of_ext(&capped, "term").count(),
        "no further dictionary block is read"
    );
}

// @spec FORK-22, CORE-QRY-IQ-045, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_41_fifty_first_completion_past_a_block_end_is_found_after_the_leading_lookup() {
    let fixture = b_fixture_block_end(51);
    let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
    let leading = leading_dictionary_reads(&fixture, &["quick"]).await;
    assert_eq!(leading.len(), 1);
    let run = run_node(&fixture, &["quick"], "bro", true, ScriptedListBudget::granting()).await;
    let outcomes = run.outcome.unwrap();
    assert_list_equals_walk(&outcomes[0], &range_terms(&fixture, "bro"));
    let reads = run.storage.reads();
    let leading_finished = reads
        .iter()
        .find(|read| read.ext() == "term" && read.range == leading[0].range)
        .and_then(|read| read.finish_seq)
        .unwrap();
    let extra = extra_reads(&reads, &capped);
    assert!(!extra.is_empty(), "the 51st completion is read");
    for read in &extra {
        assert!(
            read.start_seq > leading_finished,
            "{read:?}: made only after the leading lookup found a term"
        );
    }
    let fifty_first = range_terms(&fixture, "bro")[0][CAP].1.clone();
    let extra_postings: Vec<&ReadRecord> = of_ext(&extra, "idx").collect();
    let extra_positions: Vec<&ReadRecord> = of_ext(&extra, "pos").collect();
    assert!(covered(&extra_postings, &fifty_first.postings_range));
    assert!(covered(&extra_positions, &fifty_first.positions_range));
}

// ---------------------------------------------------------------------------------------------
// S49-39: concurrency of the first 50 is the capped query's.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Held {
    LeadingDictionary,
    RangeDictionary,
    CompletionPostings,
    CompletionPositions,
}

#[derive(Clone, Copy, Debug)]
enum Warmer {
    /// The pinned warmer on the capped node (control: the harness itself).
    Capped,
    /// The FORK-22 entry asking for all completions.
    AllCompletions,
}

struct S49_39Reads {
    leading_dictionary: Range<usize>,
    range_dictionary: Range<usize>,
    completion_postings: Range<usize>,
    completion_positions: Range<usize>,
    leading_postings: Range<usize>,
    leading_positions: Range<usize>,
}

fn started(reads: &[ReadRecord], ext: &str, range: &Range<usize>) -> bool {
    find_read(reads, ext, range).is_some()
}

async fn s49_39_run(fixture: &Fixture, ids: &S49_39Reads, held: Held, warmer: Warmer) {
    let capped_info = capped_info(fixture.field, &["quick"], "bro");
    let capped = reference_reads(fixture, &capped_info).await;
    let (searcher, storage) = open_cold(fixture);
    let (held_ext, held_range) = match held {
        Held::LeadingDictionary => ("term", ids.leading_dictionary.clone()),
        Held::RangeDictionary => ("term", ids.range_dictionary.clone()),
        Held::CompletionPostings => ("idx", ids.completion_postings.clone()),
        Held::CompletionPositions => ("pos", ids.completion_positions.clone()),
    };
    let hold_range = held_range.clone();
    let mut hold = storage.hold(move |path, range| ext_of(path) == held_ext && *range == hold_range);
    let task = {
        let searcher = searcher.clone();
        let field = fixture.field;
        tokio::spawn(async move {
            match warmer {
                Warmer::Capped => warmup(&searcher, &capped_info).await.map(|_| ()),
                Warmer::AllCompletions => {
                    let info = leading_only_info(field, &["quick"]);
                    let requests = vec![node_request(field, &["quick"], "bro", true)];
                    warmup_phrase_prefix(&searcher, &info, &requests, ScriptedListBudget::granting())
                        .await
                        .map(|_| ())
                }
            }
        })
    };
    hold.wait_arrived().await;
    settle(&storage).await;
    let reads = storage.reads();
    let context = format!("{warmer:?}, holding {held:?}");
    // Every read that does not wait on the held one has started.
    match held {
        Held::LeadingDictionary => {
            assert!(started(&reads, "term", &ids.range_dictionary), "{context}: prefix range read");
            assert!(started(&reads, "idx", &ids.completion_postings), "{context}: completion postings");
            assert!(started(&reads, "pos", &ids.completion_positions), "{context}: completion positions");
        }
        Held::RangeDictionary => {
            assert!(started(&reads, "term", &ids.leading_dictionary), "{context}: leading lookup");
            assert!(started(&reads, "idx", &ids.leading_postings), "{context}: leading postings");
            assert!(started(&reads, "pos", &ids.leading_positions), "{context}: leading positions");
            // The completion's reads wait on the prefix blocks.
            assert!(!started(&reads, "idx", &ids.completion_postings), "{context}");
            assert!(!started(&reads, "pos", &ids.completion_positions), "{context}");
        }
        Held::CompletionPostings | Held::CompletionPositions => {
            assert!(started(&reads, "term", &ids.leading_dictionary), "{context}: leading lookup");
            assert!(started(&reads, "term", &ids.range_dictionary), "{context}: prefix range read");
            assert!(started(&reads, "idx", &ids.leading_postings), "{context}: leading postings");
            assert!(started(&reads, "pos", &ids.leading_positions), "{context}: leading positions");
            assert!(started(&reads, "idx", &ids.completion_postings), "{context}: completion postings");
            assert!(started(&reads, "pos", &ids.completion_positions), "{context}: completion positions");
        }
    }
    hold.release();
    task.await.unwrap().unwrap();
    assert_eq!(
        request_set(&storage.reads()),
        request_set(&capped),
        "{context}: the capped query's requests"
    );
    // No index read after warmup: the query runs from what warmup fetched (a synchronous
    // `StorageDirectory` read would fail the search).
    let before = storage.reads().len();
    let query = PhrasePrefixQuery::new(vec![term(fixture.field, "quick"), term(fixture.field, "bro")]);
    let count = searcher.search(&query, &Count).unwrap();
    assert_eq!(count, 1, "{context}");
    assert_eq!(storage.reads().len(), before, "{context}: post-warmup index reads");
}

// @spec FORK-22, CORE-SRCH-WARM-015, CORE-QRY-IQ-045
#[tokio::test]
async fn s49_39_first_50_reads_overlap_as_the_capped_query_does() {
    let fixture = b_fixture(1, "quick", 1);
    let leading = leading_dictionary_reads(&fixture, &["quick"]).await;
    let range = range_dictionary_reads(&fixture, "bro").await;
    assert_eq!(leading.len(), 1, "fixture: the leading lookup reads one block");
    assert_eq!(range.len(), 1, "fixture: the prefix range reads one block");
    assert_ne!(leading[0].range, range[0].range, "fixture: the reads are told apart by range");
    let completion = term_info(&fixture, 0, "bro00000").unwrap();
    let quick = term_info(&fixture, 0, "quick").unwrap();
    let ids = S49_39Reads {
        leading_dictionary: leading[0].range.clone(),
        range_dictionary: range[0].range.clone(),
        completion_postings: completion.postings_range.clone(),
        completion_positions: completion.positions_range.clone(),
        leading_postings: quick.postings_range.clone(),
        leading_positions: quick.positions_range.clone(),
    };
    for warmer in [Warmer::Capped, Warmer::AllCompletions] {
        for held in [
            Held::LeadingDictionary,
            Held::RangeDictionary,
            Held::CompletionPostings,
            Held::CompletionPositions,
        ] {
            s49_39_run(&fixture, &ids, held, warmer).await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// S49-35 (request-equality half): 49, 50, 51.
// ---------------------------------------------------------------------------------------------

// @spec FORK-22, CORE-QRY-IQ-040, CORE-QRY-IQ-045, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_35_requests_at_49_50_and_51() {
    for n in [49, 50] {
        let fixture = b_fixture(n, "quick", 1);
        let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
        let run = run_node(&fixture, &["quick"], "bro", true, ScriptedListBudget::granting()).await;
        let outcomes = run.outcome.unwrap();
        assert_eq!(outcomes[0].per_segment[0].completions.len(), n);
        let reads = run.storage.reads();
        assert_eq!(request_set(&reads), request_set(&capped), "n = {n}: file and range");
        assert_eq!(
            of_ext(&reads, "term").count(),
            of_ext(&capped, "term").count(),
            "n = {n}: the prefix range walked once, no second dictionary read"
        );
    }

    let fixture = b_fixture(51, "quick", 1);
    let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
    let leading = leading_dictionary_reads(&fixture, &["quick"]).await;
    let fifty_first = range_terms(&fixture, "bro")[0][CAP].1.clone();
    let run = run_node(&fixture, &["quick"], "bro", true, ScriptedListBudget::granting()).await;
    let outcomes = run.outcome.unwrap();
    assert_eq!(outcomes[0].per_segment[0].completions.len(), 51);
    let reads = run.storage.reads();
    let leading_finished = reads
        .iter()
        .find(|read| read.ext() == "term" && read.range == leading[0].range)
        .and_then(|read| read.finish_seq)
        .unwrap();
    let extra = extra_reads(&reads, &capped);
    assert!(!extra.is_empty(), "the 51st completion is read");
    for read in &extra {
        let within = match read.ext() {
            "idx" => {
                read.range.start >= fifty_first.postings_range.start
                    && read.range.end <= fifty_first.postings_range.end
            }
            "pos" => {
                read.range.start >= fifty_first.positions_range.start
                    && read.range.end <= fifty_first.positions_range.end
            }
            _ => false,
        };
        assert!(within, "{read:?}: reads for the 51st completion only");
        assert!(read.start_seq > leading_finished, "{read:?}: after the leading lookup ended");
    }
    let extra_postings: Vec<&ReadRecord> = of_ext(&extra, "idx").collect();
    let extra_positions: Vec<&ReadRecord> = of_ext(&extra, "pos").collect();
    assert!(covered(&extra_postings, &fifty_first.postings_range));
    assert!(covered(&extra_positions, &fifty_first.positions_range));
}

// ---------------------------------------------------------------------------------------------
// S49-40 (request-equality half): the leading token is absent and the range is long.
// ---------------------------------------------------------------------------------------------

// @spec FORK-22, CORE-QRY-IQ-040, CORE-QRY-IQ-045, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_40_absent_leading_token_reads_the_capped_dictionary_ranges() {
    // B(20000, absent): `swift` in every document, so the query's leading `quick` is no term.
    let fixture = b_fixture(20_000, "swift", 1);
    let capped = reference_reads(&fixture, &capped_info(fixture.field, &["quick"], "bro")).await;
    assert!(
        of_ext(&capped, "term").count() >= 2,
        "fixture: the capped stream reads more than one dictionary block"
    );
    // Granting, then refusing the first entry's charge (W-entry(1)). The denial of the
    // prefix-range dictionary read's reservation (R-dict) is a core reservation with no fork
    // counterpart; S49-40's R-dict run is a core test.
    let budgets = [
        ("granting", ScriptedListBudget::granting()),
        (
            "W-entry(1) refused",
            ScriptedListBudget::refusing(|_, ask| {
                matches!(ask, Ask::Entry { entry_index: 0, .. })
            }),
        ),
    ];
    for (label, budget) in budgets {
        let run = run_node(&fixture, &["quick"], "bro", true, budget.clone()).await;
        let outcomes = run
            .outcome
            .unwrap_or_else(|error| panic!("{label}: an absent leading term fails nothing: {error}"));
        for segment in &outcomes[0].per_segment {
            assert!(!segment.leading_terms_found, "{label}");
            assert!(segment.completions.is_empty(), "{label}: nothing kept for the node");
        }
        let reads = run.storage.reads();
        let dictionary = |reads: &[ReadRecord]| {
            request_set(&of_ext(reads, "term").cloned().collect::<Vec<_>>())
        };
        assert_eq!(
            dictionary(&reads),
            dictionary(&capped),
            "{label}: the dictionary byte ranges the capped stream reads"
        );
        for ext in ["idx", "pos"] {
            let ours: Vec<ReadRecord> = of_ext(&reads, ext).cloned().collect();
            let theirs: Vec<ReadRecord> = of_ext(&capped, ext).cloned().collect();
            assert!(
                extra_reads(&ours, &theirs).is_empty(),
                "{label}: no {ext} read beyond the first 50"
            );
        }
        let asks = budget.asks();
        assert!(
            asks.iter()
                .filter(|(ask, _)| matches!(ask, Ask::Entry { .. }))
                .count()
                <= CAP,
            "{label}: entry asks stop at 50"
        );
        assert_eq!(budget.outstanding(), 0, "{label}: released when the lookup returns");
        let _ = &run.searcher;
    }
}

// ---------------------------------------------------------------------------------------------
// Two nodes over one prefix range. Owner ruling SCEN-49-COORD (Q10): each phrase-prefix node
// walks and charges on its own; two nodes over one range make two walks.
// ---------------------------------------------------------------------------------------------

// @spec FORK-22, CORE-QRY-IQ-040, CORE-SRCH-WARM-015
#[tokio::test]
async fn s49_q10_two_nodes_over_one_range_walk_and_charge_each_on_its_own() {
    // `"quick bro"*` and `"lorem bro"*`: both leading terms are terms of the split.
    let fixture = b_fixture(60, "quick", 1);
    let expected = range_terms(&fixture, "bro");
    let (searcher, _storage) = open_cold(&fixture);
    let info = leading_only_info(fixture.field, &["quick", "lorem"]);
    let requests = vec![
        node_request(fixture.field, &["quick"], "bro", true),
        node_request(fixture.field, &["lorem"], "bro", true),
    ];
    let budget = ScriptedListBudget::granting();
    let outcomes = warmup_phrase_prefix(&searcher, &info, &requests, budget.clone())
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 2, "one outcome per node");
    for outcome in &outcomes {
        assert_list_equals_walk(outcome, &expected);
    }
    let asks = budget.asks();
    for entry in 0..60 {
        let count = asks
            .iter()
            .filter(|(ask, _)| {
                matches!(ask, Ask::Entry { entry_index, .. } if *entry_index == entry)
            })
            .count();
        assert_eq!(count, 2, "entry {entry} charged once per node");
    }
    let slot_asks = asks
        .iter()
        .filter(|(ask, _)| matches!(ask, Ask::Slots { new_capacity, .. } if *new_capacity >= 60))
        .count();
    assert!(slot_asks >= 2, "each node's list charges its own slot storage");
}

// A refusal that stands with every leading term found is `PhrasePrefixListRefused` (named
// here so the assumed error type is part of this file's contract; S49-21's failure half is a
// core test).
#[allow(dead_code)]
fn refused_terms_taken(error: &anyhow::Error) -> Option<usize> {
    error
        .downcast_ref::<PhrasePrefixListRefused>()
        .map(|refused| refused.terms_taken)
}
