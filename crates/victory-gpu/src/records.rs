use std::collections::HashMap;
use std::sync::atomic::{
    AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::descriptor::host::HostHeap;
use crate::descriptor::{Heap, VIEW_TAG, View};

pub(crate) const SLOTS: u32 = 1 << 20;
pub(crate) const RESERVED: u32 = 2 * victory_shader::emit::RECORDS_CHUNKS + 2;
pub(crate) const BUFFER: u32 = 1 << 31;
pub(crate) const UNCOVERED: u32 = 1 << 30;
pub(crate) const SLOT: u32 = victory_shader::emit::RECORD_SLOTS;
const ROW: usize = 16;
const ROWS: usize =
    (victory_shader::emit::RECORDS_ENTRIES + victory_shader::emit::RECORDS_SHAPES) as usize;
const SHARDS: usize = 64;
const AUDIT: u32 = 8192;
const LONG: u32 = 64;
const BUSY: u32 = 1 << 30;
const SIDE: usize = 64 << 20;
const PLACES: usize = victory_shader::emit::RECORD_PLACES as usize;
const PLACE: usize = 16;
const KICKS: usize = 64;
const MOST: u64 = 64 << 10;

type Shard = Mutex<HashMap<u64, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>>;

pub(crate) struct Canon {
    heap: &'static Heap,
    pub(crate) host: &'static HostHeap,
    start: u64,
    keys: Box<[AtomicU64]>,
    refs: Box<[AtomicU32]>,
    named: Box<[AtomicU32]>,
    shards: Box<[Shard]>,
    /// Freed slots in the order they were freed (entries left over are
    /// skipped: [`Canon::parked`]); taken oldest first with
    /// [`canon_oldest_first`], else newest first.
    free: Mutex<std::collections::VecDeque<u32>>,
    next: AtomicU32,
    cursor: AtomicU32,
    /// Per slot: on the free list and not taken yet. With
    /// [`record_keep_freed`] a freed slot keeps its key, place, record and
    /// view until it is taken ([`Canon::take`]); named again before that, it
    /// is back in use ([`Canon::revive`]). Entries of `free` whose flag is
    /// clear are left over and skipped.
    parked: Box<[std::sync::atomic::AtomicBool]>,
    /// How many slots are parked (free and not taken).
    free_n: AtomicU32,
    /// Per slot: the newest submission (low 32 bits) that may have named it
    /// when a cell or a draw last did ([`record_fence`]).
    last: Box<[AtomicU32]>,
}

unsafe impl Send for Canon {}
unsafe impl Sync for Canon {}

static STATS: [AtomicU64; 23] = [const { AtomicU64::new(0) }; 23];
/// Counts of [`unmade_part`] (not reset by the records line).
static MORE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static STEP: AtomicU32 = AtomicU32::new(1);
static REST: AtomicU32 = AtomicU32::new(u32::MAX);

fn step() -> u32 {
    STEP.load(Relaxed)
}
const MADE: usize = 0;
const FREED: usize = 1;
const TOLD: usize = 2;
const MOVED: usize = 3;
const STALE: usize = 4;
const RESTED: usize = 16;
pub(crate) const SCANNED: usize = 5;
pub(crate) const SLOW: usize = 6;
const COPIED: usize = 7;
const COPIED_BYTES: usize = 8;
const LEFT: usize = 9;
const STOOD: usize = 10;
const FULL: usize = 11;
pub(crate) const FRESH: usize = 12;
pub(crate) const WRITTEN: usize = 13;
pub(crate) const AGAIN: usize = 14;
pub(crate) const FIRST: usize = 15;
pub(crate) const UNPLANNED: usize = 17;
pub(crate) const APART: usize = 20;
const UNMADE: usize = 21;
const UNPLACED: usize = 22;
/// [`MORE`]: freed slots that kept their record ([`record_keep_freed`]),
/// taken again so, named again before that, slots handed out at a take
/// although a submission since their last use may still run (none left
/// fenced: [`record_fence`]), rests and frees put off so, retries of told
/// cells ([`told_retry`]) put off for the round's budget.
const PARKED: usize = 0;
const TAKEN_PARKED: usize = 1;
const REVIVED: usize = 2;
const UNFENCED_TAKE: usize = 3;
const FENCED_RECLAIM: usize = 4;
const RETRY_OVER: usize = 5;
const REMADE: usize = 18;

pub(crate) fn count(what: usize, n: u64) {
    STATS[what].fetch_add(n, Relaxed);
}

/// A whole-number switch: the live control while set, else the launch's
/// environment variable (read once), else `default`.
fn switch(
    knob: &crate::live::Knob,
    launched: &'static OnceLock<i64>,
    env: &str,
    default: i64,
) -> i64 {
    knob.get().unwrap_or_else(|| {
        *launched.get_or_init(|| {
            std::env::var(env)
                .ok()
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(default)
        })
    })
}

/// `VICTORY_RECORD_KEEP_FREED` (live `record_keep_freed`; default 1): a slot
/// the records free keeps its key, its place, its record and its view until
/// the slot is taken for another key, instead of losing them at once (a
/// record copy the GPU still read then found slot 0, black, or the slot's
/// cyan). Named again meanwhile, it is in use again. 0: as before.
pub(crate) fn record_keep_freed() -> bool {
    static LAUNCHED: OnceLock<i64> = OnceLock::new();
    switch(
        &crate::live::RECORD_KEEP_FREED,
        &LAUNCHED,
        "VICTORY_RECORD_KEEP_FREED",
        1,
    ) != 0
}

/// `VICTORY_RECORD_FENCE` (live `record_fence`; default 16): a slot is put to
/// rest, freed or taken for another key only once every submission that
/// may have named it when a cell or a draw last did has finished, and this
/// many more (review E R1: the rest age alone is a frame delay only by the
/// size of the title's heaps). 0: by age alone, as before.
pub(crate) fn record_fence() -> u32 {
    static LAUNCHED: OnceLock<i64> = OnceLock::new();
    switch(
        &crate::live::RECORD_FENCE,
        &LAUNCHED,
        "VICTORY_RECORD_FENCE",
        16,
    )
    .clamp(0, 1 << 20) as u32
}

/// `VICTORY_CANON_OLDEST_FIRST` (live `canon_oldest_first`; default 1,
/// best1204n, after rdna2-3 6b70334): freed view slots are taken again oldest
/// first (FIFO), not newest first (LIFO). The newest freed is the slot most
/// likely still named by a record copy the CPU does not count and read by
/// lists in flight, and with [`record_keep_freed`] the one most likely named
/// again (revived) if left alone: oldest first gives every freed slot the
/// whole free pool's time before it is evicted and taken for another key.
/// Order only: a slot is parked only once [`record_fence`]d and
/// unreferenced, an entry left over (revived, or parked again later) is
/// skipped or taken on its flag as before, and `evict` still refuses a slot
/// a cell holds again. 0: newest first, as before.
pub(crate) fn canon_oldest_first() -> bool {
    static LAUNCHED: OnceLock<i64> = OnceLock::new();
    switch(
        &crate::live::CANON_OLDEST_FIRST,
        &LAUNCHED,
        "VICTORY_CANON_OLDEST_FIRST",
        1,
    ) != 0
}

/// The next entry of the free list: the oldest with `oldest`, else the
/// newest ([`canon_oldest_first`]).
fn next_free(free: &mut std::collections::VecDeque<u32>, oldest: bool) -> Option<u32> {
    if oldest {
        free.pop_front()
    } else {
        free.pop_back()
    }
}

/// The next slot of the free list `free` still parked, its flag of
/// `parked` cleared (it is taken), in the order [`next_free`] gives. Entries
/// left over (named again since, or taken by another entry of the same slot
/// parked again) are dropped.
fn pop_parked(
    free: &Mutex<std::collections::VecDeque<u32>>,
    parked: &[std::sync::atomic::AtomicBool],
    oldest: bool,
) -> Option<u32> {
    loop {
        let slot = next_free(&mut free.lock().unwrap_or_else(|e| e.into_inner()), oldest)?;
        let Some(flag) = parked.get(slot as usize) else {
            continue;
        };
        if flag.load(Acquire) && flag.swap(false, AcqRel) {
            return Some(slot);
        }
    }
}

/// `VICTORY_TOLD_RETRY` (live `told_retry`; default 2048, 256 in best1204l): a told cell that
/// names its slot already, whose slot is not made from its record and does
/// not wait for that lawfully (a texture object's host copy, a Flip, kept at
/// rest), has it made again, up to this many a round (review E R4: a Flip
/// dropped, a texture the pass took out of its queue, left them unmade for
/// good, ~1,000 at steady state). 0: as before. Raised to 2048 in best1204m:
/// a retry is one `HostHeap::mirror` (a view made, ~1-5 us; the five-second
/// line now times them), the told cells run on the record jobs' threads, and
/// with [`crate::descriptor::host::told_lawful`] the cells that only used up
/// the budget no longer ask for one.
pub(crate) fn told_retry() -> u32 {
    static LAUNCHED: OnceLock<i64> = OnceLock::new();
    switch(
        &crate::live::TOLD_RETRY,
        &LAUNCHED,
        "VICTORY_TOLD_RETRY",
        2048,
    )
    .clamp(0, 1 << 20) as u32
}

/// Retries of told cells left this round ([`told_retry`]).
static RETRIES: AtomicU32 = AtomicU32::new(0);

pub(crate) fn apart(address: u64, len: u64, format: u32, unordered: bool) {
    if STATS[APART].fetch_add(1, Relaxed) < 24 {
        tracing::warn!(
            address = format_args!("{address:#x}"),
            len,
            format,
            unordered,
            covered = covered(address, len),
            "records: a buffer view read by number is made on a copy apart from title memory"
        );
    }
}

pub(crate) fn unmade(view: &View) -> bool {
    let Some((start, len)) = range(view).filter(|&(start, len)| start != 0 && len != 0) else {
        return false;
    };
    static SAID: AtomicU32 = AtomicU32::new(0);
    STATS[UNMADE].fetch_add(1, Relaxed);
    if SAID.fetch_add(1, Relaxed) < 16 {
        tracing::warn!(
            start = format_args!("{start:#x}"),
            len,
            covered = covered(start, len),
            word = format_args!("{:#x}", crate::descriptor::host::slot_word(view)),
            "records: a buffer view read by number could not be made yet; it is tried again when it is next named"
        );
    }
    true
}

pub(crate) fn canon() -> &'static Canon {
    static CANON: OnceLock<Canon> = OnceLock::new();
    let mut fresh = false;
    let c = CANON.get_or_init(|| {
        fresh = true;
        Canon::new()
    });
    if fresh {
        READY.store(std::ptr::from_ref(c) as usize, Release);
        for (chunk, buffer, bytes) in crate::um::mirrors() {
            c.show(chunk, &buffer, bytes);
        }
        match table() {
            Some(t) => c.host.raw_at(
                victory_shader::emit::records() + 2 * victory_shader::emit::RECORDS_CHUNKS,
                &t.buffer,
                t.offset,
                (ROWS * ROW) as u64,
            ),
            None => tracing::error!(
                "records: no table of the views' places; buffers read by their records read nothing"
            ),
        }
        match places() {
            Some(p) => c.host.raw_at(
                victory_shader::emit::records() + 2 * victory_shader::emit::RECORDS_CHUNKS + 1,
                &p.card.buffer,
                p.card.offset,
                (PLACES * PLACE) as u64,
            ),
            None => tracing::error!(
                "records: no table of the views' slots; textures read by their records read nothing"
            ),
        }
        tracing::info!(
            slots = SLOTS,
            first = victory_shader::emit::records(),
            "records: the card reads the title's view records and its memory by address"
        );
    }
    c
}

static READY: AtomicUsize = AtomicUsize::new(0);

/// Whether `host` is the heap of views by record and a cell of a title heap
/// names its slot `slot` now (it holds it: `refs`, taken by `told_at`).
/// False before the heap is made (no lookup that could make it).
pub(crate) fn named_slot(host: &HostHeap, slot: u32) -> bool {
    let at = READY.load(Acquire);
    if at == 0 {
        return false;
    }
    let c = unsafe { &*(at as *const Canon) };
    std::ptr::eq(c.host, host)
        && c.refs.get(slot as usize).is_some_and(|refs| {
            let n = refs.load(Acquire);
            n != 0 && n < BUSY
        })
}

pub(crate) fn mirrored(chunk: usize, buffer: &ID3D12Resource, bytes: u64) {
    let at = READY.load(Acquire);
    if at != 0 {
        unsafe { &*(at as *const Canon) }.show(chunk, buffer, bytes);
    }
}

pub(crate) fn before_send() {
    crate::um::mirror_wanted();
}

fn shard_of(key: u64) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % SHARDS
}

fn key_of(i: u32, generation: u32) -> u64 {
    u64::from(generation) << 32 | u64::from(i)
}

fn read(handle: u64) -> [u32; 4] {
    unsafe { (handle as *const [u32; 4]).read_volatile() }
}

struct Table {
    buffer: ID3D12Resource,
    offset: u64,
    data: usize,
}

unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Table {
    fn new(bytes: usize, name: &'static str, said: &'static str) -> Option<Table> {
        let card = Some(crate::um::own(bytes, true)).flatten().and_then(|at| {
            let (buffer, offset) = crate::um::mirror_at(at as u64, bytes as u64)?;
            Some(Table {
                buffer,
                offset,
                data: at,
            })
        });
        let table = match card {
            Some(table) => table,
            None => {
                let (buffer, data) = crate::host::host()?.upload_buffer(bytes as u64)?;
                crate::host::name(&buffer, || name.to_owned());
                Table {
                    buffer,
                    offset: 0,
                    data: data as usize,
                }
            }
        };
        unsafe { std::ptr::write_bytes(table.data as *mut u8, 0, bytes) };
        tracing::info!(
            at = format_args!("{:#x}", table.data),
            mb = bytes >> 20,
            card = crate::um::dedicated_vram(table.data, bytes),
            "records: {said}"
        );
        Some(table)
    }
}

fn table() -> Option<&'static Table> {
    static TABLE: OnceLock<Option<Table>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            Table::new(
                ROWS * ROW,
                "where the views of title memory lie, by record",
                "the table of the views' places",
            )
        })
        .as_ref()
}

struct Places {
    card: Table,
    held: Box<[AtomicU32]>,
    moving: Mutex<()>,
}

fn places() -> Option<&'static Places> {
    static PLACES_TABLE: OnceLock<Option<Places>> = OnceLock::new();
    PLACES_TABLE
        .get_or_init(|| {
            Some(Places {
                card: Table::new(
                    PLACES * PLACE,
                    "the views' slots, by record",
                    "the table of the views' slots",
                )?,
                held: (0..PLACES).map(|_| AtomicU32::new(0)).collect(),
                moving: Mutex::new(()),
            })
        })
        .as_ref()
}

fn places_of(key: u64) -> [usize; 2] {
    victory_shader::emit::record_places(key as u32, (key >> 32) as u32)
        .map(|place| place as usize % PLACES)
}

impl Places {
    fn put(&self, at: usize, key: u64, slot: u32) {
        let to = (self.card.data + at * PLACE) as *mut u32;
        // The table is in the card's memory, written through a
        // write-combined window: without the fences the card may see the new
        // key beside the old slot (a cuckoo move), another view's texture
        // for a read (review E 2a).
        unsafe {
            to.add(2).write_volatile(0);
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            to.write_volatile(key as u32);
            to.add(1).write_volatile((key >> 32) as u32);
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            to.add(2).write_volatile(slot);
        }
        self.held[at].store(slot, Release);
    }

    fn find(&self, keys: &[AtomicU64], key: u64) -> u32 {
        for at in places_of(key) {
            let slot = self.held[at].load(Acquire);
            if slot != 0
                && keys
                    .get(slot as usize)
                    .is_some_and(|k| k.load(Acquire) == key)
            {
                return slot;
            }
        }
        0
    }

    fn way(&self, keys: &[AtomicU64], first: usize) -> Option<Vec<usize>> {
        let mut way = vec![first];
        while let Some(&at) = way.last() {
            let slot = self.held[at].load(Acquire);
            if slot == 0 {
                return Some(way);
            }
            if way.len() > KICKS {
                return None;
            }
            let [a, b] = places_of(keys.get(slot as usize)?.load(Acquire));
            let next = if a == at { b } else { a };
            if way.contains(&next) {
                return None;
            }
            way.push(next);
        }
        None
    }

    fn insert(&self, keys: &[AtomicU64], key: u64, slot: u32) -> bool {
        let _moving = self.moving.lock().unwrap_or_else(|e| e.into_inner());
        let [a, b] = places_of(key);
        let Some(way) = self.way(keys, a).or_else(|| self.way(keys, b)) else {
            return false;
        };
        for pair in way.windows(2).rev() {
            let moved = self.held[pair[0]].load(Acquire);
            let Some(moved_key) = keys.get(moved as usize).map(|k| k.load(Acquire)) else {
                return false;
            };
            self.put(pair[1], moved_key, moved);
        }
        self.put(way[0], key, slot);
        true
    }

    fn remove(&self, key: u64, slot: u32) {
        let _moving = self.moving.lock().unwrap_or_else(|e| e.into_inner());
        for at in places_of(key) {
            if self.held[at].load(Acquire) == slot {
                self.put(at, 0, 0);
            }
        }
    }
}

fn row(at: usize, view: Option<&View>) {
    let Some(t) = table() else {
        return;
    };
    if at >= ROWS {
        return;
    }
    let words = match view.map(|view| (kind(view), view)) {
        Some((Kind::Buffer, view)) => match range(view) {
            Some((start, len)) => {
                crate::um::lazy::want(start as usize, len as usize);
                crate::um::cpu_pointer(start, len, "raw address in record");
                [
                    start as u32,
                    (start >> 32) as u32,
                    len.min(u64::from(u32::MAX)) as u32,
                    crate::descriptor::host::slot_word(view),
                ]
            }
            None => [0; 4],
        },
        Some((Kind::Structure, view)) => {
            let at = crate::descriptor::host::view_address(view).unwrap_or(0);
            crate::um::cpu_pointer(at, 1, "acceleration structure");
            [at as u32, (at >> 32) as u32, u32::MAX, 0]
        }
        _ => [0; 4],
    };
    let to = (t.data + at * ROW) as *mut u32;
    for (n, word) in words.into_iter().enumerate() {
        unsafe { to.add(n).write_volatile(word) };
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn seen(words: &[u32; 4]) -> Option<(u64, u32, u32)> {
    use victory_shader::emit::{RECORD_TAG, RECORDS_ENTRIES};
    let t = table()?;
    let [tag, first, second, _] = *words;
    let kind = second >> 30;
    let row = match kind {
        0 => first.min(RECORDS_ENTRIES - 2),
        2 => RECORDS_ENTRIES + (second >> 8 & 0x3F_FFFF),
        _ => RECORDS_ENTRIES - 1,
    };
    let at = (t.data + row as usize * ROW) as *const [u32; 4];
    let [off_lo, off_hi, table_len, word] = unsafe { at.read_volatile() };
    let at_lo = if kind == 0 { 0 } else { first };
    let at_hi = match kind {
        2 => second & 0xFF,
        1 => second & 0x7FFF,
        _ => 0,
    };
    let (lo, carry) = at_lo.overflowing_add(off_lo);
    let hi = at_hi.wrapping_add(off_hi).wrapping_add(u32::from(carry));
    let code = second >> 15 & 0x7FFF;
    let constant_len = if code < 0x4000 {
        code
    } else {
        (code & 0x3FFF) << 8
    };
    let len = if kind == 1 { constant_len } else { table_len };
    let len = if tag == RECORD_TAG { len } else { 0 };
    Some((u64::from(hi) << 32 | u64::from(lo), len, word))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn expected(view: &View) -> Option<(u64, u64, u32, bool, bool)> {
    let (start, len) = range(view)?;
    Some((
        start,
        len,
        crate::descriptor::host::slot_word(view),
        typed(view),
        start == 0 || len == 0 || covered(start, len),
    ))
}

/// The range a program reading `view` as raw bytes finds for its record in
/// the table ([`row`]: the first byte's title address and the length), for
/// the record to carry it (`victory_shader::emit::records_carry_ranges`).
/// None for a constant buffer view, whose record names it whole, and for a
/// view of no buffer (no bytes there either).
pub(crate) fn carried_range(view: &View) -> Option<(u64, u32)> {
    match kind(view) {
        _ if matches!(view, View::Constant(..)) => None,
        Kind::Buffer => {
            range(view).map(|(start, len)| (start, len.min(u64::from(u32::MAX)) as u32))
        }
        Kind::Structure => Some((
            crate::descriptor::host::view_address(view).unwrap_or(0),
            u32::MAX,
        )),
        Kind::Texture | Kind::Other => None,
    }
}

pub(crate) fn entry_made(i: u32, view: Option<&View>) {
    if i < victory_shader::emit::RECORDS_ENTRIES - 1 {
        row(i as usize, view);
    }
}

pub(crate) fn shape_made(n: u32, view: &View) {
    row(
        victory_shader::emit::RECORDS_ENTRIES as usize + n as usize,
        Some(view),
    );
}

impl Canon {
    fn new() -> Canon {
        crate::descriptor::host::probe_view_limit();
        let made = (victory_shader::emit::records() != 0)
            .then(|| crate::descriptor::canon_heap(SLOTS))
            .flatten()
            .and_then(|heap| heap.host().map(|host| (heap, host)));
        let Some((heap, host)) = made else {
            crate::host::fail(format_args!(
                "records: the heap of views by record could not be made, and shaders read their views through it"
            ));
        };
        let host: &'static HostHeap = unsafe { &*std::ptr::from_ref(host) };
        let cells = |n: u32| (0..n).map(|_| AtomicU32::new(0)).collect::<Box<[_]>>();
        Canon {
            heap,
            host,
            start: heap.start,
            keys: (0..SLOTS).map(|_| AtomicU64::new(0)).collect(),
            refs: cells(SLOTS),
            named: cells(SLOTS),
            shards: (0..SHARDS).map(|_| Shard::default()).collect(),
            free: Mutex::new(std::collections::VecDeque::new()),
            next: AtomicU32::new(1),
            cursor: AtomicU32::new(1),
            parked: (0..SLOTS)
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect(),
            free_n: AtomicU32::new(0),
            last: cells(SLOTS),
        }
    }

    fn show(&self, chunk: usize, buffer: &ID3D12Resource, bytes: u64) {
        let first = victory_shader::emit::records();
        let chunk = chunk as u32;
        if first == 0 || chunk >= victory_shader::emit::RECORDS_CHUNKS {
            return;
        }
        self.host.raw_at(first + chunk, buffer, 0, bytes);
        self.host.raw_uav_at(
            first + victory_shader::emit::RECORDS_CHUNKS + chunk,
            buffer,
            0,
            bytes,
        );
    }

    pub(crate) fn heap(&self) -> &'static Heap {
        self.heap
    }

    pub(crate) fn handle(&self, slot: u32) -> u64 {
        self.start + u64::from(slot) * 32
    }

    pub(crate) fn holds(&self, slot: u32, key: u64) -> bool {
        slot != 0
            && self
                .keys
                .get(slot as usize)
                .is_some_and(|k| k.load(Acquire) == key)
    }

    pub(crate) fn touch(&self, slot: u32) {
        let now = step();
        if let Some(named) = self.named.get(slot as usize)
            && named.load(Relaxed) != now
        {
            named.store(now, Relaxed);
        }
        self.used(slot);
    }

    /// Slot `slot` was named by a cell or a draw: stamped with the newest
    /// submission that may read it ([`record_fence`]), and in use again if
    /// it was freed and not taken ([`Canon::revive`]).
    fn used(&self, slot: u32) {
        if let Some(last) = self.last.get(slot as usize) {
            let now = crate::host::newest_submission() as u32;
            if last.load(Relaxed) != now {
                last.store(now, Relaxed);
            }
        }
        self.revive(slot);
    }

    /// Whether every submission that may have named slot `slot` when it was
    /// last named has finished, and [`record_fence`] more.
    fn fenced(&self, slot: u32) -> bool {
        let lag = record_fence();
        if lag == 0 {
            return true;
        }
        let last = self.last.get(slot as usize).map_or(0, |l| l.load(Relaxed));
        passed(last, crate::host::submissions().1 as u32, lag)
    }

    /// A freed slot not yet taken ([`record_keep_freed`]) was named again:
    /// in use again (its entry on the free list is skipped).
    fn revive(&self, slot: u32) {
        if let Some(parked) = self.parked.get(slot as usize)
            && parked.load(Relaxed)
            && parked.swap(false, AcqRel)
        {
            self.free_n.fetch_sub(1, Relaxed);
            MORE[REVIVED].fetch_add(1, Relaxed);
        }
    }

    /// Puts slot `slot` on the free list (its key let go of already, or
    /// kept until it is taken: [`record_keep_freed`]).
    fn park(&self, slot: u32) {
        if let Some(parked) = self.parked.get(slot as usize)
            && !parked.swap(true, AcqRel)
        {
            self.free_n.fetch_add(1, Relaxed);
            self.free
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(slot);
        }
    }

    /// A free slot with no key: one that was freed (and its key let go of
    /// now, if it kept it), or a new one; 0 if all are taken. Called with
    /// no shard locked.
    fn take(&self) -> u32 {
        // (Parked only once fenced, `reclaim`, and in use again if named
        // since: `revive`. Counted should one not be fenced all the same.)
        let mut taken = 0;
        let oldest = canon_oldest_first();
        while let Some(slot) = pop_parked(&self.free, &self.parked, oldest) {
            self.free_n.fetch_sub(1, Relaxed);
            let key = self.keys[slot as usize].load(Acquire);
            if key == 0 || self.evict(slot, key) {
                if key != 0 {
                    MORE[TAKEN_PARKED].fetch_add(1, Relaxed);
                    if !self.fenced(slot) {
                        MORE[UNFENCED_TAKE].fetch_add(1, Relaxed);
                    }
                }
                taken = slot;
                break;
            }
            // Held meanwhile: in use again.
        }
        if taken != 0 {
            return taken;
        }
        let slot = self.next.fetch_add(1, AcqRel);
        if slot < SLOTS {
            return slot;
        }
        self.next.store(SLOTS, Release);
        0
    }

    /// Lets go of key `key` that freed slot `slot` kept
    /// ([`record_keep_freed`]): out of its shard and the places, its record
    /// zeroed. Its view stays until the slot is made from its new key. False
    /// if a cell holds the slot again (it is in use).
    fn evict(&self, slot: u32, key: u64) -> bool {
        {
            let mut map = self.shards[shard_of(key)]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.keys[slot as usize].load(Acquire) != key
                || self.refs[slot as usize]
                    .compare_exchange(0, BUSY, AcqRel, Acquire)
                    .is_err()
            {
                return false;
            }
            if map.get(&key) == Some(&slot) {
                map.remove(&key);
            }
            if let Some(p) = places() {
                p.remove(key, slot);
            }
            self.keys[slot as usize].store(0, Release);
            unsafe { (self.handle(slot) as *mut [u32; 4]).write_volatile([0; 4]) };
        }
        self.refs[slot as usize].store(0, Release);
        true
    }

    pub(crate) fn slot(&self, key: u64, view: &View, now: bool) -> u32 {
        let frame = step();
        let shard = &self.shards[shard_of(key)];
        let found =
            |map: &HashMap<u64, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>| {
                let &slot = map.get(&key)?;
                self.named[slot as usize].store(frame, Relaxed);
                self.revive(slot);
                Some(slot)
            };
        if let Some(slot) = found(&shard.lock().unwrap_or_else(|e| e.into_inner())) {
            return slot;
        }
        // (Taken with no shard locked: a freed slot that kept its key lets
        // go of it under that key's shard lock.)
        let mut slot = self.take();
        if slot == 0 {
            let rest = REST.load(Relaxed);
            self.reclaim(SLOTS, rest, rest);
            slot = self.take();
        }
        let slot = {
            let mut map = shard.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(found) = found(&map) {
                if slot != 0 {
                    self.park(slot);
                }
                return found;
            }
            if slot == 0 {
                if STATS[FULL].fetch_add(1, Relaxed) == 0 {
                    tracing::error!("records: every view slot is held; new views read nothing");
                }
                return 0;
            }
            self.named[slot as usize].store(frame, Relaxed);
            self.keys[slot as usize].store(key, Release);
            let words = [VIEW_TAG, key as u32, (key >> 32) as u32, slot];
            unsafe { (self.handle(slot) as *mut [u32; 4]).write_volatile(words) };
            if !places().is_some_and(|p| p.insert(&self.keys, key, slot))
                && STATS[UNPLACED].fetch_add(1, Relaxed) == 0
            {
                tracing::error!(
                    key = format_args!("{key:#x}"),
                    slot,
                    "records: no place in the table of the views' slots; the view reads nothing"
                );
            }
            map.insert(key, slot);
            slot
        };
        STATS[MADE].fetch_add(1, Relaxed);
        let _ = view;
        if now {
            self.host.mirror(slot, self.handle(slot), true);
        }
        slot
    }

    fn hold(&self, slot: u32, key: u64) -> bool {
        let Some(refs) = self.refs.get(slot as usize) else {
            return false;
        };
        if refs.fetch_add(1, AcqRel) < BUSY && self.keys[slot as usize].load(Acquire) == key {
            self.used(slot);
            return true;
        }
        refs.fetch_sub(1, AcqRel);
        false
    }

    fn release(&self, slot: u32) {
        if let Some(refs) = self.refs.get(slot as usize) {
            self.named[slot as usize].store(step(), Relaxed);
            self.used(slot);
            refs.fetch_sub(1, AcqRel);
        }
    }

    fn reclaim(&self, most: u32, rest: u32, long: u32) {
        let end = self.next.load(Acquire).min(SLOTS);
        if end <= 1 || rest == u32::MAX {
            return;
        }
        let aged = |slot: u32| step().saturating_sub(self.named[slot as usize].load(Relaxed));
        for _ in 0..most.min(end - 1) {
            let mut slot = self.cursor.fetch_add(1, Relaxed);
            if slot >= end {
                self.cursor.store(2, Relaxed);
                slot = 1;
            }
            let key = self.keys[slot as usize].load(Acquire);
            if key == 0
                || self.parked[slot as usize].load(Relaxed)
                || self.refs[slot as usize].load(Acquire) != 0
                || aged(slot) < rest
            {
                continue;
            }
            if !self.fenced(slot) {
                MORE[FENCED_RECLAIM].fetch_add(1, Relaxed);
                continue;
            }
            if aged(slot) < long {
                let grace = crate::descriptor::host::rest_grace();
                let hard = grace != 0 && aged(slot) >= rest.saturating_mul(grace);
                if self.host.rests(slot, hard) {
                    continue;
                }
                if let Some(view) = crate::descriptor::view_of(key as u32, (key >> 32) as u32) {
                    self.host.rest(slot, hard);
                    STATS[RESTED].fetch_add(1, Relaxed);
                    // (`rest` stored `quick = 0` before this load of `refs`;
                    // `told_at` adds to `refs` before it loads `quick`: one
                    // of the two sees the other's store, review E 1a.)
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                    if self.refs[slot as usize].load(Acquire) != 0 || aged(slot) < rest {
                        self.host.mirror(
                            slot,
                            self.handle(slot),
                            matches!(kind(&view), Kind::Buffer),
                        );
                    }
                    continue;
                }
            }
            // Freed keeping what it has until it is taken: a record copy the
            // GPU still reads finds it as before.
            if record_keep_freed() {
                let _map = self.shards[shard_of(key)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if aged(slot) < rest
                    || self.refs[slot as usize].load(Acquire) != 0
                    || self.keys[slot as usize].load(Acquire) != key
                {
                    continue;
                }
                drop(_map);
                self.park(slot);
                MORE[PARKED].fetch_add(1, Relaxed);
                STATS[FREED].fetch_add(1, Relaxed);
                continue;
            }
            {
                let mut map = self.shards[shard_of(key)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if aged(slot) < rest
                    || self.refs[slot as usize]
                        .compare_exchange(0, BUSY, AcqRel, Acquire)
                        .is_err()
                {
                    continue;
                }
                map.remove(&key);
                if let Some(p) = places() {
                    p.remove(key, slot);
                }
                self.keys[slot as usize].store(0, Release);
                unsafe { (self.handle(slot) as *mut [u32; 4]).write_volatile([0; 4]) };
            }
            self.host.mirror(slot, self.handle(slot), false);
            self.refs[slot as usize].store(0, Release);
            self.park(slot);
            STATS[FREED].fetch_add(1, Relaxed);
        }
    }

    fn long(&self, rest: u32) -> u32 {
        let crowded = self.next.load(Relaxed) > SLOTS / 2 && self.free_n.load(Relaxed) < SLOTS / 16;
        if crowded {
            rest.saturating_mul(LONG)
        } else {
            u32::MAX
        }
    }
}

/// Whether `lag` submissions have finished past `last` (low 32 bits of
/// submission numbers, `finished` the last finished): wrapping, a stamp
/// more than 2^31 submissions old is long done.
fn passed(last: u32, finished: u32, lag: u32) -> bool {
    finished.wrapping_sub(last) as i32 >= lag.min(i32::MAX as u32) as i32
}

fn typed(view: &View) -> bool {
    matches!(
        crate::descriptor::host::view_elements(view),
        Some((0, false, _))
    )
}

fn range(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Constant(address, size) => Some((*address, u64::from(*size))),
        View::Shader(r, None) | View::Unordered(r, _, None) => {
            let (data, len) = crate::resource::buffer_bytes(*r as crate::object::This)?;
            Some((data as u64, len))
        }
        _ => crate::descriptor::host::buffer_range(view),
    }
}

fn covered(start: u64, len: u64) -> bool {
    const PAGE: u64 = 1 << 16;
    let len = len.max(1);
    if len <= 64 * PAGE {
        return crate::um::covers(start, len);
    }
    let last = start + len - 1;
    (0..=(last - start) / (16 * PAGE)).all(|step| crate::um::covers(start + step * 16 * PAGE, 1))
        && crate::um::covers(last, 1)
}

enum Kind {
    Buffer,
    Structure,
    Texture,
    Other,
}

fn kind(view: &View) -> Kind {
    const STRUCTURE: u32 =
        windows::Win32::Graphics::Direct3D12::D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE
            .0 as u32;
    let object = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    match view {
        View::Constant(..) => Kind::Buffer,
        View::Placed(_, resource, _) if resource[0] == 1 => Kind::Buffer,
        View::Placed(..) => Kind::Texture,
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => Kind::Structure,
        View::Shader(r, _) | View::Unordered(r, _, _) if object(r) => Kind::Buffer,
        View::Shader(..) | View::Unordered(..) => Kind::Texture,
        View::Sampler(_) | View::ConsoleSampler(_) => Kind::Other,
    }
}

pub(crate) fn describe(view: &View, i: u32, generation: u32) -> u32 {
    match kind(view) {
        Kind::Buffer => {
            let mut word = BUFFER;
            if let Some((start, bytes)) = range(view)
                && start != 0
                && bytes != 0
            {
                crate::um::lazy::want(start as usize, bytes as usize);
                if !covered(start, bytes) {
                    word |= UNCOVERED;
                }
            }
            if typed(view) {
                word |= canon().slot(key_of(i, generation), view, true);
            }
            word
        }
        Kind::Structure => BUFFER,
        Kind::Texture => canon().slot(key_of(i, generation), view, false),
        Kind::Other => 0,
    }
}

pub(crate) fn viewed(words: &[u32; 4]) -> bool {
    words[0] == VIEW_TAG && (words[3] & BUFFER == 0 || words[3] & SLOT != 0)
}

fn made(c: &Canon, key: u64, words: &[u32; 4]) -> u32 {
    let buffer = words[3] & BUFFER != 0;
    match crate::descriptor::view_of(words[1], words[2]) {
        Some(view)
            if match kind(&view) {
                Kind::Texture => !buffer,
                Kind::Buffer => buffer && typed(&view),
                Kind::Structure | Kind::Other => false,
            } =>
        {
            c.slot(key, &view, buffer)
        }
        _ => 0,
    }
}

pub(crate) fn resolve(c: &Canon, words: &[u32; 4]) -> u32 {
    let key = key_of(words[1], words[2]);
    let named = words[3] & SLOT;
    if c.holds(named, key) {
        return named;
    }
    let found = places().map_or(0, |p| p.find(&c.keys, key));
    if found != 0 {
        return found;
    }
    STATS[STALE].fetch_add(1, Relaxed);
    made(c, key, words)
}

pub(crate) fn slot_at(handle: u64) -> Option<u32> {
    let c = canon();
    let words = read(handle);
    if !viewed(&words) {
        return None;
    }
    Some(resolve(c, &words)).filter(|&slot| slot != 0)
}

pub(crate) fn place(handle: u64) -> Option<(u64, u64)> {
    range(&crate::descriptor::view(handle)?)
}

pub(crate) fn reached(handle: u64) -> bool {
    place(handle).is_none_or(|(start, len)| start == 0 || len == 0 || covered(start, len))
}

pub(crate) fn told(heap: &Heap, index: u32, handle: u64) {
    if let Some(cell) = heap.named.get(index as usize) {
        told_at(canon(), cell, handle);
    }
}

fn told_at(c: &Canon, cell: &AtomicU32, handle: u64) {
    let words = read(handle);
    let viewed = viewed(&words);
    if !viewed && cell.load(Relaxed) == 0 {
        return;
    }
    let mut slot = 0;
    if viewed {
        let key = key_of(words[1], words[2]);
        slot = resolve(c, &words);
        if slot == cell.load(Relaxed) {
            c.touch(slot);
            // Named, but not made from its record, and not waiting for that
            // lawfully: made again (review E R4).
            if slot != 0 && c.host.quick_key(slot) != key {
                crate::descriptor::host::UNMADE_MORE[crate::descriptor::host::MORE_TOLD_STUCK]
                    .fetch_add(1, Relaxed);
                use crate::descriptor::host::{
                    TOLD_KINDS, TOLD_RETRY_LONGEST, TOLD_RETRY_NS, TOLD_RETRY_UNMADE,
                    TOLD_UNLAWFUL, TOLD_WAITS,
                };
                let why = c.host.slot_wait(
                    slot,
                    key,
                    c.handle(slot),
                    crate::descriptor::host::told_lawful(),
                );
                match why {
                    Ok(why) => TOLD_WAITS[why].fetch_add(1, Relaxed),
                    Err(kind) => {
                        TOLD_KINDS[0][kind].fetch_add(1, Relaxed);
                        TOLD_WAITS[TOLD_UNLAWFUL].fetch_add(1, Relaxed)
                    }
                };
                if told_retry() != 0
                    && let Err(kind) = why
                {
                    let left = RETRIES.load(Relaxed);
                    if left != 0
                        && RETRIES
                            .compare_exchange(left, left - 1, Relaxed, Relaxed)
                            .is_ok()
                    {
                        crate::descriptor::host::UNMADE_MORE
                            [crate::descriptor::host::MORE_TOLD_RETRIED]
                            .fetch_add(1, Relaxed);
                        let began = crate::clock::Instant::now();
                        c.host.mirror(slot, c.handle(slot), words[3] & BUFFER != 0);
                        let ns = began.elapsed().as_nanos() as u64;
                        TOLD_WAITS[TOLD_RETRY_NS].fetch_add(ns, Relaxed);
                        TOLD_WAITS[TOLD_RETRY_LONGEST].fetch_max(ns, Relaxed);
                        if c.host.quick_key(slot) != key {
                            TOLD_WAITS[TOLD_RETRY_UNMADE].fetch_add(1, Relaxed);
                            TOLD_KINDS[1][kind].fetch_add(1, Relaxed);
                        }
                        return;
                    }
                    MORE[RETRY_OVER].fetch_add(1, Relaxed);
                }
            }
            // Made null as stale while the title names it (before it was
            // named, or a clash that came with it): made again, once (the
            // make clears the mark). With the switch, a named slot is never
            // made null as stale, so two that clash cannot take turns.
            if slot != 0 && crate::descriptor::host::stale_keep_named() && c.host.stale_null(slot) {
                STATS[REMADE].fetch_add(1, Relaxed);
                crate::descriptor::host::STALE_SKIPS[2].fetch_add(1, Relaxed);
                c.host.mirror(slot, c.handle(slot), words[3] & BUFFER != 0);
            }
            return;
        }
        let mut tries = 0;
        while slot != 0 && !c.hold(slot, key) {
            tries += 1;
            slot = if tries < 4 { made(c, key, &words) } else { 0 };
        }
    }
    let old = cell.swap(slot, AcqRel);
    STATS[MOVED].fetch_add(1, Relaxed);
    if old != 0 {
        c.release(old);
    }
    if slot != 0 && c.host.quick_key(slot) != key_of(words[1], words[2]) {
        c.host.mirror(slot, c.handle(slot), words[3] & BUFFER != 0);
    }
    if slot != 0 && old != 0 && slot != old && words[3] & BUFFER == 0 && c.host.stand_in(slot, old)
    {
        STATS[STOOD].fetch_add(1, Relaxed);
    }
}

pub(crate) fn forgotten(i: u32, generation: u32) {
    let c = canon();
    let key = key_of(i, generation);
    let slot = c.shards[shard_of(key)]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    if let Some(slot) = slot {
        c.host.mirror(slot, c.handle(slot), false);
    }
}

pub(crate) fn round(required: bool) {
    let c = canon();
    RETRIES.store(told_retry(), Relaxed);
    let mut all = 0u64;
    let mut sweep = 0u32;
    crate::descriptor::title_view_heaps(|heap| {
        let (start, count) = (heap.start, heap.count());
        let mut runs = crate::port_descriptors::take(start).unwrap_or_default();
        if required && count != 0 {
            let first = heap.audited.load(Relaxed) % count;
            let len = AUDIT.min(count - first);
            heap.audited.store((first + len) % count, Relaxed);
            runs.push((first, len));
            sweep += count.div_ceil(AUDIT) + 1;
        }
        all += runs.iter().map(|&(_, n)| u64::from(n)).sum::<u64>();
        const A_JOB: usize = 64;
        let cells: &[AtomicU32] = &heap.named;
        crate::jobs::each_view(true, runs.len().div_ceil(A_JOB), &|n| {
            for &(first, len) in runs.chunks(A_JOB).nth(n).unwrap_or_default() {
                for index in first..(first + len).min(count) {
                    if let Some(cell) = cells.get(index as usize) {
                        told_at(c, cell, start + u64::from(index) * 32);
                    }
                }
            }
        });
    });
    STATS[TOLD].fetch_add(all, Relaxed);
    if required && sweep != 0 {
        let rest = 2 * sweep + 2;
        REST.store(rest, Relaxed);
        STEP.fetch_add(1, Relaxed);
        c.reclaim(AUDIT, rest, c.long(rest));
    }
}

struct Side {
    at: usize,
    next: AtomicUsize,
}

fn side() -> Option<&'static Side> {
    static SIDE_SPACE: OnceLock<Option<Side>> = OnceLock::new();
    SIDE_SPACE
        .get_or_init(|| {
            let at = crate::um::own(SIDE, false);
            match at {
                Some(at) => tracing::info!(at = format_args!("{at:#x}"), mb = SIDE >> 20, "records: memory of ours among the title's, for what it keeps outside the card's reach"),
                None => tracing::warn!("records: no memory of ours among the title's; what it keeps outside the card's reach reads nothing"),
            }
            at.map(|at| Side { at, next: AtomicUsize::new(0) })
        })
        .as_ref()
}

pub(crate) fn aside(bytes: usize) -> Option<usize> {
    let side = side()?;
    let bytes = bytes.next_multiple_of(32);
    if bytes > SIDE / 4 {
        return None;
    }
    loop {
        let at = side.next.load(Relaxed);
        let (from, to) = if at + bytes > SIDE {
            (0, bytes)
        } else {
            (at, at + bytes)
        };
        if side.next.compare_exchange(at, to, AcqRel, Relaxed).is_ok() {
            return Some(side.at + from);
        }
    }
}

pub(crate) fn copy_aside(list: &crate::host::HostList, from: u64, len: u64) -> Option<u64> {
    if len > MOST {
        if STATS[LEFT].fetch_add(1, Relaxed) < 16 {
            tracing::warn!(
                from = format_args!("{from:#x}"),
                len,
                "records: title memory outside the card's reach, too long to copy for a draw; it reads nothing"
            );
        }
        return None;
    }
    let len = len.max(4) as usize;
    let to = aside(len)?;
    STATS[COPIED].fetch_add(1, Relaxed);
    STATS[COPIED_BYTES].fetch_add(len as u64, Relaxed);
    list.defer_host(move || {
        let into = unsafe { std::slice::from_raw_parts_mut(to as *mut u8, len) };
        crate::host::read_there(from as *const u8, into);
    });
    Some(to as u64)
}

/// The records' part of the five-second line of slots that show nothing
/// of their record (`crate::descriptor::host::unmade_line`), since the last.
pub(crate) fn unmade_part() -> String {
    let d: [u64; 6] = std::array::from_fn(|i| MORE[i].swap(0, Relaxed));
    let (free, rest) = Some(READY.load(Acquire))
        .filter(|&at| at != 0)
        .map_or((0, 0), |at| {
            let c = unsafe { &*(at as *const Canon) };
            (c.free_n.load(Relaxed), REST.load(Relaxed))
        });
    format!(
        "records (record_keep_freed={} record_fence={} told_retry={} canon_oldest_first={}): freed keeping their record {}, taken so {}, named again before {}, {free} free now; taken while a submission since their last use may run {}, rests and frees put off so {}; told retries over the round's budget {}; rest age {rest} rounds",
        u8::from(record_keep_freed()),
        record_fence(),
        told_retry(),
        u8::from(canon_oldest_first()),
        d[0],
        d[1],
        d[2],
        d[3],
        d[4],
        d[5]
    )
}

pub(crate) fn line(frames: f64) {
    let s: Vec<f64> = STATS
        .iter()
        .map(|s| s.swap(0, Relaxed) as f64 / frames)
        .collect();
    let c = canon();
    let (held, free) = (
        c.next.load(Relaxed).min(SLOTS),
        c.free_n.load(Relaxed) as usize,
    );
    tracing::info!(
        "records per frame: {:.0} title slots told, {:.0} changed what they name, {:.1} named a view slot given away; {:.1} view slots made, {:.1} put to rest, {:.1} freed ({held} taken so far, {free} free again), {:.1} stood in for by what their slot showed; {:.0} tables looked at by draws, {:.0} of their views brought up to date ({:.0} not made yet, {:.0} written by the shader, {:.0} after the list changed, {:.0} first in the list); outside the card's reach: {:.0} copied for a draw ({:.1} KB), {:.0} left; {:.2} buffer views by number made on a copy apart from title memory; {:.0} tables' bases given outside the tables looked at; {:.1} views by number not made for want of their memory; {:.2} slots made null as stale while a title heap named them, made again (VICTORY_STALE_KEEP_NAMED)",
        s[TOLD],
        s[MOVED],
        s[STALE],
        s[MADE],
        s[RESTED],
        s[FREED],
        s[STOOD],
        s[SCANNED],
        s[SLOW],
        s[FRESH],
        s[WRITTEN],
        s[AGAIN],
        s[FIRST],
        s[COPIED],
        s[COPIED_BYTES] / 1024.0,
        s[LEFT],
        s[APART],
        s[UNPLANNED],
        s[UNMADE],
        s[REMADE]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot is fenced once `lag` submissions past its last use have
    /// finished, across the wrap of the 32-bit stamps.
    #[test]
    fn a_slot_is_fenced_once_its_last_use_is_done() {
        assert!(passed(100, 116, 16));
        assert!(!passed(100, 115, 16));
        assert!(!passed(100, 90, 16));
        assert!(passed(100, 100, 0));
        // Across the wrap.
        assert!(passed(u32::MAX - 4, 12, 16));
        assert!(!passed(u32::MAX - 4, 10, 16));
        // A stamp from far ahead (a newest submission not begun yet) is not
        // done.
        assert!(!passed(200, 100, 1));
    }

    /// Freed slots are taken oldest first with `canon_oldest_first`, newest
    /// first without; entries left over (a slot named again since, or one
    /// parked again with an older entry still on the list) are skipped or
    /// taken on the slot's flag alike, so no slot is handed out twice and
    /// none that is in use again.
    #[test]
    fn freed_slots_are_taken_in_the_order_asked_and_left_overs_skipped() {
        use std::sync::atomic::AtomicBool;
        let parked: Vec<AtomicBool> = (0..8).map(|_| AtomicBool::new(false)).collect();
        let park = |free: &Mutex<std::collections::VecDeque<u32>>, slot: u32| {
            if !parked[slot as usize].swap(true, AcqRel) {
                free.lock().unwrap().push_back(slot);
            }
        };
        let revive = |slot: u32| parked[slot as usize].store(false, Release);
        for oldest in [true, false] {
            let free = Mutex::new(std::collections::VecDeque::new());
            for slot in [3, 5, 1, 6] {
                park(&free, slot);
            }
            // Slot 5 named again (revived), and parked again later: two
            // entries, one left over.
            revive(5);
            park(&free, 5);
            // Slot 6 named again and still in use: its entry is left over.
            revive(6);
            let mut taken = Vec::new();
            while let Some(slot) = pop_parked(&free, &parked, oldest) {
                taken.push(slot);
            }
            if oldest {
                // 5's older entry is taken on its flag; its newer one is then
                // left over.
                assert_eq!(taken, [3, 5, 1]);
            } else {
                assert_eq!(taken, [5, 1, 3]);
            }
            assert!(free.lock().unwrap().is_empty());
            assert!(parked.iter().all(|p| !p.load(Acquire)));
        }
        let mut q = std::collections::VecDeque::from([7, 8, 9]);
        assert_eq!(next_free(&mut q, true), Some(7));
        assert_eq!(next_free(&mut q, false), Some(9));
        assert_eq!(next_free(&mut q, true), Some(8));
        assert_eq!(next_free(&mut q, false), None);
    }

    /// The switches are on (or at their defaults) unless set.
    #[test]
    fn record_switches_default_on() {
        if std::env::var_os("VICTORY_RECORD_KEEP_FREED").is_none() {
            assert!(record_keep_freed());
        }
        if std::env::var_os("VICTORY_RECORD_FENCE").is_none() {
            assert_eq!(record_fence(), 16);
        }
        if std::env::var_os("VICTORY_TOLD_RETRY").is_none() {
            assert_eq!(told_retry(), 2048);
        }
        if std::env::var_os("VICTORY_CANON_OLDEST_FIRST").is_none() {
            assert!(canon_oldest_first());
        }
    }
}
