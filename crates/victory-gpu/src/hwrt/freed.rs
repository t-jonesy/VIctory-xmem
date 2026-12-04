//! Frees of title memory gathered within one page-mapping group, and the
//! gate that RT work enters before it observes what they remove
//! (`VICTORY_HW_RT_FREED_GATHERED=1`); and the maps keyed by title address
//! that a free looks through ([`AddressMap`], `VICTORY_HW_RT_FREED_INDEX=1`).
//!
//! Hand port of upstream #429 (tommiehansen; 7de401d, cbb96d9 and f7da811,
//! adapted from Darner 775a0c7f): half-open ranges are collected between
//! hardware RT operations, adjacent or overlapping ones joined, and each
//! map is visited once for the lot.
//!
//! The address index is upstream #429's too (f598f08 .. bb184d8, as carried
//! onto the REUSE stack in 750e9b7): with it, a map is partitioned by
//! address once it has seen enough keys to tell they are clustered, so a
//! free visits only the partitions its ranges reach instead of every entry.
//! It does not depend on the batching: one range is a batch of one.

use std::collections::{HashMap, hash_map::Entry};
use std::hash::Hash;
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

    /// Whether a span holds an address of `[first, last]` (inclusive).
    fn overlaps(&self, first: u64, last: u64) -> bool {
        let spans = self.each();
        spans.get(spans.partition_point(|&(_, hi)| hi <= first)).is_some_and(|&(lo, _)| lo <= last)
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

/// The ordered index sorts by address first, then any additional key fields.
pub(super) trait AddressKey: Copy + Ord + Hash {
    fn address(self) -> u64;
}

impl AddressKey for u64 {
    fn address(self) -> u64 {
        self
    }
}

impl AddressKey for (u64, u32, bool) {
    fn address(self) -> u64 {
        self.0
    }
}

impl AddressKey for (u64, u32, i32) {
    fn address(self) -> u64 {
        self.0
    }
}

/// Two adjacent bands have direct 16 MiB partitions. Other bands are
/// keyed by their full address so distant addresses cannot share a table.
const BLOCK_SHIFT: u32 = 24;
const SHARDS: usize = 16;
const DIRECT_SHARDS: usize = SHARDS * 2;
const BAND_SHIFT: u32 = BLOCK_SHIFT + SHARDS.trailing_zeros();

fn direct_mask(base: u64, spans: &Spans) -> u64 {
    let end = base.saturating_add(((DIRECT_SHARDS as u64) << BLOCK_SHIFT) - 1);
    let mut mask = 0;
    for &(lo, hi) in spans.each() {
        if lo >= hi || hi <= base || lo > end {
            continue;
        }
        let first = (lo.max(base) - base) >> BLOCK_SHIFT;
        let last = ((hi - 1).min(end) - base) >> BLOCK_SHIFT;
        mask |= (u64::MAX >> (63 - (last - first))) << first;
    }
    mask
}

fn shards_in(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let bit = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(bit)
    })
}

struct Shard<K, V> {
    map: HashMap<K, V>,
    /// Conservative inclusive address bounds. Deletion need not shrink
    /// them; they are reset when the shard gets its next first entry.
    first: u64,
    last: u64,
}

impl<K: AddressKey, V> Shard<K, V> {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            first: 0,
            last: 0,
        }
    }

    fn insert(&mut self, key: K, value: V) -> Option<V> {
        let address = key.address();
        let previous = self.map.insert(key, value);
        if previous.is_none() {
            if self.map.len() == 1 {
                self.first = address;
                self.last = address;
            } else {
                self.first = self.first.min(address);
                self.last = self.last.max(address);
            }
        }
        previous
    }

    fn invalidate(&mut self, spans: &Spans, removed: &mut impl FnMut(u64, &V, Span)) -> usize {
        if self.map.is_empty() {
            return 0;
        }
        if let Some(span) = spans
            .containing(self.first)
            .filter(|&(_, hi)| self.last < hi)
        {
            let before = self.map.len();
            for (key, value) in self.map.drain() {
                removed(key.address(), &value, span);
            }
            return before;
        }
        if spans.overlaps(self.first, self.last) {
            invalidate(&mut self.map, spans, |key| key.address(), removed)
        } else {
            0
        }
    }
}

/// All values live in one table. The indexed layout partitions that table
/// by address instead of maintaining a second copy of its keys.
pub(super) struct AddressMap<K, V>(Layout<K, V>);

enum Layout<K, V> {
    Flat(HashMap<K, V>),
    Learning(HashMap<K, V>),
    Partitioned(Box<Partitions<K, V>>),
}

// Choose a layout before enough entries accumulate to make moving them
// expensive. Addresses that start out dispersed stay in one hash table.
const LEARN_KEYS: usize = 12;
const MAX_FLATTEN_KEYS: usize = 1024;
const LAYOUT_SAMPLE: usize = 384;

fn concentrated<K: AddressKey, V>(map: &HashMap<K, V>) -> bool {
    // Stop as soon as the sample exceeds the permitted number of distinct
    // bands. The bounded set avoids allocation during layout selection.
    let mut bands = [0u64; LAYOUT_SAMPLE / 8];
    let mut len = 0;
    for key in map.keys() {
        let band = key.address() >> BAND_SHIFT;
        if let Err(at) = bands[..len].binary_search(&band) {
            if len == bands.len() {
                return false;
            }
            bands.copy_within(at..len, at + 1);
            bands[at] = band;
            len += 1;
        }
    }
    true
}

struct Partitions<K, V> {
    base: u64,
    direct: [Shard<K, V>; DIRECT_SHARDS],
    overflow: Overflow<K, V>,
}

enum Overflow<K, V> {
    Learning(Shard<K, V>),
    Flat(Shard<K, V>),
    Bands(HashMap<u64, Shard<K, V>>),
}

impl<K: AddressKey, V> Overflow<K, V> {
    fn new() -> Self {
        Self::Learning(Shard::new())
    }

    fn shard(&self, address: u64) -> Option<&Shard<K, V>> {
        match self {
            Self::Learning(shard) | Self::Flat(shard) => Some(shard),
            Self::Bands(bands) => bands.get(&(address >> BAND_SHIFT)),
        }
    }

    fn shard_mut(&mut self, address: u64) -> Option<&mut Shard<K, V>> {
        match self {
            Self::Learning(shard) | Self::Flat(shard) => Some(shard),
            Self::Bands(bands) => bands.get_mut(&(address >> BAND_SHIFT)),
        }
    }

    fn insert(&mut self, key: K, value: V) -> (Option<V>, bool) {
        let band = key.address() >> BAND_SHIFT;
        match self {
            Self::Flat(shard) => (shard.insert(key, value), false),
            Self::Bands(bands) => (
                bands
                    .entry(band)
                    .or_insert_with(Shard::new)
                    .insert(key, value),
                false,
            ),
            Self::Learning(shard) => {
                let dispersed = shard
                    .map
                    .keys()
                    .next()
                    .is_some_and(|first| first.address() >> BAND_SHIFT != band);
                let old = shard.insert(key, value);
                if dispersed {
                    *self = Self::Flat(std::mem::replace(shard, Shard::new()));
                } else if shard.map.len() >= LEARN_KEYS {
                    *self = Self::Bands(HashMap::from([(
                        band,
                        std::mem::replace(shard, Shard::new()),
                    )]));
                }
                (old, dispersed)
            }
        }
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        match self {
            Self::Learning(shard) | Self::Flat(shard) => shard.map.remove(key),
            Self::Bands(bands) => {
                let Entry::Occupied(mut entry) = bands.entry(key.address() >> BAND_SHIFT) else {
                    return None;
                };
                let old = entry.get_mut().map.remove(key);
                if entry.get().map.is_empty() {
                    entry.remove();
                }
                old
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Shard<K, V>> {
        let (flat, bands) = match self {
            Self::Learning(shard) | Self::Flat(shard) => (Some(shard), None),
            Self::Bands(bands) => (None, Some(bands)),
        };
        flat.into_iter()
            .chain(bands.into_iter().flat_map(HashMap::values))
    }
}

impl<K: AddressKey, V> Partitions<K, V> {
    fn new(home: u64) -> Self {
        let base = home << BAND_SHIFT;
        Self {
            base,
            direct: std::array::from_fn(|slot| {
                let first = base.saturating_add((slot as u64) << BLOCK_SHIFT);
                Shard {
                    map: HashMap::new(),
                    first,
                    last: first | ((1 << BLOCK_SHIFT) - 1),
                }
            }),
            overflow: Overflow::new(),
        }
    }

    fn direct_at(&self, address: u64) -> Option<usize> {
        let slot = address.checked_sub(self.base)? >> BLOCK_SHIFT;
        (slot < DIRECT_SHARDS as u64).then_some(slot as usize)
    }

    fn shard(&self, address: u64) -> Option<&Shard<K, V>> {
        if let Some(slot) = self.direct_at(address) {
            Some(&self.direct[slot])
        } else {
            self.overflow.shard(address)
        }
    }

    fn shard_mut(&mut self, address: u64) -> Option<&mut Shard<K, V>> {
        if let Some(slot) = self.direct_at(address) {
            Some(&mut self.direct[slot])
        } else {
            self.overflow.shard_mut(address)
        }
    }

    fn insert(&mut self, key: K, value: V) -> (Option<V>, bool) {
        if let Some(slot) = self.direct_at(key.address()) {
            let map = &mut self.direct[slot].map;
            if slot >= SHARDS && map.capacity() == 0 {
                map.reserve(256);
            }
            (map.insert(key, value), false)
        } else {
            self.overflow.insert(key, value)
        }
    }

    fn flatten_early(&mut self) -> Option<HashMap<K, V>> {
        let count = self.iter().map(|shard| shard.map.len()).sum::<usize>();
        if count > MAX_FLATTEN_KEYS {
            return None;
        }
        let Overflow::Flat(spill) = &mut self.overflow else {
            return None;
        };
        let mut map = std::mem::take(&mut spill.map);
        map.reserve(count - map.len());
        for shard in &mut self.direct {
            map.extend(shard.map.drain());
        }
        Some(map)
    }

    fn iter(&self) -> impl Iterator<Item = &Shard<K, V>> {
        self.direct.iter().chain(self.overflow.iter())
    }

    fn keys_in(&self, (lo, hi): Span) -> Vec<K> {
        let inside = |key: &K| lo <= key.address() && key.address() < hi;
        if lo >> BLOCK_SHIFT == (hi - 1) >> BLOCK_SHIFT {
            return self
                .shard(lo)
                .filter(|shard| lo <= shard.last && shard.first < hi)
                .into_iter()
                .flat_map(|shard| shard.map.keys().copied().filter(inside))
                .collect();
        }
        let mut keys = Vec::new();
        let spans = Spans::One((lo, hi));
        for slot in shards_in(direct_mask(self.base, &spans)) {
            keys.extend(self.direct[slot].map.keys().copied().filter(inside));
        }
        let first = lo >> BAND_SHIFT;
        let last = (hi - 1) >> BAND_SHIFT;
        match &self.overflow {
            Overflow::Learning(shard) | Overflow::Flat(shard) => {
                if lo <= shard.last && shard.first < hi {
                    keys.extend(shard.map.keys().copied().filter(inside));
                }
            }
            Overflow::Bands(bands) if last - first < bands.len() as u64 => {
                for band in first..=last {
                    if let Some(shard) = bands.get(&band) {
                        keys.extend(shard.map.keys().copied().filter(inside));
                    }
                }
            }
            Overflow::Bands(bands) => {
                for (&band, shard) in bands {
                    if first <= band && band <= last {
                        keys.extend(shard.map.keys().copied().filter(inside));
                    }
                }
            }
        }
        keys
    }

    fn invalidate(&mut self, spans: &Spans, mut removed: impl FnMut(u64, &V, Span)) -> usize {
        let mut count = 0;
        for slot in shards_in(direct_mask(self.base, spans)) {
            count += self.direct[slot].invalidate(spans, &mut removed);
        }
        let bands_by_address = match &mut self.overflow {
            Overflow::Learning(shard) | Overflow::Flat(shard) => {
                return count + shard.invalidate(spans, &mut removed);
            }
            Overflow::Bands(bands) => bands,
        };
        if bands_by_address.is_empty() {
            return count;
        }
        // A sparse free probes its band directly. For a wide free the
        // populated directory is smaller than the address range itself.
        let bands = spans
            .each()
            .iter()
            .filter(|&&(lo, hi)| lo < hi)
            .map(|&(lo, hi)| ((hi - 1) >> BAND_SHIFT) - (lo >> BAND_SHIFT) + 1)
            .sum::<u64>();
        if bands >= bands_by_address.len() as u64 {
            bands_by_address.retain(|_, shard| {
                count += shard.invalidate(spans, &mut removed);
                !shard.map.is_empty()
            });
        } else {
            let mut next = 0;
            for &(lo, hi) in spans.each() {
                if lo >= hi {
                    continue;
                }
                let first = (lo >> BAND_SHIFT).max(next);
                let last = (hi - 1) >> BAND_SHIFT;
                for band in first..=last {
                    if let Entry::Occupied(mut entry) = bands_by_address.entry(band) {
                        count += entry.get_mut().invalidate(spans, &mut removed);
                        if entry.get().map.is_empty() {
                            entry.remove();
                        }
                    }
                }
                next = last + 1;
            }
        }
        count
    }
}

impl<K: AddressKey, V> AddressMap<K, V> {
    pub(super) fn new(indexed: bool) -> Self {
        Self(if indexed {
            Layout::Learning(HashMap::new())
        } else {
            Layout::Flat(HashMap::new())
        })
    }

    pub(super) fn get(&self, key: &K) -> Option<&V> {
        match &self.0 {
            Layout::Flat(map) | Layout::Learning(map) => map.get(key),
            Layout::Partitioned(parts) => parts.shard(key.address())?.map.get(key),
        }
    }

    pub(super) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        match &mut self.0 {
            Layout::Flat(map) | Layout::Learning(map) => map.get_mut(key),
            Layout::Partitioned(parts) => parts.shard_mut(key.address())?.map.get_mut(key),
        }
    }

    pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
        match &mut self.0 {
            Layout::Flat(map) => map.insert(key, value),
            Layout::Partitioned(parts) => {
                let (old, dispersed) = parts.insert(key, value);
                if dispersed && let Some(map) = parts.flatten_early() {
                    self.0 = Layout::Flat(map);
                }
                old
            }
            Layout::Learning(map) => {
                let old = map.insert(key, value);
                if map.len() == LAYOUT_SAMPLE {
                    if concentrated(map) {
                        let home = map
                            .keys()
                            .map(|key| key.address() >> BAND_SHIFT)
                            .min()
                            .expect("nonempty layout sample");
                        let mut parts = Box::new(Partitions::new(home));
                        // Migrate a sample in address order so a dense
                        // overflow band is recognized even if the original
                        // hash traversal would have interleaved bands.
                        let mut entries: Vec<_> = map.drain().collect();
                        entries.sort_unstable_by_key(|(key, _)| key.address());
                        for (key, value) in entries {
                            let _ = parts.insert(key, value);
                        }
                        self.0 = Layout::Partitioned(parts);
                    } else {
                        self.0 = Layout::Flat(std::mem::take(map));
                    }
                }
                old
            }
        }
    }

    pub(super) fn remove(&mut self, key: &K) -> Option<V> {
        match &mut self.0 {
            Layout::Flat(map) | Layout::Learning(map) => map.remove(key),
            Layout::Partitioned(parts) => {
                if let Some(slot) = parts.direct_at(key.address()) {
                    parts.direct[slot].map.remove(key)
                } else {
                    parts.overflow.remove(key)
                }
            }
        }
    }

    #[allow(dead_code)] // Also used by the portable benchmark.
    pub(super) fn len(&self) -> usize {
        match &self.0 {
            Layout::Flat(map) | Layout::Learning(map) => map.len(),
            Layout::Partitioned(parts) => parts.iter().map(|shard| shard.map.len()).sum(),
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let (flat, parts) = match &self.0 {
            Layout::Flat(map) | Layout::Learning(map) => (Some(map), None),
            Layout::Partitioned(parts) => (None, Some(parts)),
        };
        flat.into_iter().flatten().chain(
            parts
                .into_iter()
                .flat_map(|parts| parts.iter())
                .flat_map(|shard| &shard.map),
        )
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    // (Upstream visits the registry with this in demote and pack; here
    // those keep `iter`.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn visit<'a>(&'a self, mut entry: impl FnMut(&'a K, &'a V)) {
        match &self.0 {
            Layout::Flat(map) | Layout::Learning(map) => {
                for (key, value) in map {
                    entry(key, value);
                }
            }
            Layout::Partitioned(parts) => {
                for shard in parts.iter() {
                    for (key, value) in &shard.map {
                        entry(key, value);
                    }
                }
            }
        }
    }

    pub(super) fn keys_in(&self, (lo, hi): Span) -> Vec<K> {
        if lo >= hi {
            return Vec::new();
        }
        let inside = |key: &K| lo <= key.address() && key.address() < hi;
        match &self.0 {
            Layout::Flat(map) | Layout::Learning(map) => {
                map.keys().copied().filter(inside).collect()
            }
            Layout::Partitioned(parts) => parts.keys_in((lo, hi)),
        }
    }

    pub(super) fn invalidate(
        &mut self,
        spans: &Spans,
        mut removed: impl FnMut(u64, &V, Span),
    ) -> usize {
        match &mut self.0 {
            Layout::Flat(map) | Layout::Learning(map) => {
                invalidate(map, spans, |key| key.address(), removed)
            }
            Layout::Partitioned(parts) => parts.invalidate(spans, &mut removed),
        }
    }

    // ---- Added in this tree (not upstream's): what the maps it replaces
    // were also asked.

    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    /// `HashMap::retain`. Bounds of the partitions are conservative and need
    /// not shrink; empty address bands go, as in [`Partitions::invalidate`].
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        match &mut self.0 {
            Layout::Flat(map) | Layout::Learning(map) => map.retain(|k, v| keep(k, v)),
            Layout::Partitioned(parts) => {
                for shard in &mut parts.direct {
                    shard.map.retain(|k, v| keep(k, v));
                }
                match &mut parts.overflow {
                    Overflow::Learning(shard) | Overflow::Flat(shard) => {
                        shard.map.retain(|k, v| keep(k, v))
                    }
                    Overflow::Bands(bands) => bands.retain(|_, shard| {
                        shard.map.retain(|k, v| keep(k, v));
                        !shard.map.is_empty()
                    }),
                }
            }
        }
    }

    /// Every entry moved into a map of its own made anew with the index or
    /// without (`VICTORY_LIVE`'s `hw_rt_freed_index`): the same entries,
    /// laid out as [`AddressMap::new`]`(indexed)` and their insertion would
    /// lay them (by address, so a sample sees bands as they lie). How many.
    pub(super) fn relayout(&mut self, indexed: bool) -> usize {
        let old = std::mem::replace(self, Self::new(indexed));
        let mut entries: Vec<(K, V)> = match old.0 {
            Layout::Flat(map) | Layout::Learning(map) => map.into_iter().collect(),
            Layout::Partitioned(parts) => {
                let Partitions { direct, overflow, .. } = *parts;
                let mut all: Vec<(K, V)> = direct.into_iter().flat_map(|shard| shard.map).collect();
                match overflow {
                    Overflow::Learning(shard) | Overflow::Flat(shard) => all.extend(shard.map),
                    Overflow::Bands(bands) => all.extend(bands.into_values().flat_map(|shard| shard.map)),
                }
                all
            }
        };
        entries.sort_unstable_by_key(|(key, _)| key.address());
        let n = entries.len();
        for (key, value) in entries {
            self.insert(key, value);
        }
        n
    }

    /// The layout the map is in, for the frees line: `flat` (no index, or
    /// addresses found dispersed), `learning` (not enough keys yet to tell),
    /// or `parts` (partitioned by address; `+flat`/`+bands`/`+learning`:
    /// how what is outside its two home bands is kept).
    pub(super) fn layout(&self) -> &'static str {
        match &self.0 {
            Layout::Flat(_) => "flat",
            Layout::Learning(_) => "learning",
            Layout::Partitioned(parts) => match parts.overflow {
                Overflow::Learning(_) => "parts+learning",
                Overflow::Flat(_) => "parts+flat",
                Overflow::Bands(_) => "parts+bands",
            },
        }
    }
}

#[cfg(test)]
impl<K: AddressKey, V> std::ops::Index<&K> for AddressMap<K, V> {
    type Output = V;

    fn index(&self, key: &K) -> &V {
        self.get(key).expect("no entry found for key")
    }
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

    // ---- Upstream #429's tests of the index (bb184d8 / 750e9b7).

    /// `hw_rt_freed_index` live: a map laid out again with the index or
    /// without holds the same entries, and invalidates the same ones.
    #[test]
    fn a_map_laid_out_again_keeps_its_entries_and_frees_alike() {
        for indexed in [true, false] {
            let mut map: AddressMap<u64, u64> = AddressMap::new(indexed);
            let mut plain: HashMap<u64, u64> = HashMap::new();
            // Clustered in two bands and scattered, past the layout sample.
            let keys = (0..900u64)
                .map(|i| 0x7_0000_0000 + i * 0x1000)
                .chain((0..300u64).map(|i| 0x9_4000_0000 + i * 0x40))
                .chain((0..40u64).map(|i| (i + 1) * 0x13_0000_0000));
            for k in keys {
                map.insert(k, k ^ 5);
                plain.insert(k, k ^ 5);
            }
            let before = map.layout();
            for to in [!indexed, indexed, !indexed] {
                assert_eq!(map.relayout(to), plain.len());
                assert_eq!(map.len(), plain.len());
                for (k, v) in &plain {
                    assert_eq!(map.get(k), Some(v), "{k:#x} after relayout to {to} from {before}");
                }
            }
            let spans = Spans::joined(vec![(0x7_0010_0000, 0x7_0020_0000), (0x9_4000_0100, 0x9_4000_2000)]);
            let removed = map.invalidate(&spans, |_, _, _| {});
            let removed_plain = invalidate(&mut plain, &spans, |&k| k, |_, _, _| {});
            assert_eq!(removed, removed_plain);
            assert_eq!(map.len(), plain.len());
            for (k, v) in &plain {
                assert_eq!(map.get(k), Some(v));
            }
        }
    }

    #[test]
    fn indexed_and_scanned_maps_match_after_mixed_mutations() {
        let mut scanned = AddressMap::new(false);
        let mut indexed = AddressMap::new(true);
        let mut rng = 384_u64;
        for step in 0..4000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let lo = if (rng & 8) == 0 {
                rng % 128
            } else {
                u64::MAX - rng % 128
            };
            let key = (lo, (rng % 3) as u32, i32::MIN + (rng % 7) as i32);
            match rng % 16 {
                0..=1 => assert_eq!(indexed.remove(&key), scanned.remove(&key)),
                2..=3 => {
                    let hi = lo.saturating_add(rng % 5);
                    let spans = Spans::joined(vec![(lo, hi), (2, 4), (7, 7)]);
                    let mut a = Vec::new();
                    let mut b = Vec::new();
                    let count =
                        scanned.invalidate(&spans, |va, value, span| a.push((va, *value, span)));
                    assert_eq!(
                        indexed.invalidate(&spans, |va, value, span| b.push((va, *value, span))),
                        count
                    );
                    a.sort_unstable();
                    b.sort_unstable();
                    assert_eq!(a, b);
                }
                4 => {
                    let hi = lo.saturating_add(16);
                    let mut expected = scanned.keys_in((lo, hi));
                    let mut actual = indexed.keys_in((lo, hi));
                    expected.sort_unstable();
                    actual.sort_unstable();
                    assert_eq!(actual, expected);
                }
                _ => assert_eq!(indexed.insert(key, step), scanned.insert(key, step)),
            }
            assert_eq!(indexed.len(), scanned.len());
            assert!(
                scanned
                    .iter()
                    .all(|(key, value)| indexed.get(key) == Some(value))
            );
        }
    }

    #[test]
    fn indexed_ranges_cover_all_keys_at_the_lower_boundary() {
        let mut index = AddressMap::new(true);
        for key in [(3, 0, i32::MIN), (3, 0, -1), (3, 1, 0), (4, 0, i32::MIN)] {
            index.insert(key, key);
        }
        assert_eq!(index.invalidate(&Spans::One((3, 4)), |_, _, _| {}), 3);
        assert!(index.get(&(4, 0, i32::MIN)).is_some());
        let mut flips = AddressMap::new(true);
        flips.insert((3, 0, false), 0);
        flips.insert((3, 0, true), 1);
        let mut keys = flips.keys_in((3, 4));
        keys.sort_unstable();
        assert_eq!(keys, [(3, 0, false), (3, 0, true)]);
    }

    #[test]
    fn dense_eviction_leaves_the_index_ready_for_later_sparse_frees() {
        let ranges = [
            vec![(0, 900)],
            vec![(500, 1400)],
            vec![(250, 850)],
            vec![(20, 40), (150, 500)],
        ];
        for ranges in ranges {
            let mut scanned = AddressMap::new(false);
            let mut indexed = AddressMap::new(true);
            for key in 0..1024 {
                scanned.insert(key, key);
                indexed.insert(key, key);
            }
            for spans in [
                Spans::joined(ranges),
                Spans::One((2, 4)),
                Spans::One((995, 1000)),
            ] {
                let mut a = Vec::new();
                let mut b = Vec::new();
                assert_eq!(
                    scanned.invalidate(&spans, |va, _, _| a.push(va)),
                    indexed.invalidate(&spans, |va, _, _| b.push(va)),
                );
                a.sort_unstable();
                b.sort_unstable();
                assert_eq!(a, b);
                assert_eq!(indexed.len(), scanned.len());
                assert!(
                    scanned
                        .iter()
                        .all(|(key, value)| indexed.get(key) == Some(value))
                );
                let mut expected = scanned.keys_in((0, 1024));
                let mut actual = indexed.keys_in((0, 1024));
                expected.sort_unstable();
                actual.sort_unstable();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn block_edges_and_multiple_dense_ranges_keep_exact_composite_keys() {
        const BLOCK: u64 = 1 << BLOCK_SHIFT;
        let mut scanned = AddressMap::new(false);
        let mut indexed = AddressMap::new(true);
        for block in 0..10 {
            for offset in (0..256).chain([BLOCK - 1]) {
                for tail in [i32::MIN, 0] {
                    let key = (block * BLOCK + offset, 0, tail);
                    indexed.insert(key, block);
                    scanned.insert(key, block);
                }
            }
        }
        let ranges = [
            (BLOCK - 1, BLOCK + 1),
            (2 * BLOCK + 30, 5 * BLOCK + 20),
            (7 * BLOCK, 8 * BLOCK),
        ];
        let removed = indexed.invalidate(&Spans::joined(ranges.to_vec()), |_, _, _| {});
        assert_eq!(
            removed,
            scanned.invalidate(&Spans::joined(ranges.to_vec()), |_, _, _| {})
        );
        assert_eq!(indexed.len(), scanned.len());
        assert!(
            scanned
                .iter()
                .all(|(key, value)| indexed.get(key) == Some(value))
        );
        let mut kept = scanned.keys_in((0, 10 * BLOCK));
        let mut actual = indexed.keys_in((0, 10 * BLOCK));
        kept.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, kept);
        let mut edge = indexed.keys_in((BLOCK, BLOCK + 2));
        edge.sort_unstable();
        assert_eq!(edge, [(BLOCK + 1, 0, i32::MIN), (BLOCK + 1, 0, 0)]);
    }

    #[test]
    fn wrapped_shards_do_not_collect_unrelated_addresses() {
        const BLOCK: u64 = 1 << BLOCK_SHIFT;
        const CYCLE: u64 = BLOCK * SHARDS as u64;
        let mut map = AddressMap(Layout::Partitioned(Box::new(Partitions::new(0))));
        for key in [
            0,
            CYCLE - 1,
            CYCLE,
            CYCLE + 48,
            2 * CYCLE,
            u64::MAX - 1,
            u64::MAX,
        ] {
            map.insert(key, key);
        }
        let spans = Spans::joined(vec![(CYCLE - 1, CYCLE + 1), (u64::MAX - 1, u64::MAX)]);
        let mut removed = Vec::new();
        assert_eq!(map.invalidate(&spans, |va, _, _| removed.push(va)), 3);
        removed.sort_unstable();
        assert_eq!(removed, [CYCLE - 1, CYCLE, u64::MAX - 1]);
        assert_eq!(
            map.invalidate(&Spans::One((1, 2 * CYCLE + 1)), |_, _, _| {}),
            2
        );
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(&0), Some(&0));
        assert_eq!(map.get(&u64::MAX), Some(&u64::MAX));
    }

    #[test]
    fn direct_window_at_top_of_address_space_does_not_wrap() {
        let home = u64::MAX >> BAND_SHIFT;
        let mut map = AddressMap(Layout::Partitioned(Box::new(Partitions::new(home))));
        for key in [0, u64::MAX - 1, u64::MAX] {
            map.insert(key, key);
        }
        assert_eq!(
            map.invalidate(&Spans::One((u64::MAX - 1, u64::MAX)), |_, _, _| {}),
            1
        );
        assert_eq!(map.get(&0), Some(&0));
        assert_eq!(map.get(&u64::MAX), Some(&u64::MAX));
    }

    #[test]
    fn distant_bands_with_matching_low_bits_still_count_as_dispersed() {
        let mut map = AddressMap::new(true);
        for n in 0..LAYOUT_SAMPLE as u64 {
            let key = n << (BAND_SHIFT + 9);
            map.insert(key, key);
        }
        assert!(matches!(map.0, Layout::Flat(_)));
    }

    #[test]
    fn disjoint_notices_in_one_overflow_band_remove_each_key_once() {
        const BAND: u64 = 2 << BAND_SHIFT;
        let mut map = AddressMap(Layout::Partitioned(Box::new(Partitions::new(0))));
        for key in [0, BAND + 1, BAND + 4, BAND + 7, 2 * BAND] {
            map.insert(key, key);
        }
        let spans = Spans::joined(vec![
            (BAND, BAND + 2),
            (BAND + 6, BAND + 8),
            (2 * BAND, 2 * BAND + 1),
        ]);
        let mut evicted = Vec::new();
        assert_eq!(map.invalidate(&spans, |va, _, _| evicted.push(va)), 3);
        evicted.sort_unstable();
        assert_eq!(evicted, [BAND + 1, BAND + 7, 2 * BAND]);
        assert_eq!(map.len(), 2);
        *map.get_mut(&(BAND + 4)).unwrap() = 12;
        assert_eq!(map.remove(&(BAND + 4)), Some(12));
        assert_eq!(map.insert(2 * BAND, 11), None);
        assert_eq!(map.get(&(2 * BAND)), Some(&11));
    }

    #[test]
    fn layout_learning_preserves_values_and_rejects_dispersed_addresses() {
        let mut clustered = AddressMap::new(true);
        let mut scattered = AddressMap::new(true);
        for n in 0..LAYOUT_SAMPLE as u64 {
            assert_eq!(clustered.insert(n * 256, n), None);
            assert_eq!(scattered.insert(n << BAND_SHIFT, n), None);
        }
        assert!(matches!(clustered.0, Layout::Partitioned(_)));
        assert!(matches!(scattered.0, Layout::Flat(_)));
        for n in 0..LAYOUT_SAMPLE as u64 {
            assert_eq!(clustered.get(&(n * 256)), Some(&n));
            assert_eq!(scattered.get(&(n << BAND_SHIFT)), Some(&n));
        }
    }

    #[test]
    fn dispersed_overflow_stays_flat_after_home_promotion() {
        let mut map = AddressMap::new(true);
        for key in 0..(MAX_FLATTEN_KEYS as u64 + 1) {
            map.insert(key, key);
        }
        for band in 2..16 {
            let key = band << BAND_SHIFT;
            map.insert(key, key);
        }
        let Layout::Partitioned(parts) = &map.0 else {
            panic!("expected direct home partitions");
        };
        assert!(matches!(parts.overflow, Overflow::Flat(_)));
        assert_eq!(
            map.invalidate(
                &Spans::One((3 << BAND_SHIFT, 9 << BAND_SHIFT)),
                |_, _, _| {}
            ),
            6
        );
        assert_eq!(map.get(&(2 << BAND_SHIFT)), Some(&(2 << BAND_SHIFT)));
        assert_eq!(map.get(&(9 << BAND_SHIFT)), Some(&(9 << BAND_SHIFT)));
    }

    #[test]
    fn a_small_table_flattens_when_growth_becomes_dispersed() {
        let mut map = AddressMap::new(true);
        for key in 0..LAYOUT_SAMPLE as u64 {
            map.insert(key, key);
        }
        for key in [2 << BAND_SHIFT, 3 << BAND_SHIFT] {
            map.insert(key, key);
        }
        assert!(matches!(map.0, Layout::Flat(_)));
        let mut seen = Vec::new();
        map.visit(|&key, &value| {
            assert_eq!(key, value);
            seen.push(key);
        });
        seen.sort_unstable();
        assert!(
            seen.into_iter()
                .eq((0..LAYOUT_SAMPLE as u64).chain([2 << BAND_SHIFT, 3 << BAND_SHIFT]))
        );
    }

    // ---- This tree's equivalence test: the index against the linear scan
    // (`invalidate` over a plain `HashMap`, the path with the switch off),
    // over registries shaped like the title's and free ranges of every kind.

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    /// The shapes of the addresses a registry gets: clustered in its home
    /// bands, with a few far ones, spread over many bands, scattered
    /// anywhere, or at the ends of the address space.
    fn address(rng: &mut Rng, shape: u64, home: u64) -> u64 {
        const BLOCK: u64 = 1 << BLOCK_SHIFT;
        const BAND: u64 = 1 << BAND_SHIFT;
        let aligned = |rng: &mut Rng, a: u64| match rng.below(4) {
            0 => a & !0xffff,
            1 => a & !0xff,
            _ => a,
        };
        match shape {
            // Clustered: the home band and the next (the direct window).
            0 => {
                let a = home + rng.below(2 * BAND);
                aligned(rng, a)
            }
            // Clustered, with one in eight far away (overflow bands).
            1 => {
                if rng.below(8) == 0 {
                    let a = home + (2 + rng.below(40)) * BAND + rng.below(BAND);
                    aligned(rng, a)
                } else {
                    let a = home + rng.below(2 * BAND);
                    aligned(rng, a)
                }
            }
            // Over a few hundred bands: dispersed.
            2 => {
                let a = home + rng.below(600) * BAND + rng.below(BLOCK);
                aligned(rng, a)
            }
            // Anywhere.
            3 => rng.next(),
            // The ends of the address space, and block and band edges.
            _ => match rng.below(5) {
                0 => rng.below(4 * BLOCK),
                1 => u64::MAX - rng.below(4 * BLOCK),
                2 => home + rng.below(3) * BAND - 2 + rng.below(4),
                3 => home + rng.below(40) * BLOCK - 2 + rng.below(4),
                _ => home + rng.below(2 * BAND),
            },
        }
    }

    /// A free range near `at`: a page or a few, a run of blocks, a band or
    /// more, empty, or to the top of the address space.
    fn range(rng: &mut Rng, at: u64) -> Span {
        let lo = match rng.below(3) {
            0 => at,
            1 => at & !0xffff,
            _ => at.saturating_sub(rng.below(1 << 20)),
        };
        // (The widest are rare, or no registry would grow to be indexed.)
        let len = match rng.below(1000) {
            0..=19 => 0,
            20..=599 => 0x10000 * (1 + rng.below(4)),
            600..=799 => rng.below(0x100) + 1,
            800..=959 => rng.below(1 << 22),
            960..=979 => rng.below(8 << BLOCK_SHIFT),
            980..=991 => (1 + rng.below(3)) << BAND_SHIFT,
            992..=996 => rng.below(64) << BAND_SHIFT,
            _ => u64::MAX,
        };
        (lo, lo.saturating_add(len))
    }

    /// Both the plain map and the index, after every step: the same
    /// entries, with the same values.
    fn same<K: AddressKey + std::fmt::Debug, V: PartialEq + std::fmt::Debug>(
        plain: &HashMap<K, V>,
        index: &AddressMap<K, V>,
    ) {
        assert_eq!(index.len(), plain.len());
        for (key, value) in plain {
            assert_eq!(index.get(key), Some(value), "{key:?}");
        }
        assert_eq!(index.iter().count(), plain.len());
    }

    fn equivalence<K: AddressKey + std::fmt::Debug>(seed: u64, key: impl Fn(u64, u64) -> K) {
        let mut rng = Rng(seed);
        let shape = seed % 5;
        let home = (1 + rng.below(1 << 20)) << BAND_SHIFT;
        let mut plain: HashMap<K, u64> = HashMap::new();
        let mut index = AddressMap::new(true);
        let mut keys: Vec<K> = Vec::new();
        let mut layouts = std::collections::BTreeSet::new();
        // Grow in bursts, so the layout is chosen at its sample and the
        // overflow learns later; frees and removes in between.
        let target = [600, 3000, 10_000][rng.below(3) as usize];
        for step in 0..target * 2 {
            let n = rng.next();
            match n % 32 {
                // A free of one range (a page-mapping group's run, or a free
                // with the batching off).
                0..=1 => {
                    let at = keys.get(rng.below(keys.len() as u64) as usize).map_or(home, |k| k.address());
                    let spans = Spans::One(range(&mut rng, at));
                    let (mut a, mut b) = (Vec::new(), Vec::new());
                    let count = invalidate(&mut plain, &spans, |k| k.address(), |va, v, span| a.push((va, *v, span)));
                    assert_eq!(index.invalidate(&spans, |va, v, span| b.push((va, *v, span))), count);
                    a.sort_unstable();
                    b.sort_unstable();
                    assert_eq!(a, b, "seed {seed} step {step}: one range");
                }
                // A batch, joined as the gate joins its notices.
                2 => {
                    let notices: Vec<Span> = (0..1 + rng.below(12))
                        .map(|_| {
                            let at = keys.get(rng.below(keys.len() as u64) as usize).map_or(home, |k| k.address());
                            range(&mut rng, at)
                        })
                        .collect();
                    let spans = if rng.below(2) == 0 { Spans::from_notices(&notices) } else { Spans::joined(notices) };
                    let (mut a, mut b) = (Vec::new(), Vec::new());
                    let count = invalidate(&mut plain, &spans, |k| k.address(), |va, v, span| a.push((va, *v, span)));
                    assert_eq!(index.invalidate(&spans, |va, v, span| b.push((va, *v, span))), count);
                    a.sort_unstable();
                    b.sort_unstable();
                    assert_eq!(a, b, "seed {seed} step {step}: a batch");
                }
                // The keys a build's bytes hold.
                3..=5 => {
                    let at = keys.get(rng.below(keys.len() as u64) as usize).map_or(home, |k| k.address());
                    let (lo, hi) = range(&mut rng, at);
                    let mut expected: Vec<K> =
                        plain.keys().copied().filter(|k| lo <= k.address() && k.address() < hi).collect();
                    let mut actual = index.keys_in((lo, hi));
                    expected.sort_unstable();
                    actual.sort_unstable();
                    assert_eq!(actual, expected, "seed {seed} step {step}: keys in {lo:#x}..{hi:#x}");
                }
                // Removed one by one (a REUSE drop, a TLAS gone).
                6..=8 if !keys.is_empty() => {
                    let k = keys.swap_remove(rng.below(keys.len() as u64) as usize);
                    assert_eq!(index.remove(&k), plain.remove(&k));
                }
                // The idle meshlet caches expire.
                9 if rng.below(16) == 0 => {
                    let cut = rng.below(step as u64 + 1);
                    plain.retain(|_, v| *v >= cut);
                    index.retain(|_, v| *v >= cut);
                }
                // Changed in place.
                10 if !keys.is_empty() => {
                    let k = keys[rng.below(keys.len() as u64) as usize];
                    if let (Some(a), Some(b)) = (plain.get_mut(&k), index.get_mut(&k)) {
                        *a += 1;
                        *b += 1;
                    }
                    assert_eq!(index.contains_key(&k), plain.contains_key(&k));
                }
                // Mostly: written (new, or again at a known address).
                _ => {
                    let k = if !keys.is_empty() && rng.below(4) == 0 {
                        keys[rng.below(keys.len() as u64) as usize]
                    } else {
                        key(address(&mut rng, shape, home), rng.next())
                    };
                    keys.push(k);
                    assert_eq!(index.insert(k, step as u64), plain.insert(k, step as u64));
                }
            }
            if step % 128 == 0 || plain.len() < 64 {
                same(&plain, &index);
            }
            layouts.insert(index.layout());
            if keys.len() > 4 * target {
                keys.retain(|k| plain.contains_key(k));
            }
        }
        same(&plain, &index);
        // Every key goes with one range over the whole address space.
        let all = Spans::One((0, u64::MAX));
        let a = invalidate(&mut plain, &all, |k| k.address(), |_, _, _| {});
        assert_eq!(index.invalidate(&all, |_, _, _| {}), a);
        assert!(plain.keys().all(|k| k.address() == u64::MAX));
        same(&plain, &index);
        // (Which layouts were met: the shapes are meant to reach them all.)
        LAYOUTS.lock().unwrap().extend(layouts);
    }

    static LAYOUTS: Mutex<std::collections::BTreeSet<&'static str>> = Mutex::new(std::collections::BTreeSet::new());

    #[test]
    fn the_index_invalidates_what_the_scan_does_on_random_registries_and_frees() {
        for seed in 1..=40u64 {
            let seed = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            equivalence(seed, |va, _| va);
            equivalence(seed ^ 0x5555, |va, n| (va, (n % 3) as u32, n & 4 != 0));
            equivalence(seed ^ 0xaaaa, |va, n| (va, (n % 5) as u32, (n >> 8) as i32 % 3));
        }
        let met = LAYOUTS.lock().unwrap().clone();
        eprintln!("layouts met: {met:?}");
        for layout in ["flat", "parts+flat", "parts+bands"] {
            assert!(met.contains(layout), "layout {layout} not reached: {met:?}");
        }
    }
}
