//! Frees of title memory gathered within one page-mapping group, and the
//! gate that RT work enters before it observes what they remove
//! (`VICTORY_HW_RT_FREED_GATHERED=1`).
//!
//! Hand port of upstream #429 (tommiehansen; 7de401d, cbb96d9 and f7da811,
//! adapted from Darner 775a0c7f): half-open ranges are collected between
//! hardware RT operations, adjacent or overlapping ones joined, and each
//! map is visited once for the lot. The address index and the partitioned
//! tables of the later #429 commits are not here: the maps stay `HashMap`s.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) type Span = (u64, u64);

/// Half-open ranges. Keep the one-range case allocation-free.
#[derive(Clone, Debug)]
pub(super) enum Spans {
    One(Span),
    Joined(Vec<Span>),
}

impl Spans {
    /// `ranges`, sorted, empty ones dropped, adjacent or overlapping ones
    /// joined.
    pub(super) fn joined(mut ranges: Vec<Span>) -> Self {
        ranges.sort_unstable();
        let mut kept = 0;
        for i in 0..ranges.len() {
            let (lo, hi) = ranges[i];
            if lo >= hi {
                continue;
            }
            if kept > 0 && lo <= ranges[kept - 1].1 {
                ranges[kept - 1].1 = ranges[kept - 1].1.max(hi);
            } else {
                ranges[kept] = (lo, hi);
                kept += 1;
            }
        }
        ranges.truncate(kept);
        match ranges.as_slice() {
            &[one] => Self::One(one),
            _ => Self::Joined(ranges),
        }
    }

    /// [`Spans::joined`] of `notices` in the order they came, without
    /// allocating while they form one growing interval (the common case: a
    /// group's runs one after another).
    fn from_notices(notices: &[Span]) -> Self {
        let mut valid = notices.iter().copied().filter(|&(lo, hi)| lo < hi);
        let Some((mut lo, mut hi)) = valid.next() else {
            return Self::Joined(Vec::new());
        };
        for (next_lo, next_hi) in valid {
            if hi < next_lo || next_hi < lo {
                return Self::joined(notices.to_vec());
            }
            lo = lo.min(next_lo);
            hi = hi.max(next_hi);
        }
        Self::One((lo, hi))
    }

    /// The span that holds `address`, if one does.
    pub(super) fn containing(&self, address: u64) -> Option<Span> {
        match self {
            &Self::One((lo, hi)) => (lo <= address && address < hi).then_some((lo, hi)),
            Self::Joined(spans) => spans
                .get(spans.partition_point(|&(_, hi)| hi <= address))
                .copied()
                .filter(|&(lo, _)| lo <= address),
        }
    }

    /// Each span.
    pub(super) fn each(&self) -> &[Span] {
        match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Joined(spans) => spans,
        }
    }
}

/// The entries of `map` whose address (`address` of the key) is in one of
/// `spans` go, each told to `removed` with its span; how many went.
pub(super) fn invalidate<K, V>(
    map: &mut HashMap<K, V>,
    spans: &Spans,
    mut address: impl FnMut(&K) -> u64,
    mut removed: impl FnMut(u64, &V, Span),
) -> usize {
    let before = map.len();
    map.retain(|key, value| {
        let va = address(key);
        if let Some(span) = spans.containing(va) {
            removed(va, value, span);
            false
        } else {
            true
        }
    });
    before - map.len()
}

/// The first of `notices` (in the order they came) that holds `address`.
pub(super) fn first_notice(address: u64, notices: &[Span]) -> Option<Span> {
    notices.iter().copied().find(|&(lo, hi)| lo <= address && address < hi)
}

/// The high bit announces a batch; the remaining bits count active or
/// entering RT operations. Both share one modification order.
const PENDING: usize = 1 << (usize::BITS - 1);

/// Frees gathered and not applied yet, and the RT work under way: a free
/// is gathered only while no RT work is, and RT work that enters applies
/// what was gathered first.
pub(super) struct Gate {
    state: AtomicUsize,
    ranges: Mutex<Vec<Span>>,
}

impl Gate {
    pub(super) const fn new() -> Self {
        Self { state: AtomicUsize::new(0), ranges: Mutex::new(Vec::new()) }
    }

    /// `span` gathered into the batch, if no RT work is under way.
    pub(super) fn gather(&self, span: Span) -> bool {
        if self.state.load(Ordering::Relaxed) & !PENDING != 0 {
            return false;
        }
        let mut ranges = self.ranges.lock().unwrap_or_else(|e| e.into_inner());
        let can_append = if ranges.is_empty() {
            self.state.compare_exchange(0, PENDING, Ordering::AcqRel, Ordering::Acquire).is_ok()
        } else {
            // The first notice already announced this batch. The mutex
            // orders appending with the flush even if an entrant is waiting.
            self.state.load(Ordering::Relaxed) == PENDING
        };
        if !can_append {
            return false;
        }
        // A waiter may now register, but the queue mutex keeps it from
        // flushing until this notice is visible.
        ranges.push(span);
        true
    }

    /// The batch, if any, applied: `apply` is given the joined spans and the
    /// notices as they came.
    pub(super) fn flush(&self, apply: impl FnOnce(Spans, &[Span])) {
        if self.state.load(Ordering::Acquire) & PENDING != 0 {
            self.flush_pending(apply);
        }
    }

    fn flush_pending(&self, apply: impl FnOnce(Spans, &[Span])) {
        let mut ranges = self.ranges.lock().unwrap_or_else(|e| e.into_inner());
        if ranges.is_empty() {
            return;
        }
        // Publish completion while still holding the queue mutex, including
        // during unwinding. Waiters may enter only after this publication.
        struct Clear<'a>(&'a AtomicUsize);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.fetch_and(!PENDING, Ordering::Release);
            }
        }
        let _clear = Clear(&self.state);
        let mut original = std::mem::take(&mut *ranges);
        apply(Spans::from_notices(&original), &original);
        original.clear();
        *ranges = original;
    }

    /// RT work enters: the batch, if any, applied first. Until the
    /// [`Activity`] is dropped no free is gathered.
    pub(super) fn enter(&self, apply: impl FnOnce(Spans, &[Span])) -> Activity<'_> {
        let state = self.state.fetch_add(1, Ordering::AcqRel);
        let active = Activity(self);
        if state & PENDING != 0 {
            self.flush_pending(apply);
        }
        active
    }
}

/// RT work under way ([`Gate::enter`]).
#[must_use]
pub(super) struct Activity<'a>(&'a Gate);

impl Drop for Activity<'_> {
    fn drop(&mut self) {
        self.0.state.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_eviction_matches_single_spans_on_randomized_registries() {
        let mut rng = 384_u64;
        for _ in 0..200 {
            let mut next = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };
            let mut ranges: Vec<_> = (0..32)
                .map(|_| {
                    let lo = next() % 256;
                    (lo, lo + next() % 12)
                })
                .collect();
            ranges.extend([(0, 0), (12, 16), (16, 20), (17, 18), (u64::MAX - 2, u64::MAX)]);
            let mut old: HashMap<_, _> = (0..280).chain(u64::MAX - 3..=u64::MAX).map(|k| (k, k % 5)).collect();
            let mut batched = old.clone();
            let mut gathered = old.clone();
            let mut removed_old = 0;
            for &span in &ranges {
                removed_old += invalidate(&mut old, &Spans::One(span), |&k| k, |_, _, _| {});
            }
            let removed = invalidate(&mut batched, &Spans::joined(ranges.clone()), |&k| k, |_, _, _| {});
            assert_eq!(removed, removed_old);
            assert_eq!(batched, old);
            let removed = invalidate(&mut gathered, &Spans::from_notices(&ranges), |&k| k, |_, _, _| {});
            assert_eq!(removed, removed_old);
            assert_eq!(gathered, old);
        }
    }

    #[test]
    fn notices_of_one_growing_interval_are_one_span() {
        let spans = Spans::from_notices(&[(0x2000, 0x3000), (0x3000, 0x4000), (0x1000, 0x2000), (5, 5)]);
        assert!(matches!(spans, Spans::One((0x1000, 0x4000))));
        let spans = Spans::from_notices(&[(0x1000, 0x2000), (0x3000, 0x4000)]);
        assert_eq!(spans.each(), &[(0x1000, 0x2000), (0x3000, 0x4000)]);
        assert_eq!(spans.containing(0x2000), None);
        assert_eq!(spans.containing(0x3fff), Some((0x3000, 0x4000)));
    }

    #[test]
    fn an_intervening_operation_flushes_and_prevents_gathering() {
        let pending = Gate::new();
        assert!(pending.gather((1, 3)));
        let outer = pending.enter(|spans, _| assert_eq!(spans.containing(2), Some((1, 3))));
        let inner = pending.enter(|_, _| panic!("another operation is active"));
        assert!(!pending.gather((3, 5)));
        drop(inner);
        assert!(!pending.gather((3, 5)));
        drop(outer);
        assert!(pending.gather((3, 5)));
        pending.flush(|spans, _| {
            assert_eq!(spans.containing(2), None);
            assert_eq!(spans.containing(3), Some((3, 5)));
        });
    }

    #[test]
    fn pending_flush_keeps_the_first_original_notice_for_diagnostics() {
        let gate = Gate::new();
        for notice in [(5, 15), (10, 20), (1, 5)] {
            assert!(gate.gather(notice));
        }
        gate.flush(|spans, original| {
            assert_eq!(spans.containing(10), Some((1, 20)));
            assert_eq!(first_notice(10, original), Some((5, 15)));
            assert_eq!(first_notice(15, original), Some((10, 20)));
            assert_eq!(first_notice(20, original), None);
        });
    }

    #[test]
    fn concurrent_entrants_wait_for_exactly_one_pending_flush() {
        use std::sync::Barrier;
        use std::thread;
        use std::time::{Duration, Instant};

        let gate = Gate::new();
        let flushing = Barrier::new(2);
        let flushed = AtomicUsize::new(0);
        assert!(gate.gather((1, 3)));
        thread::scope(|scope| {
            scope.spawn(|| {
                let _active = gate.enter(|_, _| {
                    flushing.wait();
                    let start = Instant::now();
                    while gate.state.load(Ordering::Acquire) != (PENDING | 2) {
                        assert!(start.elapsed() < Duration::from_secs(5));
                        thread::yield_now();
                    }
                    flushed.store(1, Ordering::Relaxed);
                });
            });
            flushing.wait();
            let _active = gate.enter(|_, _| panic!("the first entrant applies the queue"));
            assert_eq!(flushed.load(Ordering::Relaxed), 1);
        });
        assert!(gate.gather((3, 4)));
    }
}
