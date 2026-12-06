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

//! Warmup of a phrase prefix that expands to every completion of its last term.
//!
//! The capped warmup of a phrase prefix (a [`TermRange`] of `term_ranges_grouped_by_field` with a
//! `limit`) warms the postings and positions of the first `limit` terms of the prefix range.
//! [`warm_up_phrase_prefix`] makes the same reads for those terms and walks the range once more
//! only past them: it keeps the terms its walk meets, in a list charged to a caller's budget
//! before it is held, and takes and warms the terms beyond the first `limit` only once every
//! leading term of the phrase is known to be a term of the segment. The caller builds the
//! phrase prefix query from that list (`tantivy::query::PhrasePrefixQuery::set_completions`), so
//! the prefix range is walked once for warmup and scoring together.

use std::future::Future;
use std::ops::Bound;
use std::sync::Arc;

use quickwit_doc_mapper::TermRange;
use tantivy::postings::TermInfo;
use tantivy::schema::{Field, Type};
use tantivy::{InvertedIndexReader, Term};

use crate::SearchError;

/// What a charge to a [`CompletionListBudget`] pays for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListChargeKind {
    /// The growth of the list's slots to `capacity`, before it grows.
    Slots { capacity: usize },
    /// The key of the list's `n`-th entry (from 1), before it is held.
    Entry { n: usize },
}

/// One charge of a segment's completion list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListCharge {
    /// The segment whose list grows.
    pub segment_ord: u32,
    pub kind: ListChargeKind,
    pub num_bytes: u64,
}

/// The caller's budget for the completion list a phrase-prefix warmup retains.
#[async_trait::async_trait]
pub trait CompletionListBudget: Send + Sync {
    /// Asks for `charge.num_bytes` more bytes, before the list holds them, saying what they pay
    /// for. Returns `true` to grant them. The walk awaits the answer, so a caller whose grant
    /// waits (on a host, or on memory others free) answers without blocking a runtime thread.
    async fn charge(&self, charge: ListCharge) -> bool;

    /// Gives back `num_bytes` that [`CompletionListBudget::charge`] granted.
    fn release(&self, num_bytes: u64);
}

/// The bytes a completion's key costs beside its slot: a [`Term`] allocates the key with the
/// one-byte type code in front of it.
pub fn completion_key_bytes(key: &[u8]) -> u64 {
    key.len() as u64 + 1
}

/// The bytes one slot of the completion list costs.
pub const COMPLETION_SLOT_BYTES: u64 = std::mem::size_of::<Term>() as u64;

/// One phrase-prefix node to warm with all its completions.
#[derive(Clone)]
pub struct PhrasePrefixWarmup {
    /// The field of the phrase.
    pub field: Field,
    /// The phrase's terms before the prefix. Their own postings and positions are warmed through
    /// their entries of `terms_grouped_by_field`, whose lookups this warmup waits on.
    pub leading_terms: Vec<Term>,
    /// The range of the terms that begin with the prefix. Its start (or else its end) bound gives
    /// the completions their type. Its `limit` is the number of completions warmed before the
    /// leading lookups resolve, as the capped query warms them (the capped query's
    /// `max_expansions`); `None` takes every completion in that first pass.
    pub prefix_range: TermRange,
    /// Charged for the list of completions before it holds each byte.
    pub budget: Arc<dyn CompletionListBudget>,
}

/// What the warmup of one phrase-prefix node found in one segment.
#[derive(Debug)]
pub enum PhrasePrefixCompletions {
    /// Every leading term is a term of the segment, and the list holds every completion.
    Expanded(CompletionList),
    /// A leading term is not a term of the segment: the phrase matches nothing there. No
    /// completion beyond the first `limit` was taken or warmed, and nothing stays charged.
    LeadingTermAbsent,
    /// Every leading term is a term of the segment, but the budget denied a charge for the list.
    /// Nothing stays charged. `terms_taken` counts the completions the list held when the charge
    /// was denied.
    Denied {
        /// The completions taken before the denial.
        terms_taken: usize,
    },
}

/// The completions of one phrase-prefix node in one segment, in term order and without
/// duplicates, with the bytes charged for them.
///
/// Dropping it releases its charge; [`CompletionList::into_parts`] hands the terms and the
/// charge over to the caller instead.
pub struct CompletionList {
    terms: Vec<Term>,
    charged_bytes: u64,
    budget: Option<Arc<dyn CompletionListBudget>>,
}

impl CompletionList {
    /// The completions, sorted in term order and without duplicates.
    pub fn terms(&self) -> &[Term] {
        &self.terms
    }

    /// The bytes charged to the budget for this list: its slots by allocated capacity and each
    /// completion's key ([`completion_key_bytes`]).
    pub fn charged_bytes(&self) -> u64 {
        self.charged_bytes
    }

    /// The completions and the bytes charged for them, which the caller then releases from the
    /// budget when it drops the terms.
    pub fn into_parts(mut self) -> (Vec<Term>, u64) {
        self.budget = None;
        (std::mem::take(&mut self.terms), self.charged_bytes)
    }
}

impl Drop for CompletionList {
    fn drop(&mut self) {
        if let Some(budget) = self.budget.take()
            && self.charged_bytes > 0
        {
            budget.release(self.charged_bytes);
        }
    }
}

impl std::fmt::Debug for CompletionList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompletionList")
            .field("num_terms", &self.terms.len())
            .field("charged_bytes", &self.charged_bytes)
            .finish()
    }
}

/// The charges for a list being built, released when dropped unless the list is handed over.
struct ListCharges<'a> {
    budget: &'a Arc<dyn CompletionListBudget>,
    segment_ord: u32,
    field: Field,
    typ: Type,
    charged: u64,
    /// The entries the list held when a charge was denied.
    taken_at_denial: Option<usize>,
}

impl ListCharges<'_> {
    /// A denied list is of no further use: it is emptied and its charges released at once, so
    /// the caller's memory is back before the walk's remaining reads and the leading lookups end.
    fn deny(&mut self, list: &mut Vec<Term>) {
        self.taken_at_denial.get_or_insert(list.len());
        *list = Vec::new();
        let charged = std::mem::take(&mut self.charged);
        if charged > 0 {
            self.budget.release(charged);
        }
    }

    /// Charges for and appends the completion whose dictionary key is `key`: first the growth of
    /// the list's slots, at the capacity it grows to, then the key. Returns `false`, leaving the
    /// list as it is, when a charge is denied.
    async fn take(&mut self, list: &mut Vec<Term>, key: &[u8]) -> bool {
        if list.len() == list.capacity() {
            let new_capacity = (list.capacity() * 2).max(8);
            let num_bytes = (new_capacity - list.capacity()) as u64 * COMPLETION_SLOT_BYTES;
            let charge = ListCharge { segment_ord: self.segment_ord, kind: ListChargeKind::Slots { capacity: new_capacity }, num_bytes };
            if !self.budget.charge(charge).await {
                return false;
            }
            self.charged += num_bytes;
            list.reserve_exact(new_capacity - list.len());
        }
        let num_bytes = completion_key_bytes(key);
        let charge = ListCharge { segment_ord: self.segment_ord, kind: ListChargeKind::Entry { n: list.len() + 1 }, num_bytes };
        if !self.budget.charge(charge).await {
            return false;
        }
        self.charged += num_bytes;
        // Allocates the type code and the key, `completion_key_bytes(key)` bytes.
        let mut term = Term::from_field_bytes(self.field, key);
        term.clear_with_type(self.typ);
        term.append_bytes(key);
        list.push(term);
        true
    }

    fn into_list(mut self, terms: Vec<Term>) -> CompletionList {
        let charged_bytes = std::mem::take(&mut self.charged);
        CompletionList {
            terms,
            charged_bytes,
            budget: Some(self.budget.clone()),
        }
    }
}

impl Drop for ListCharges<'_> {
    fn drop(&mut self) {
        if self.charged > 0 {
            self.budget.release(self.charged);
        }
    }
}

/// What one pass over the prefix range met.
#[derive(Default)]
struct Walk {
    first: Option<TermInfo>,
    last: Option<TermInfo>,
    last_key: Vec<u8>,
    num_terms: usize,
    denied: bool,
    exhausted: bool,
}

fn bound_bytes(bound: &Bound<Term>) -> Bound<&[u8]> {
    match bound {
        Bound::Included(term) => Bound::Included(term.serialized_value_bytes()),
        Bound::Excluded(term) => Bound::Excluded(term.serialized_value_bytes()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Walks the dictionary terms within `lower..upper`, at most `limit` of them, reading the
/// dictionary blocks as the capped warmup reads them, and appends each to `list` until a charge
/// is denied; with `stop_on_denial`, the walk ends there.
async fn walk_range(
    inverted_index: &InvertedIndexReader,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    limit: Option<u64>,
    list: &mut Vec<Term>,
    charges: &mut ListCharges<'_>,
    stop_on_denial: bool,
) -> std::io::Result<Walk> {
    let mut builder = inverted_index.terms().range();
    builder = match lower {
        Bound::Included(bytes) => builder.ge(bytes),
        Bound::Excluded(bytes) => builder.gt(bytes),
        Bound::Unbounded => builder,
    };
    builder = match upper {
        Bound::Included(bytes) => builder.le(bytes),
        Bound::Excluded(bytes) => builder.lt(bytes),
        Bound::Unbounded => builder,
    };
    if let Some(limit) = limit {
        builder = builder.limit(limit);
    }
    let mut stream = builder.into_stream_async().await?;
    // The limit only bounds the blocks read: the stream may yield more terms.
    let max_terms = limit.map(|limit| limit as usize).unwrap_or(usize::MAX);
    let mut walk = Walk::default();
    while walk.num_terms < max_terms && stream.advance() {
        let term_info = stream.value().clone();
        if walk.first.is_none() {
            walk.first = Some(term_info.clone());
        }
        walk.last = Some(term_info);
        walk.num_terms += 1;
        walk.last_key.clear();
        walk.last_key.extend_from_slice(stream.key());
        if !walk.denied && !charges.take(list, &walk.last_key).await {
            walk.denied = true;
            charges.deny(list);
            if stop_on_denial {
                return Ok(walk);
            }
        }
    }
    walk.exhausted = walk.num_terms < max_terms;
    Ok(walk)
}

async fn warm_walked(inverted_index: &InvertedIndexReader, walk: &Walk) -> std::io::Result<()> {
    if let (Some(first), Some(last)) = (&walk.first, &walk.last) {
        inverted_index
            .warm_postings_term_info_range(first, last, true)
            .await?;
    }
    Ok(())
}

/// Warms one phrase-prefix node in one segment with all its completions, and returns them.
///
/// The prefix range's dictionary blocks are read as the capped warmup reads them, and the
/// postings and positions of its first `prefix_range.limit` terms are read as soon as those
/// blocks arrive, in one read each over the contiguous terms, whatever `leading_terms_found`
/// says. `leading_terms_found` is polled alongside those reads and resolves to whether every
/// leading term is a term of the segment; only when it does are the completions beyond the first
/// `limit` taken (the range walked on from the last term taken, its further dictionary blocks
/// read) and their postings and positions warmed, again in one read each.
///
/// The list of completions is charged to the node's budget before it holds each byte, from the
/// first completion on: its slots by allocated capacity before each growth, and each
/// completion's key ([`completion_key_bytes`]) before it is allocated. A denial among the first
/// `limit` completions stops the list but not their reads, and is acted on once the leading
/// lookups resolve. Whatever the outcome other than [`PhrasePrefixCompletions::Expanded`],
/// nothing stays charged when this returns, nor when it is dropped before it returns.
pub async fn warm_up_phrase_prefix(
    inverted_index: &InvertedIndexReader,
    segment_ord: u32,
    warmup: &PhrasePrefixWarmup,
    leading_terms_found: impl Future<Output = crate::Result<bool>>,
) -> crate::Result<PhrasePrefixCompletions> {
    let typ = match (&warmup.prefix_range.start, &warmup.prefix_range.end) {
        (Bound::Included(term) | Bound::Excluded(term), _)
        | (Bound::Unbounded, Bound::Included(term) | Bound::Excluded(term)) => term.typ(),
        (Bound::Unbounded, Bound::Unbounded) => {
            return Err(SearchError::InvalidArgument(
                "a phrase prefix range must have a bound".to_string(),
            ));
        }
    };
    let lower = bound_bytes(&warmup.prefix_range.start);
    let upper = bound_bytes(&warmup.prefix_range.end);
    let mut charges = ListCharges {
        budget: &warmup.budget,
        segment_ord,
        field: warmup.field,
        typ,
        charged: 0,
        taken_at_denial: None,
    };
    let mut list = Vec::new();

    let first_pass = async {
        let walk = walk_range(
            inverted_index,
            lower,
            upper,
            warmup.prefix_range.limit,
            &mut list,
            &mut charges,
            false,
        )
        .await?;
        warm_walked(inverted_index, &walk).await?;
        Ok::<Walk, SearchError>(walk)
    };
    let (walk, found) = futures::future::join(first_pass, leading_terms_found).await;
    let walk = walk?;
    if !found? {
        return Ok(PhrasePrefixCompletions::LeadingTermAbsent);
    }
    if walk.denied {
        return Ok(PhrasePrefixCompletions::Denied {
            terms_taken: charges.taken_at_denial.unwrap_or(list.len()),
        });
    }
    if !walk.exhausted {
        let rest = walk_range(
            inverted_index,
            Bound::Excluded(&walk.last_key),
            upper,
            None,
            &mut list,
            &mut charges,
            true,
        )
        .await?;
        if rest.denied {
            return Ok(PhrasePrefixCompletions::Denied {
                terms_taken: charges.taken_at_denial.unwrap_or(list.len()),
            });
        }
        warm_walked(inverted_index, &rest).await?;
    }
    Ok(PhrasePrefixCompletions::Expanded(charges.into_list(list)))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use tantivy::schema::{Schema, TEXT};
    use tantivy::{Index, IndexWriter, Searcher, doc};

    use super::*;

    /// A budget that grants up to `limit` bytes held at once and records each charge.
    struct TestBudget {
        limit: u64,
        held: AtomicU64,
        charges: Mutex<Vec<u64>>,
        kinds: Mutex<Vec<ListChargeKind>>,
    }

    impl TestBudget {
        fn with_limit(limit: u64) -> Arc<TestBudget> {
            Arc::new(TestBudget {
                limit,
                held: AtomicU64::new(0),
                charges: Mutex::new(Vec::new()),
                kinds: Mutex::new(Vec::new()),
            })
        }

        fn held(&self) -> u64 {
            self.held.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl CompletionListBudget for TestBudget {
        async fn charge(&self, charge: ListCharge) -> bool {
            // A caller's grant may wait: the walk awaits it, holding no stream borrow.
            tokio::task::yield_now().await;
            let num_bytes = charge.num_bytes;
            self.kinds.lock().unwrap().push(charge.kind);
            if self.held() + num_bytes > self.limit {
                return false;
            }
            self.held.fetch_add(num_bytes, Ordering::SeqCst);
            self.charges.lock().unwrap().push(num_bytes);
            true
        }

        fn release(&self, num_bytes: u64) {
            self.held.fetch_sub(num_bytes, Ordering::SeqCst);
        }
    }

    /// 120 documents "aa bb dNNN", one completion each.
    fn searcher_with_completions(num_completions: usize) -> (Searcher, Field) {
        let mut schema_builder = Schema::builder();
        let body = schema_builder.add_text_field("body", TEXT);
        let index = Index::create_in_ram(schema_builder.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
        for i in 0..num_completions {
            writer
                .add_document(doc!(body => format!("aa bb d{i:03} ee")))
                .unwrap();
        }
        writer.commit().unwrap();
        (index.reader().unwrap().searcher(), body)
    }

    fn node(
        field: Field,
        leading: &[&str],
        limit: Option<u64>,
        budget: Arc<TestBudget>,
    ) -> PhrasePrefixWarmup {
        PhrasePrefixWarmup {
            field,
            leading_terms: leading
                .iter()
                .map(|text| Term::from_field_text(field, text))
                .collect(),
            prefix_range: TermRange {
                start: Bound::Included(Term::from_field_text(field, "d")),
                end: Bound::Excluded(Term::from_field_text(field, "e")),
                limit,
            },
            budget,
        }
    }

    fn expected_completions(field: Field, num: usize) -> Vec<Term> {
        (0..num)
            .map(|i| Term::from_field_text(field, &format!("d{i:03}")))
            .collect()
    }

    /// The bytes the list of `keys` costs: slots by capacity, doubling from 8, and the keys.
    fn expected_charge(num: usize) -> u64 {
        let mut capacity = 0usize;
        let mut slots = 0u64;
        for len in 0..num {
            if len == capacity {
                let new_capacity = (capacity * 2).max(8);
                slots += (new_capacity - capacity) as u64 * COMPLETION_SLOT_BYTES;
                capacity = new_capacity;
            }
        }
        slots + num as u64 * completion_key_bytes(b"d000")
    }

    #[tokio::test]
    async fn test_phrase_prefix_warmup_takes_every_completion() {
        let (searcher, body) = searcher_with_completions(120);
        let inverted_index = searcher.segment_reader(0).inverted_index(body).unwrap();
        let budget = TestBudget::with_limit(u64::MAX);
        let warmup = node(body, &["aa", "bb"], Some(50), budget.clone());
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(true) })
            .await
            .unwrap();
        let PhrasePrefixCompletions::Expanded(list) = outcome else {
            panic!("expected an expansion, got {outcome:?}");
        };
        assert_eq!(list.terms(), &expected_completions(body, 120)[..]);
        // The whole footprint is charged, from the first completion on: the first charge is
        // the first slots, the second the first key.
        assert_eq!(list.charged_bytes(), expected_charge(120));
        assert_eq!(budget.held(), list.charged_bytes());
        // Each charge says what it pays for: a slot growth to its new capacity, or the n-th entry.
        let kinds = budget.kinds.lock().unwrap().clone();
        assert_eq!(&kinds[..3], &[ListChargeKind::Slots { capacity: 8 }, ListChargeKind::Entry { n: 1 }, ListChargeKind::Entry { n: 2 }]);
        assert_eq!(kinds.iter().filter(|k| matches!(k, ListChargeKind::Entry { .. })).count(), 120);
        assert!(kinds.contains(&ListChargeKind::Slots { capacity: 128 }));
        let charges = budget.charges.lock().unwrap().clone();
        assert_eq!(charges[0], 8 * COMPLETION_SLOT_BYTES);
        assert_eq!(charges[1], completion_key_bytes(b"d000"));

        // Fewer completions than the limit: the first pass takes them all.
        let (searcher, body) = searcher_with_completions(7);
        let inverted_index = searcher.segment_reader(0).inverted_index(body).unwrap();
        let budget = TestBudget::with_limit(u64::MAX);
        let warmup = node(body, &["aa"], Some(50), budget.clone());
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(true) })
            .await
            .unwrap();
        let PhrasePrefixCompletions::Expanded(list) = outcome else {
            panic!("expected an expansion, got {outcome:?}");
        };
        assert_eq!(list.terms(), &expected_completions(body, 7)[..]);
        assert_eq!(budget.held(), expected_charge(7));
    }

    #[tokio::test]
    async fn test_a_denied_charge_releases_the_list_at_once() {
        let (searcher, body) = searcher_with_completions(120);
        let inverted_index = searcher.segment_reader(0).inverted_index(body).unwrap();
        let budget = TestBudget::with_limit(expected_charge(20));
        let warmup = node(body, &["aa", "bb"], Some(50), budget.clone());
        let held_at_lookup = Arc::new(AtomicU64::new(u64::MAX));
        let probe = held_at_lookup.clone();
        let observer = budget.clone();
        // The leading lookup resolves only after the first pass has walked its 50 terms; by
        // then the denied list holds nothing.
        let found = async move {
            while observer.charges.lock().unwrap().len() < 3 {
                tokio::task::yield_now().await;
            }
            for _ in 0..200 {
                tokio::task::yield_now().await;
            }
            probe.store(observer.held(), Ordering::SeqCst);
            Ok(true)
        };
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, found).await.unwrap();
        assert!(matches!(outcome, PhrasePrefixCompletions::Denied { terms_taken: 20 }), "{outcome:?}");
        assert_eq!(held_at_lookup.load(Ordering::SeqCst), 0, "the list's charges are released at the denial");
    }

    #[tokio::test]
    async fn test_phrase_prefix_warmup_takes_nothing_beyond_the_limit_without_leading_terms() {
        let (searcher, body) = searcher_with_completions(120);
        let inverted_index = searcher.segment_reader(0).inverted_index(body).unwrap();
        let budget = TestBudget::with_limit(u64::MAX);
        let warmup = node(body, &["aa", "zz"], Some(50), budget.clone());
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(false) })
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            PhrasePrefixCompletions::LeadingTermAbsent
        ));
        // The first 50 were taken (and charged) as the walk met them, then released.
        assert_eq!(budget.held(), 0);
        let charges = budget.charges.lock().unwrap().clone();
        assert_eq!(charges.iter().sum::<u64>(), expected_charge(50));
    }

    #[tokio::test]
    async fn test_phrase_prefix_warmup_denied_charge() {
        let (searcher, body) = searcher_with_completions(120);
        let inverted_index = searcher.segment_reader(0).inverted_index(body).unwrap();
        // Denied among the first 50, with every leading term found: the denial stands.
        let budget = TestBudget::with_limit(expected_charge(20));
        let warmup = node(body, &["aa", "bb"], Some(50), budget.clone());
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(true) })
            .await
            .unwrap();
        assert!(
            matches!(outcome, PhrasePrefixCompletions::Denied { terms_taken: 20 }),
            "{outcome:?}"
        );
        assert_eq!(budget.held(), 0);

        // Denied among the first 50, with a leading term absent: the denial is dropped.
        let budget = TestBudget::with_limit(expected_charge(20));
        let warmup = node(body, &["aa", "zz"], Some(50), budget.clone());
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(false) })
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            PhrasePrefixCompletions::LeadingTermAbsent
        ));
        assert_eq!(budget.held(), 0);

        // Denied beyond the 50th.
        let budget = TestBudget::with_limit(expected_charge(70));
        let warmup = node(body, &["aa", "bb"], Some(50), budget.clone());
        let outcome = warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(true) })
            .await
            .unwrap();
        assert!(
            matches!(outcome, PhrasePrefixCompletions::Denied { terms_taken: 70 }),
            "{outcome:?}"
        );
        assert_eq!(budget.held(), 0);
    }

    #[tokio::test]
    async fn test_phrase_prefix_warmup_list_builds_the_query() {
        use tantivy::collector::Count;
        use tantivy::query::PhrasePrefixQuery;

        let (searcher, body) = searcher_with_completions(120);
        let inverted_index = searcher.segment_reader(0).inverted_index(body).unwrap();
        let budget = TestBudget::with_limit(u64::MAX);
        let warmup = node(body, &["aa", "bb"], Some(50), budget.clone());
        let PhrasePrefixCompletions::Expanded(list) =
            warm_up_phrase_prefix(&inverted_index, 0, &warmup, async { Ok(true) })
                .await
                .unwrap()
        else {
            panic!("expected an expansion");
        };
        let (completions, _charged) = list.into_parts();
        let mut query = PhrasePrefixQuery::new(vec![
            Term::from_field_text(body, "aa"),
            Term::from_field_text(body, "bb"),
            Term::from_field_text(body, "d"),
        ]);
        query.set_completions(completions);
        // Every completion, where the capped query finds 50.
        assert_eq!(searcher.search(&query, &Count).unwrap(), 120);
    }
}
