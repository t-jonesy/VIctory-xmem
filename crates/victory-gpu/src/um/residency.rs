use super::*;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(200);
const COLD: u8 = 150;
const NEVER: u64 = 600;
const BUSY: usize = 512;
const WHOLE: usize = 64 << 20;
const READ: usize = 4096;
const PROBATION: u8 = 10;
const WARM: u8 = 2;
const RESERVE: u64 = 768 << 20;
const LOW: u64 = 384 << 20;
const RUN: usize = 16;
/// Default of [`wave`]: a pass every second tick (400 ms). Every fifth
/// (one a second) left hot pages waiting up to a second for their move.
const WAVE: u64 = 2;
/// Default of [`most`]: 512 pages (32 MiB) a pass, some 80 MiB/s with
/// [`WAVE`]. 128 pages a pass, one pass a second, moved 8 MiB/s against the
/// 4 GB of the card the title may hold: minutes to follow a scene cut.
const MOST: usize = 512;
/// Pages that go down in a wave for a touch of the title's or a read of ours
/// ([`read_through`]): a wave holds `lazy::moving` while its pages move (36
/// to 150 us each in run play-1201), and the title's first touches of its
/// pages wait for it.
const DOWN_MOST: usize = 512;

/// Ticks between passes that move pages: `VICTORY_PAGE_PASS_MS` (rounded to
/// whole ticks, 200 ms to 5 s), else [`WAVE`].
fn wave() -> u64 {
    if let Some(ms) = crate::live::PAGE_PASS_MS.get() {
        return (ms.max(0) as u64 / TICK.as_millis() as u64).clamp(1, 25);
    }
    static ON: OnceLock<u64> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PAGE_PASS_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(WAVE, |ms| (ms / TICK.as_millis() as u64).clamp(1, 25))
    })
}

/// Pages a pass moves at most, up and down for room together:
/// `VICTORY_PAGE_MOVE_MB` (1 to 1024 MiB), else [`MOST`]. A pass's moves
/// reach the card at the kick that ends it, so more of them make that kick
/// take longer.
fn most() -> usize {
    if let Some(mb) = crate::live::PAGE_MOVE_MB.get() {
        return ((mb.clamp(1, 1024) as u64) << 20) as usize / K64;
    }
    static ON: OnceLock<usize> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PAGE_MOVE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(MOST, |mb| ((mb.clamp(1, 1024) << 20) / K64 as u64) as usize)
    })
}
const RETIRES: usize = 48;
const VIEWS: usize = 4;
const MOST_POOLS: usize = 255;

const ON_CARD: u8 = 1;
const RETIRED: u8 = 2;
const CROWDED: u8 = 4;
const TOUCHED: u8 = 8;
const STRIKES: u8 = 0xf0;
/// Strikes after which a page stays in the PC's memory: the processor (the
/// title, or our reads of it) took it down this many times, each time after
/// its probation. Its probation doubled each time but stopped at 51 s, and
/// such pages went up and down for as long as the game ran: session
/// play-1202-2047 took 39,412 down for a touch (11,327 within two seconds of
/// going up) and read 2.2 GB of title memory on the card at about 100 MB/s, in
/// 5 s windows of 20-30 ms a frame.
const SETTLED: u8 = 4;

const UP: usize = 0;
const DOWN_COLD: usize = 1;
const DOWN_ROOM: usize = 2;
const DOWN_TOUCHED: usize = 3;
const RETIRINGS: usize = 4;
const STRUCK: usize = 5;
const MOVE_MICROS: usize = 6;
const WAITING: usize = 7;
const HEATED: usize = 8;
const NOT_PLACED: usize = 9;
const HELD_BACK: usize = 10;
const FREE_MB: usize = 11;
const UP_SEEN: usize = 12;
const QUICK_RETURN: usize = 13;
const PASS_MICROS: usize = 14;
/// [`Hold`]: page-passes a page that would have gone up was held back.
const HOLDS: usize = 15;
/// [`Hold`]: pages held back, once each time they became a candidate.
const HELD_PAGES: usize = 16;
/// [`Hold`]: held pages the processor touched before their hold ran out,
/// each a promotion and a pull-back that did not happen.
const AVOIDED: usize = 17;
/// [`Hold`]: held pages that went up once their hold ran out.
const RELEASED: usize = 18;
const QUICK_MS: u64 = 2_000;

/// Anti-churn hold, `VICTORY_PAGE_HOLD=1` (off unless asked; live: `page_hold`).
///
/// Without it a page goes up the pass it qualifies, and the processor brings
/// most of them back: run play-best1204b moved 273,333 pages up and 232,291
/// back down for a touch (56,439 within two seconds), almost all in the
/// general heap (pool 15: 5.5 GB of its 6.2 GB struck at least once). Each
/// round trip is two moves, and the passes that carry them hold the VM's
/// root lock, so the title's CS ioctls stall: 64% of the worst 1% of frames
/// of the 1204 RT-off drive carried 16 moves or more, none of them for lack
/// of room (`local/scratch/rtoff-team/trace.md`, Q4 #1).
///
/// With it a page that qualifies must stay a candidate on so many passes in
/// a row ([`Hold::passes_for`]), each with all of its title addresses
/// unmapped from the processor, so that any touch faults, is seen
/// ([`touched`]) and starts the count again:
/// - at least `VICTORY_PAGE_HOLD_PASSES` passes (default [`HOLD_PASSES`]),
///   for every page;
/// - a page the processor brought down `s` times (its strikes) at least
///   `VICTORY_PAGE_HOLD_MS << s` (default [`HOLD_MS`]: 4, 8, 16 s ...), up to
///   `VICTORY_PAGE_HOLD_MAX_MS` (default [`HOLD_MAX_MS`]);
/// - a page never struck, in a pool most of whose promotions came back for a
///   touch ([`churning`]), at least `VICTORY_PAGE_HOLD_MS`.
///
/// So a page the title rewrites more often than its hold stays in the PC's
/// memory, and each bounce doubles the hold. The state is one byte a page
/// (`Paged::streak`) and two counters a pool, all atomics written by the
/// residency thread and reset by the touch path; nothing is allocated or
/// locked per event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hold {
    base_ms: u64,
    max_ms: u64,
    passes: u8,
}

const HOLD_MS: u64 = 2_000;
const HOLD_MAX_MS: u64 = 64_000;
const HOLD_PASSES: u8 = 3;
/// [`churning`]: promotions a pool must have had before its ratio counts.
const CHURN_FLOOR: u64 = 256;
/// [`churning`]: past so many promotions a pool's two counts are halved, so
/// the ratio follows the last few thousand.
const CHURN_HALVE: u64 = 1 << 13;

impl Hold {
    /// Passes in a row a candidate with `strikes`, in a pool `churning` or
    /// not, waits untouched before it goes up, with a pass every `pass_ms`.
    fn passes_for(&self, strikes: u8, churning: bool, pass_ms: u64) -> u8 {
        let ms = if strikes == 0 && !churning {
            0
        } else {
            self.base_ms
                .saturating_mul(1 << strikes.min(20))
                .min(self.max_ms)
        };
        ms.div_ceil(pass_ms.max(1))
            .max(u64::from(self.passes))
            .min(u64::from(u8::MAX)) as u8
    }
}

/// Whether a pool with `ups` promotions saw `backs` of them come back for a
/// touch of the processor's: half or more, past [`CHURN_FLOOR`].
fn churning(ups: u64, backs: u64) -> bool {
    ups >= CHURN_FLOOR && backs.saturating_mul(2) >= ups
}

/// [`Hold`]'s settings, `None` while it is off.
fn hold() -> Option<Hold> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !crate::live::PAGE_HOLD.on(|| *ON.get_or_init(|| crate::switch::on("VICTORY_PAGE_HOLD"))) {
        return None;
    }
    static SET: OnceLock<Hold> = OnceLock::new();
    let set = *SET.get_or_init(|| {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        Hold {
            base_ms: var("VICTORY_PAGE_HOLD_MS").map_or(HOLD_MS, |ms| ms.min(600_000)),
            max_ms: var("VICTORY_PAGE_HOLD_MAX_MS").map_or(HOLD_MAX_MS, |ms| ms.min(600_000)),
            passes: var("VICTORY_PAGE_HOLD_PASSES").map_or(HOLD_PASSES, |n| n.clamp(1, 255) as u8),
        }
    });
    Some(Hold {
        base_ms: crate::live::PAGE_HOLD_MS
            .get()
            .map_or(set.base_ms, |ms| ms.clamp(0, 600_000) as u64),
        passes: crate::live::PAGE_HOLD_PASSES
            .get()
            .map_or(set.passes, |n| n.clamp(1, 255) as u8),
        ..set
    })
}

/// [`Hold`], at a pass, for a page that would go up: one more pass in its
/// streak; whether it still falls short of `need` and stays down.
fn held(paged: &Paged, index: usize, need: u8) -> bool {
    let was = paged.streak[index].load(Ordering::Acquire);
    let streak = was.saturating_add(1);
    // A touch that reset the streak meanwhile wins.
    let streak = match paged.streak[index].compare_exchange(
        was,
        streak,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => streak,
        Err(now) => now,
    };
    if streak >= need {
        return false;
    }
    count(HOLDS, 1);
    if paged.note[index].load(Ordering::Relaxed) & HELD == 0 {
        paged.note[index].fetch_or(HELD, Ordering::Relaxed);
        count(HELD_PAGES, 1);
    }
    true
}

/// [`Hold`]: the processor touched a page (or a touch brought it down):
/// its streak starts again, and a page the hold kept down counts as a
/// ping-pong avoided.
fn hold_touched(paged: &Paged, index: usize) {
    if paged.streak[index].load(Ordering::Relaxed) != 0 {
        paged.streak[index].store(0, Ordering::Release);
    }
    if paged.note[index].load(Ordering::Relaxed) & HELD != 0
        && paged.note[index].fetch_and(!HELD, Ordering::AcqRel) & HELD != 0
    {
        count(AVOIDED, 1);
    }
}

static PRESENT_US: AtomicU64 = AtomicU64::new(0);

// What follows down to `Bucket` is for the log alone (`Paged::note`): nothing
// that moves pages reads it.
/// The bits of a page's note that say how it came to the card.
const ORIGIN: u8 = 3;
/// The pool was opened on the card with the page in it.
const OPENED: u8 = 0;
/// It went up never touched by the processor at the title's address.
const UNTOUCHED: u8 = 1;
/// It went up after the processor's mapping was taken away and watched.
const WATCHED: u8 = 2;
/// It went back up in a pool the title maps write-combined.
const COMBINED: u8 = 3;
/// Something marked the page as read by the card ([`heat`]) since it came
/// to the card.
const HEATED_UP: u8 = 4;
/// [`Hold`] kept the page down since it last became a candidate.
const HELD: u8 = 8;

/// Pages that came to the card, by origin (`OPENED` to `COMBINED`).
static UP_FROM: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Of them, those a touch of the processor's brought back down.
static BACK_FROM: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Pages marked as read by the card in the last tick, and the ticks so far
/// (their sum is `COUNTS[HEATED]`).
static LAST_HEATED: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);

/// How a page that goes up now came to: `flags` are its flags before the
/// move, `combined` whether the title maps its pool write-combined.
fn origin_of(combined: bool, flags: u8) -> u8 {
    if combined {
        COMBINED
    } else if flags & RETIRED != 0 {
        WATCHED
    } else {
        UNTOUCHED
    }
}

/// What is known of the card's reads of a page on the card.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bucket {
    /// Marked as read by the card since it came to the card.
    Heated = 0,
    /// Never marked, but the card was pointed at one of its addresses
    /// (`lazy::want`), or it is shown at more addresses than are kept
    /// (`CROWDED`) and so may have been.
    Pointed = 1,
    /// Shown at a title address, never marked and never pointed at.
    Neither = 2,
    /// Shown at no title address.
    Nowhere = 3,
}

/// The bucket of a page with `flags` and `note`; `mapped`: it is shown at a
/// title address, `wanted`: the card was pointed at one of them. `None` for
/// a page in the PC's memory.
fn bucket(flags: u8, note: u8, mapped: bool, wanted: bool) -> Option<Bucket> {
    if flags & ON_CARD == 0 {
        None
    } else if note & HEATED_UP != 0 {
        Some(Bucket::Heated)
    } else if wanted || flags & CROWDED != 0 {
        Some(Bucket::Pointed)
    } else if mapped {
        Some(Bucket::Neither)
    } else {
        Some(Bucket::Nowhere)
    }
}

fn bucket_of(paged: &Paged, index: usize) -> Option<Bucket> {
    let (mut mapped, mut wanted) = (false, false);
    for view in paged.views_of(index) {
        mapped = true;
        wanted |= lazy::wanted_at(view);
    }
    bucket(
        paged.flags[index].load(Ordering::Relaxed),
        paged.note[index].load(Ordering::Relaxed),
        mapped,
        wanted,
    )
}

pub(crate) fn adaptive() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::live::PAGE_ADAPTIVE.on(|| *ON.get_or_init(|| crate::switch::on("VICTORY_PAGE_ADAPTIVE")))
}

pub(crate) fn present_interval(interval: Duration) {
    let us = interval.as_micros() as u64;
    // Long gaps also include paused or occluded windows.
    if us < 250_000 {
        PRESENT_US.fetch_max(us, Ordering::Relaxed);
    }
}

fn next_budget(pages: usize, maximum: usize, move_us: u64, interval_us: u64) -> usize {
    let minimum = RUN.min(maximum);
    if move_us > 2_000 || move_us > 500 && interval_us > 50_000 {
        (pages / 2).max(minimum)
    } else if move_us < 1_000 && (1..=40_000).contains(&interval_us) {
        (pages + (pages / 8).max(1)).min(maximum)
    } else {
        pages
    }
}

struct Paged {
    window: usize,
    bytes: u64,
    opened: u64,
    combined: AtomicBool,
    age: Box<[AtomicU8]>,
    hits: Box<[AtomicU8]>,
    flags: Box<[AtomicU8]>,
    quiet: Box<[AtomicU8]>,
    promoted: Box<[AtomicU64]>,
    views: Box<[AtomicU32]>,
    /// For the log alone: `ORIGIN`, `HEATED_UP` and `HELD`.
    note: Box<[AtomicU8]>,
    /// [`Hold`]: passes in a row the page was a candidate, untouched.
    streak: Box<[AtomicU8]>,
    /// [`Hold`]: pages of the pool that went up, and of them those a touch
    /// brought back ([`churning`]); halved past [`CHURN_HALVE`].
    ups: AtomicU64,
    backs: AtomicU64,
}

impl Paged {
    fn new(window: usize, bytes: u64, card: bool, combined: bool) -> Paged {
        let pages = bytes.div_ceil(K64 as u64) as usize;
        let bytes_of = |n: usize| {
            (0..n)
                .map(|_| AtomicU8::new(0))
                .collect::<Box<[AtomicU8]>>()
        };
        Paged {
            window,
            bytes,
            opened: BUSY_TICKS.load(Ordering::Relaxed),
            combined: AtomicBool::new(combined),
            age: (0..pages).map(|_| AtomicU8::new(u8::MAX)).collect(),
            hits: bytes_of(pages),
            flags: (0..pages)
                .map(|_| AtomicU8::new(if card { ON_CARD } else { 0 }))
                .collect(),
            quiet: bytes_of(pages),
            promoted: (0..pages).map(|_| AtomicU64::new(0)).collect(),
            views: (0..pages * VIEWS).map(|_| AtomicU32::new(0)).collect(),
            note: bytes_of(pages),
            streak: bytes_of(pages),
            ups: AtomicU64::new(0),
            backs: AtomicU64::new(0),
        }
    }

    fn pages(&self) -> usize {
        self.flags.len()
    }

    fn page_bytes(&self, index: usize) -> u64 {
        (self.bytes - (index * K64) as u64).min(K64 as u64)
    }

    fn views_of(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        self.views[index * VIEWS..(index + 1) * VIEWS]
            .iter()
            .map(|v| v.load(Ordering::Acquire) as usize)
            .filter(|&v| v != 0)
            .map(|v| v << 16)
    }
}

static POOLS: RwLock<Vec<Option<Arc<Paged>>>> = RwLock::new(Vec::new());
static HEAT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static FORWARD: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];
static COUNTS: [AtomicU64; 19] = [const { AtomicU64::new(0) }; 19];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static SAMPLING: AtomicBool = AtomicBool::new(false);
static SEEN: [AtomicU64; 1 << 13] = [const { AtomicU64::new(0) }; 1 << 13];
static ROUND: AtomicU64 = AtomicU64::new(0);
static BUSY_TICKS: AtomicU64 = AtomicU64::new(0);

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Ordering::Relaxed);
}

fn pool(id: usize) -> Option<Arc<Paged>> {
    POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
        .flatten()
}

fn forward(page: usize) -> Option<(usize, usize)> {
    match FORWARD.get(page)?.load(Ordering::Acquire) {
        0 => None,
        word => Some(((word >> 24) as usize - 1, (word & 0xff_ffff) as usize)),
    }
}

pub(super) fn takes(id: usize, bytes: u64) -> bool {
    id < MOST_POOLS && bytes.div_ceil(K64 as u64) <= 0xff_ffff
}

pub(super) fn opened(id: usize, window: usize, bytes: u64, card: bool, combined: bool) {
    let pages = bytes.div_ceil(K64 as u64) as usize;
    let paged = Arc::new(Paged::new(window, bytes, card, combined));
    if card {
        UP_FROM[OPENED as usize].fetch_add(pages as u64, Ordering::Relaxed);
    }
    let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
    if pools.len() <= id {
        pools.resize(id + 1, None);
    }
    pools[id] = Some(paged);
    drop(pools);
    if !ACTIVE.swap(true, Ordering::AcqRel) {
        let spawned = std::thread::Builder::new()
            .name("page residency".into())
            .spawn(govern);
        if spawned.is_err() {
            ACTIVE.store(false, Ordering::Release);
        }
    }
}

pub(super) fn closed(id: usize) -> Option<u64> {
    let paged = POOLS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(id)
        .and_then(Option::take)?;
    Some(
        (0..paged.pages())
            .filter(|&index| paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0)
            .map(|index| paged.page_bytes(index))
            .sum(),
    )
}

pub(super) fn combined(id: usize) {
    if let Some(paged) = pool(id) {
        paged.combined.store(true, Ordering::Release);
    }
}

pub(super) fn shown(id: usize, offset: u64, len: usize, at: usize) {
    let Some(paged) = pool(id) else {
        return;
    };
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if index >= paged.pages() || page >= PAGES {
            break;
        }
        FORWARD[page].store(((id as u32 + 1) << 24) | index as u32, Ordering::Release);
        let slots = &paged.views[index * VIEWS..(index + 1) * VIEWS];
        let placed = slots.iter().any(|slot| {
            let held = slot.load(Ordering::Acquire);
            held == page as u32
                || (held == 0
                    && slot
                        .compare_exchange(0, page as u32, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok())
        });
        if !placed {
            paged.flags[index].fetch_or(CROWDED, Ordering::AcqRel);
        }
        if paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0 {
            mark_vram(page << 16, K64, true);
        }
    }
}

pub(super) fn hidden(id: usize, offset: u64, len: usize, at: usize) {
    let paged = pool(id);
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if page >= PAGES {
            break;
        }
        let word = ((id as u32 + 1) << 24) | index as u32;
        let _ = FORWARD[page].compare_exchange(word, 0, Ordering::AcqRel, Ordering::Acquire);
        let Some(paged) = paged.as_ref().filter(|p| index < p.pages()) else {
            continue;
        };
        for slot in &paged.views[index * VIEWS..(index + 1) * VIEWS] {
            let _ = slot.compare_exchange(page as u32, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }
    mark_vram(at, len, false);
}

pub(crate) fn heat(at: usize, len: usize) {
    if len == 0 || len >= WHOLE || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if HEAT[word].load(Ordering::Relaxed) & mask != mask {
            HEAT[word].fetch_or(mask, Ordering::Relaxed);
        }
    }
}

pub fn window_on_card(at: usize, len: usize) -> bool {
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    pools
        .iter()
        .flatten()
        .find(|p| at >= p.window && at - p.window < p.bytes as usize)
        .is_some_and(|p| {
            let first = (at - p.window) / K64;
            let last = ((at - p.window + len.max(1) - 1) / K64).min(p.pages() - 1);
            (first..=last).any(|index| p.flags[index].load(Ordering::Relaxed) & ON_CARD != 0)
        })
}

pub(crate) fn sampling() -> bool {
    SAMPLING.load(Ordering::Relaxed)
}

pub(crate) fn fresh(key: u64) -> bool {
    let hash = (key ^ ROUND.load(Ordering::Relaxed)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (word, bit) = (
        (hash >> 40) as usize & (SEEN.len() - 1),
        1u64 << (hash >> 58),
    );
    SEEN[word].load(Ordering::Relaxed) & bit == 0
        && SEEN[word].fetch_or(bit, Ordering::Relaxed) & bit == 0
}

fn placed(paged: &Paged, index: usize, card: bool) {
    let was = if card {
        paged.flags[index].fetch_or(ON_CARD, Ordering::AcqRel)
    } else {
        paged.flags[index].fetch_and(!ON_CARD, Ordering::AcqRel)
    };
    if (was & ON_CARD != 0) == card {
        return;
    }
    let bytes = paged.page_bytes(index);
    if card {
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
        STATS[1].fetch_add(bytes, Ordering::Relaxed);
        STATS[0].fetch_sub(bytes, Ordering::Relaxed);
    } else {
        LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
        STATS[0].fetch_add(bytes, Ordering::Relaxed);
        STATS[1].fetch_sub(bytes, Ordering::Relaxed);
    }
    for view in paged.views_of(index) {
        mark_vram(view, K64, card);
    }
}

fn kick() {
    if let Some(um) = get() {
        let started = Instant::now();
        um.place(0, 0, 0, false, false);
        count(MOVE_MICROS, started.elapsed().as_micros() as u64);
    }
}

fn place(paged: &Paged, first: usize, n: usize, card: bool, later: bool) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let len = (n * K64).min((paged.bytes - (first * K64) as u64) as usize);
    let started = Instant::now();
    let moved = um.place(paged.window, (first * K64) as u64, len, card, later);
    count(MOVE_MICROS, started.elapsed().as_micros() as u64);
    if !moved {
        count(NOT_PLACED, n as u64);
        return false;
    }
    for index in first..first + n {
        placed(paged, index, card);
    }
    true
}

pub(super) fn touched(at: usize) {
    let Some((id, index)) = forward(at >> 16) else {
        return;
    };
    let Some(paged) = pool(id).filter(|p| index < p.pages()) else {
        return;
    };
    if paged.combined.load(Ordering::Relaxed) {
        return;
    }
    hold_touched(&paged, index);
    let flags = paged.flags[index].load(Ordering::Acquire);
    if flags & (ON_CARD | RETIRED) == 0 {
        return;
    }
    if flags & ON_CARD != 0 {
        paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel);
        return;
    }
    strike(&paged, index);
}

/// Our own reads of title memory (texture refreshes, copies of buffers, by
/// title address): each page of the card's that they read goes down at the
/// next wave, and stays down a while ([`strike`]), as a page the title
/// touched does. The processor reads the card's memory at about 100 MB/s at
/// best, the PC's at over 10 GB/s (`crate::safecopy::calibrate`): run
/// play-1201 read 13.4 GB of title memory on the card in eight minutes, and
/// its frames whose texture refreshes read 50-140 MB took one to three
/// seconds.
/// Pools the title maps write-combined too: the title does not read them,
/// we do.
pub(crate) fn read_through(at: usize, len: usize) {
    if len < READ || !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let mut held: Option<(usize, Arc<Paged>)> = None;
    for page in at >> 16..end.div_ceil(K64) {
        let Some((id, index)) = forward(page) else {
            continue;
        };
        if held.as_ref().is_none_or(|(of, _)| *of != id) {
            held = pool(id).map(|paged| (id, paged));
        }
        let Some((_, paged)) = held.as_ref().filter(|(_, p)| index < p.pages()) else {
            continue;
        };
        if paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | TOUCHED) == ON_CARD {
            paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel);
        }
    }
}

pub(crate) fn watched(at: usize) -> bool {
    forward(at >> 16).is_some_and(|(id, index)| {
        pool(id).is_some_and(|paged| {
            index < paged.pages()
                && !paged.combined.load(Ordering::Relaxed)
                && paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | RETIRED) != 0
        })
    })
}

fn strike(paged: &Paged, index: usize) {
    let flags = paged.flags[index].load(Ordering::Acquire);
    let strikes = ((flags & STRIKES) >> 4).saturating_add(1).min(15);
    paged.flags[index].store(
        (flags & !(RETIRED | TOUCHED | STRIKES)) | strikes << 4,
        Ordering::Release,
    );
    paged.quiet[index].store(
        (u32::from(PROBATION) << strikes.min(5)).min(255) as u8,
        Ordering::Release,
    );
    hold_touched(paged, index);
    count(STRUCK, 1);
}

struct Move {
    id: usize,
    index: usize,
    weight: u8,
}

fn runs(mut moves: Vec<Move>, most: usize) -> Vec<(usize, usize, usize)> {
    if most == 0 {
        return Vec::new();
    }
    if moves.len() > most {
        moves.sort_unstable_by(|a, b| b.weight.cmp(&a.weight));
        moves.truncate(most);
    }
    moves.sort_unstable_by_key(|m| (m.id, m.index));
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for m in moves {
        match runs.last_mut() {
            Some((id, first, n)) if *id == m.id && *first + *n == m.index && *n < RUN => *n += 1,
            _ => runs.push((m.id, m.index, 1)),
        }
    }
    runs
}

fn govern() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut ticks = 0u64;
    let mut budget = most();
    loop {
        std::thread::sleep(TICK);
        ticks += 1;
        tick(ticks, &mut budget);
    }
}

fn tick(ticks: u64, budget: &mut usize) {
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let active = || {
        pools
            .iter()
            .enumerate()
            .filter_map(|(id, p)| Some((id, p.as_ref()?)))
    };
    SAMPLING.store(ticks.is_multiple_of(2), Ordering::Relaxed);
    if ticks.is_multiple_of(2) {
        ROUND.fetch_add(0x632b_e59b_d9b4_e019, Ordering::Relaxed);
        for word in &SEEN {
            word.store(0, Ordering::Relaxed);
        }
    }
    let by_id = |id: usize| pools.get(id).and_then(Option::as_ref);
    let mut warm: Vec<(&Arc<Paged>, usize)> = Vec::new();
    for (w, word) in HEAT.iter().enumerate() {
        if word.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let mut bits = word.swap(0, Ordering::Relaxed);
        while bits != 0 {
            let page = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let Some((id, index)) = forward(page) else {
                continue;
            };
            if let Some(paged) = by_id(id).filter(|p| index < p.pages()) {
                warm.push((paged, index));
            }
        }
    }
    let heated = warm.len() as u64;
    let busy = warm.len() >= BUSY;
    if busy {
        let busy_ticks = BUSY_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        for (_, paged) in active() {
            for age in paged.age.iter() {
                let a = age.load(Ordering::Relaxed);
                if a < u8::MAX - 1 {
                    age.store(a + 1, Ordering::Relaxed);
                }
            }
            if busy_ticks.is_multiple_of(32) {
                for hits in paged.hits.iter() {
                    let h = hits.load(Ordering::Relaxed);
                    if h != 0 {
                        hits.store(h / 2, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    for (paged, index) in warm {
        paged.age[index].store(0, Ordering::Relaxed);
        let h = paged.hits[index].load(Ordering::Relaxed);
        paged.hits[index].store(h.saturating_add(1), Ordering::Relaxed);
        if paged.note[index].load(Ordering::Relaxed) & HEATED_UP == 0 {
            paged.note[index].fetch_or(HEATED_UP, Ordering::Relaxed);
        }
    }
    count(HEATED, heated);
    LAST_HEATED.store(heated, Ordering::Relaxed);
    TICKS.fetch_add(1, Ordering::Relaxed);
    let Some(um) = get() else {
        return;
    };
    let Some((_, room)) = um.vram else {
        return;
    };
    let room = crate::live::ROOM_MB
        .get()
        .map_or(room, |mb| (mb.clamp(0, 12288) as u64) << 20);
    let warm_hits = crate::live::WARM
        .get()
        .map_or(WARM, |v| v.clamp(1, 200) as u8);
    let Some((total, used)) = um.usage() else {
        return;
    };
    let free = total.saturating_sub(used);
    COUNTS[FREE_MB].store(free >> 20, Ordering::Relaxed);
    let live = LIVE_VRAM.load(Ordering::Relaxed);
    let (mut up, mut cold, mut on_card): (Vec<Move>, Vec<Move>, Vec<Move>) = Default::default();
    let mut reached: Vec<Move> = Vec::new();
    // Below the heat: pages the card has asked for by address (`lazy::want`,
    // descriptors, records, mirrors, ranges of 64 MiB and more that `heat`
    // leaves out) and the CPU never touched; they go up after the warm ones.
    let mut seen: Vec<Move> = Vec::new();
    let pressed = free < LOW || live > room;
    let pass = ticks.is_multiple_of(wave());
    let want_seen = pass && !pressed && moves() && seen_moves();
    let holding = hold();
    let hold = holding.filter(|_| pass);
    let pass_every_ms = wave() * TICK.as_millis() as u64;
    let mut retires = RETIRES;
    for (id, paged) in active() {
        let combined = paged.combined.load(Ordering::Relaxed);
        let ups = paged.ups.load(Ordering::Relaxed);
        if ups > CHURN_HALVE {
            paged.ups.store(ups / 2, Ordering::Relaxed);
            paged
                .backs
                .store(paged.backs.load(Ordering::Relaxed) / 2, Ordering::Relaxed);
        }
        let churning = churning(
            paged.ups.load(Ordering::Relaxed),
            paged.backs.load(Ordering::Relaxed),
        );
        let settled = BUSY_TICKS
            .load(Ordering::Relaxed)
            .saturating_sub(paged.opened)
            >= NEVER;
        for index in 0..paged.pages() {
            let flags = paged.flags[index].load(Ordering::Relaxed);
            let age = paged.age[index].load(Ordering::Relaxed);
            if flags & ON_CARD != 0 {
                if !pass {
                    continue;
                }
                let m = Move {
                    id,
                    index,
                    weight: age,
                };
                // (In a write-combined pool only our reads say TOUCHED.)
                if flags & TOUCHED != 0 || (!combined && touched_by_processor(paged, index)) {
                    reached.push(m);
                } else if age >= COLD && age != u8::MAX || age == u8::MAX && settled {
                    cold.push(m);
                } else if pressed {
                    on_card.push(m);
                }
                continue;
            }
            let hits = paged.hits[index].load(Ordering::Relaxed);
            if age > 1 || hits < warm_hits {
                if flags & RETIRED != 0 && age >= COLD {
                    paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                }
                // Gone cold first: had it gone up, it would have come down cold.
                if holding.is_some()
                    && age >= COLD
                    && paged.note[index].load(Ordering::Relaxed) & HELD != 0
                {
                    paged.note[index].fetch_and(!HELD, Ordering::Relaxed);
                }
                if want_seen
                    && !combined
                    && seen.len() < *budget
                    && flags & (CROWDED | RETIRED | STRIKES) == 0
                    && paged.quiet[index].load(Ordering::Relaxed) == 0
                    && seen_untouched(paged, index)
                {
                    seen.push(Move {
                        id,
                        index,
                        weight: 0,
                    });
                }
                continue;
            }
            if !combined {
                if flags & CROWDED != 0 || paged.views_of(index).next().is_none() {
                    continue;
                }
                let quiet = paged.quiet[index].load(Ordering::Relaxed);
                let real = touched_by_processor(paged, index);
                if flags & RETIRED != 0 && real {
                    strike(paged, index);
                    continue;
                }
                if (flags & STRIKES) >> 4 >= SETTLED {
                    continue;
                }
                if quiet != 0 {
                    paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                    continue;
                }
                if real {
                    if retires != 0 && flags & STRIKES != STRIKES && moves() {
                        retires -= 1;
                        let views: Vec<usize> = paged.views_of(index).collect();
                        if views.iter().all(|&view| {
                            lazy::state(view) != lazy::Kind::Real || crate::watch::retire(view)
                        }) {
                            paged.flags[index].fetch_or(RETIRED, Ordering::AcqRel);
                            paged.quiet[index].store(PROBATION, Ordering::Relaxed);
                            count(RETIRINGS, 1);
                        }
                    }
                    continue;
                }
            } else {
                // A page of a write-combined pool our reads brought down
                // waits out its strikes before it goes up again.
                if (flags & STRIKES) >> 4 >= SETTLED {
                    continue;
                }
                let quiet = paged.quiet[index].load(Ordering::Relaxed);
                if quiet != 0 {
                    paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                    continue;
                }
            }
            if pass {
                if let Some(hold) = hold
                    && held(
                        paged,
                        index,
                        hold.passes_for((flags & STRIKES) >> 4, churning, pass_every_ms),
                    )
                {
                    continue;
                }
                up.push(Move {
                    id,
                    index,
                    weight: hits,
                });
            }
        }
    }
    if !pass {
        return;
    }
    let mut remaining = *budget;
    let mut plan: Vec<(Vec<(usize, usize, usize)>, bool, usize)> = Vec::new();
    let mut planned =
        |moves: Vec<Move>, most: usize, card: bool, what: usize, budget: &mut usize| {
            let runs = runs(moves, most.min(*budget));
            let pages: usize = runs.iter().map(|run| run.2).sum();
            *budget = budget.saturating_sub(pages);
            plan.push((runs, card, what));
            pages as u64
        };
    let mut freed = 0;
    if !reached.is_empty() {
        let mut all = usize::MAX;
        freed += planned(reached, DOWN_MOST, false, DOWN_TOUCHED, &mut all) * K64 as u64;
    }
    if pressed && moves() {
        let need = LOW.saturating_sub(free).max(live.saturating_sub(room));
        let most = (need.div_ceil(K64 as u64) as usize).max(RUN);
        cold.append(&mut on_card);
        freed += planned(
            std::mem::take(&mut cold),
            most,
            false,
            DOWN_ROOM,
            &mut remaining,
        ) * K64 as u64;
    }
    count(WAITING, up.len() as u64);
    if !pressed && moves() {
        let live = LIVE_VRAM.load(Ordering::Relaxed);
        let space = room
            .saturating_sub(live)
            .min((free + freed).saturating_sub(RESERVE));
        let mut most = (space / K64 as u64) as usize;
        let lacking = up.len().min(remaining).saturating_sub(most);
        if lacking != 0 {
            most += planned(
                std::mem::take(&mut cold),
                lacking,
                false,
                DOWN_COLD,
                &mut remaining,
            ) as usize;
        }
        COUNTS[HELD_BACK].store(up.len().saturating_sub(most) as u64, Ordering::Relaxed);
        let warm = planned(up, most, true, UP, &mut remaining) as usize;
        let left = most.saturating_sub(warm);
        if !seen.is_empty() && left != 0 && remaining != 0 {
            planned(seen, left, true, UP_SEEN, &mut remaining);
        }
    }
    let started = Instant::now();
    let moving_before = COUNTS[MOVE_MICROS].load(Ordering::Relaxed);
    let quick_before = COUNTS[QUICK_RETURN].load(Ordering::Relaxed);
    for (runs, card, _) in &plan {
        for &(id, first, n) in runs {
            let Some(paged) = by_id(id) else {
                continue;
            };
            for index in first..first + n {
                let views: Vec<usize> = paged
                    .views_of(index)
                    .filter(|&view| lazy::state(view) == lazy::Kind::Real)
                    .collect();
                if !views.is_empty()
                    && views.iter().all(|&view| crate::watch::retire(view))
                    && !card
                {
                    paged.flags[index].fetch_or(RETIRED, Ordering::AcqRel);
                    paged.quiet[index].store(PROBATION, Ordering::Relaxed);
                }
                for view in paged.views_of(index) {
                    lazy::moves(view);
                }
            }
        }
    }
    let mut moved = 0u64;
    let pass_ms = crate::host::now_ms() + 1;
    let moving = lazy::moving();
    for (runs, card, what) in plan {
        for (id, first, n) in runs {
            let Some(paged) = by_id(id) else {
                continue;
            };
            if !place(paged, first, n, card, true) {
                continue;
            }
            moved += n as u64;
            count(what, n as u64);
            for index in first..first + n {
                if card {
                    paged.promoted[index].store(pass_ms, Ordering::Relaxed);
                    paged.streak[index].store(0, Ordering::Relaxed);
                    paged.ups.fetch_add(1, Ordering::Relaxed);
                    if paged.note[index].load(Ordering::Relaxed) & HELD != 0 {
                        count(RELEASED, 1);
                    }
                    let origin = origin_of(
                        paged.combined.load(Ordering::Relaxed),
                        paged.flags[index].load(Ordering::Relaxed),
                    );
                    paged.note[index].store(origin, Ordering::Relaxed);
                    UP_FROM[origin as usize].fetch_add(1, Ordering::Relaxed);
                } else {
                    returned(paged, index, pass_ms, what == DOWN_TOUCHED);
                    if what == DOWN_TOUCHED {
                        strike(paged, index);
                    }
                }
            }
            if card && !paged.combined.load(Ordering::Relaxed) {
                for index in first..first + n {
                    paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                    if touched_by_processor(paged, index) && place(paged, index, 1, false, true) {
                        count(DOWN_TOUCHED, 1);
                        returned(paged, index, pass_ms, true);
                        strike(paged, index);
                    }
                }
            }
        }
    }
    // Every placement of the pass is told and every view it retired is
    // marked: the guard goes before the kick. The kick is where the kernel
    // moves the pages (and waits up to a second for that): under the guard,
    // every title thread that touched a page for the first time meanwhile
    // (`lazy::materialize`), any page, waited for the whole move. Now only
    // a thread that touches a page being moved waits, in the kernel.
    drop(moving);
    if moved != 0 {
        kick();
    }
    let pass_us = started.elapsed().as_micros() as u64;
    COUNTS[PASS_MICROS].store(pass_us, Ordering::Relaxed);
    let move_us = COUNTS[MOVE_MICROS].load(Ordering::Relaxed) - moving_before;
    let quick_returns = COUNTS[QUICK_RETURN].load(Ordering::Relaxed) - quick_before;
    let interval_us = PRESENT_US.swap(0, Ordering::Relaxed);
    tracing::debug!(
        moved,
        pass_us,
        move_us,
        quick_returns,
        interval_us,
        pages = *budget,
        "page residency pass"
    );
    if adaptive() {
        *budget = next_budget(*budget, most(), move_us, interval_us);
    }
}

fn returned(paged: &Paged, index: usize, now_ms: u64, touched: bool) {
    let at = paged.promoted[index].swap(0, Ordering::Relaxed);
    if touched && at != 0 && now_ms - at <= QUICK_MS {
        count(QUICK_RETURN, 1);
    }
    if touched {
        paged.backs.fetch_add(1, Ordering::Relaxed);
        let origin = paged.note[index].load(Ordering::Relaxed) & ORIGIN;
        BACK_FROM[origin as usize].fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_budget_keeps_priority_before_joining_adjacent_pages() {
        let moves = || {
            vec![
                Move {
                    id: 2,
                    index: 4,
                    weight: 5,
                },
                Move {
                    id: 0,
                    index: 1,
                    weight: 3,
                },
                Move {
                    id: 0,
                    index: 2,
                    weight: 4,
                },
                Move {
                    id: 0,
                    index: 0,
                    weight: 1,
                },
            ]
        };
        assert!(runs(moves(), 0).is_empty());
        assert_eq!(runs(moves(), 3), [(0, 1, 2), (2, 4, 1)]);
        assert_eq!(runs(moves(), 4), [(0, 0, 3), (2, 4, 1)]);
    }

    #[test]
    fn limits_expensive_passes_and_recovers_gradually() {
        assert_eq!(next_budget(512, 512, 600, 55_000), 256);
        assert_eq!(next_budget(16, 512, 3_000, 20_000), RUN);
        assert_eq!(next_budget(256, 512, 500, 33_000), 288);
        assert_eq!(next_budget(512, 512, 500, 33_000), 512);
        assert_eq!(next_budget(256, 512, 500, 0), 256);
    }

    const SET: Hold = Hold {
        base_ms: HOLD_MS,
        max_ms: HOLD_MAX_MS,
        passes: HOLD_PASSES,
    };

    #[test]
    fn the_hold_grows_with_each_bounce_and_stops_at_its_cap() {
        // A page never struck, in a quiet pool: the passes in a row alone.
        assert_eq!(SET.passes_for(0, false, 400), HOLD_PASSES);
        // In a churning pool it waits the base first (2 s at 400 ms passes).
        assert_eq!(SET.passes_for(0, true, 400), 5);
        // Each strike doubles it: 4, 8, 16 s.
        assert_eq!(SET.passes_for(1, false, 400), 10);
        assert_eq!(SET.passes_for(2, false, 400), 20);
        assert_eq!(SET.passes_for(3, true, 400), 40);
        // Up to the cap (64 s), and never past what a byte counts.
        assert_eq!(SET.passes_for(5, false, 400), 160);
        assert_eq!(SET.passes_for(15, false, 400), 160);
        assert_eq!(SET.passes_for(15, false, 200), 255);
        // Slow passes: the floor in passes still holds.
        assert_eq!(SET.passes_for(1, false, 5_000), HOLD_PASSES);
        assert_eq!(SET.passes_for(3, false, 5_000), 4);
        // A base of 0 leaves only the passes in a row.
        let none = Hold { base_ms: 0, ..SET };
        assert_eq!(none.passes_for(3, true, 400), HOLD_PASSES);
        assert_eq!(Hold { passes: 1, ..none }.passes_for(0, false, 0), 1);
    }

    #[test]
    fn a_pool_churns_when_half_its_promotions_come_back() {
        assert!(!churning(0, 0));
        assert!(
            !churning(CHURN_FLOOR - 1, CHURN_FLOOR - 1),
            "too few to tell"
        );
        assert!(churning(CHURN_FLOOR, CHURN_FLOOR / 2));
        assert!(!churning(CHURN_FLOOR, CHURN_FLOOR / 2 - 1));
        // play-best1204b: pool 15 brought back 9 of 10, write-combined pools almost none.
        assert!(churning(250_000, 220_000));
        assert!(!churning(6_600, 96));
    }

    #[test]
    fn a_touch_starts_the_streak_again_and_counts_a_ping_pong_avoided() {
        let paged = Paged::new(0, 4 * K64 as u64, false, false);
        let avoided = COUNTS[AVOIDED].load(Ordering::Relaxed);
        // Three passes in a row: held twice, up at the third.
        assert!(held(&paged, 0, 3));
        assert_eq!(paged.note[0].load(Ordering::Relaxed) & HELD, HELD);
        assert!(held(&paged, 0, 3));
        assert!(!held(&paged, 0, 3));
        // The processor touches it while it waits: from the start again, one
        // round trip that did not happen.
        let other = Paged::new(0, 4 * K64 as u64, false, false);
        assert!(held(&other, 1, 3));
        assert!(held(&other, 1, 3));
        hold_touched(&other, 1);
        assert_eq!(other.streak[1].load(Ordering::Relaxed), 0);
        assert_eq!(other.note[1].load(Ordering::Relaxed) & HELD, 0);
        assert!(COUNTS[AVOIDED].load(Ordering::Relaxed) >= avoided + 1);
        assert!(held(&other, 1, 3));
        assert!(held(&other, 1, 3));
        assert!(!held(&other, 1, 3));
        // A touch of a page never held counts nothing and keeps its note.
        other.note[2].store(WATCHED | HEATED_UP, Ordering::Relaxed);
        hold_touched(&other, 2);
        assert_eq!(other.note[2].load(Ordering::Relaxed), WATCHED | HEATED_UP);
        // Need of one pass: never held.
        assert!(!held(&other, 3, 1));
    }

    #[test]
    fn a_strike_starts_the_streak_again_and_lengthens_the_hold() {
        let paged = Paged::new(0, K64 as u64, false, false);
        let strikes = |p: &Paged| (p.flags[0].load(Ordering::Relaxed) & STRIKES) >> 4;
        for _ in 0..4 {
            held(&paged, 0, 255);
        }
        assert_eq!(paged.streak[0].load(Ordering::Relaxed), 4);
        strike(&paged, 0);
        assert_eq!(paged.streak[0].load(Ordering::Relaxed), 0);
        assert_eq!(strikes(&paged), 1);
        // The page bounced once: it now waits 4 s of passes, not 1.2 s.
        let need = SET.passes_for(strikes(&paged), false, 400);
        let mut passes = 0;
        while held(&paged, 0, need) {
            passes += 1;
        }
        assert_eq!(passes, 9);
        strike(&paged, 0);
        assert_eq!(SET.passes_for(strikes(&paged), false, 400), 20);
    }

    #[test]
    fn a_page_on_the_card_falls_in_one_bucket() {
        // In the PC's memory: in none, whatever else is known of it.
        assert_eq!(bucket(0, HEATED_UP, true, true), None);
        assert_eq!(bucket(TOUCHED | CROWDED, 0, true, true), None);
        // A mark of the card's reads wins over all the rest.
        assert_eq!(bucket(ON_CARD, HEATED_UP | WATCHED, false, false), Some(Bucket::Heated));
        assert_eq!(bucket(ON_CARD | CROWDED, HEATED_UP, true, true), Some(Bucket::Heated));
        // The origin alone is no mark.
        assert_eq!(bucket(ON_CARD, COMBINED, true, false), Some(Bucket::Neither));
        assert_eq!(bucket(ON_CARD, 0, true, true), Some(Bucket::Pointed));
        // More addresses than are kept: one of the others may be wanted.
        assert_eq!(bucket(ON_CARD | CROWDED, 0, true, false), Some(Bucket::Pointed));
        assert_eq!(bucket(ON_CARD | TOUCHED, 0, true, false), Some(Bucket::Neither));
        assert_eq!(bucket(ON_CARD, 0, false, false), Some(Bucket::Nowhere));
    }

    #[test]
    fn a_page_going_up_is_told_by_its_pool_and_its_watch() {
        assert_eq!(origin_of(false, 0), UNTOUCHED);
        assert_eq!(origin_of(false, CROWDED | STRIKES), UNTOUCHED);
        assert_eq!(origin_of(false, RETIRED), WATCHED);
        assert_eq!(origin_of(false, RETIRED | 0x10), WATCHED);
        assert_eq!(origin_of(true, RETIRED), COMBINED);
        assert_eq!(origin_of(true, 0), COMBINED);
        // The note keeps the origin apart from the mark of the card's reads.
        for origin in [OPENED, UNTOUCHED, WATCHED, COMBINED] {
            assert_eq!((origin | HEATED_UP) & ORIGIN, origin);
        }
    }
}

fn touched_by_processor(paged: &Paged, index: usize) -> bool {
    paged
        .views_of(index)
        .any(|view| lazy::state(view) != lazy::Kind::Pending)
}

fn seen_untouched(paged: &Paged, index: usize) -> bool {
    let mut any_seen = false;
    for view in paged.views_of(index) {
        match lazy::untouched_seen(view) {
            Some(seen) => any_seen |= seen,
            None => return false,
        }
    }
    any_seen
}

fn moves() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::live::PAGES
        .on(|| *ON.get_or_init(|| std::env::var_os("VICTORY_PAGES").is_none_or(|v| v != "0")))
}

/// Whether pages the card was shown and the title never touched go up as
/// well, after the warm ones (`VICTORY_PAGES_SEEN=1`). Off unless asked:
/// "shown" takes in whole stretches from what the card reads by address to
/// the end of its span (`lazy::want_onward`, up to 1 GiB), far more than the
/// card reads. Run play-1201 (RX 7900 XTX) took 46,000 of them up, 2.9 GB at
/// 8 MB/s for as long as it ran, while the processor read 13.4 GB of title
/// memory on the card through the BAR ([`read_through`]) and the budget left
/// to the textures' host copies shrank from 20.4 to 17.6 GB. What they gave
/// where measured: 41.1 to 41.4 fps (RX 9070).
fn seen_moves() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::live::PAGES_SEEN
        .on(|| *ON.get_or_init(|| std::env::var_os("VICTORY_PAGES_SEEN").is_some_and(|v| v == "1")))
}

pub(super) fn line() -> Option<String> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let up = UP_FROM.each_ref().map(|c| c.load(Ordering::Relaxed));
    let back = BACK_FROM.each_ref().map(|c| c.load(Ordering::Relaxed));
    let ticks = TICKS.load(Ordering::Relaxed);
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let (mut pages, mut card) = (0usize, 0usize);
    for (id, paged) in pools.iter().enumerate() {
        let Some(paged) = paged else {
            continue;
        };
        let on = paged
            .flags
            .iter()
            .filter(|f| f.load(Ordering::Relaxed) & ON_CARD != 0)
            .count();
        let warm = paged
            .age
            .iter()
            .filter(|a| a.load(Ordering::Relaxed) < COLD)
            .count();
        let struck = paged
            .flags
            .iter()
            .filter(|f| f.load(Ordering::Relaxed) & STRIKES != 0)
            .count();
        pages += paged.pages();
        card += on;
        if paged.pages() >= 64 {
            use std::fmt::Write;
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}/{}",
                if paged.combined.load(Ordering::Relaxed) {
                    "w"
                } else {
                    ""
                },
                on * K64 >> 20,
                warm * K64 >> 20,
                struck * K64 >> 20,
                paged.bytes >> 20
            );
        }
    }
    let mut line = format!(
        "page residency: {} MB of {} MB of paged title memory on the card, card room for the title {} MB, {} MB of the card free; since the start {} pages moved up ({} of them seen by the card, never touched by the CPU), {} down cold, {} down for room, {} down when the processor touched them ({} within two seconds of promotion), {} taken from the processor to watch, {} touched while watched or up, {} not moved by the driver, {:.1} s moving; of the pages that came to the card {} were in pools opened there, {} went up never touched by the processor, {} after the processor's mapping was taken and watched and {} back up in write-combined pools, and a touch of the processor's or a read of ours brought down {}, {}, {} and {} of them; the card's reads marked {} pages in the last tick, {:.0} a tick over {} ticks ({} of them busy); last pass {} us; {} pages wait for room; pools (MB on the card/read by the card lately/touched by the processor/all):{text}",
        card * K64 >> 20,
        pages * K64 >> 20,
        get().and_then(|um| um.vram).map_or(0, |v| v.1 >> 20),
        n[FREE_MB],
        n[UP] + n[UP_SEEN],
        n[UP_SEEN],
        n[DOWN_COLD],
        n[DOWN_ROOM],
        n[DOWN_TOUCHED],
        n[QUICK_RETURN],
        n[RETIRINGS],
        n[STRUCK],
        n[NOT_PLACED],
        n[MOVE_MICROS] as f64 / 1e6,
        up[OPENED as usize],
        up[UNTOUCHED as usize],
        up[WATCHED as usize],
        up[COMBINED as usize],
        back[OPENED as usize],
        back[UNTOUCHED as usize],
        back[WATCHED as usize],
        back[COMBINED as usize],
        LAST_HEATED.load(Ordering::Relaxed),
        n[HEATED] as f64 / ticks.max(1) as f64,
        ticks,
        BUSY_TICKS.load(Ordering::Relaxed),
        n[PASS_MICROS],
        n[HELD_BACK],
    );
    line.push_str(&hold_text(&n, &pools));
    Some(line)
}

/// [`line`]'s tail for [`Hold`]: empty while it is off and never was on.
fn hold_text(n: &[u64], pools: &[Option<Arc<Paged>>]) -> String {
    let set = hold();
    if set.is_none() && n[HOLDS] == 0 {
        return String::new();
    }
    let churning: Vec<String> = pools
        .iter()
        .enumerate()
        .filter_map(|(id, p)| {
            let p = p.as_ref()?;
            let ups = p.ups.load(Ordering::Relaxed);
            churning(ups, p.backs.load(Ordering::Relaxed)).then(|| id.to_string())
        })
        .collect();
    format!(
        "; hold {}: promotions {}, pull-backs for a touch {}, {} page-passes held back, {} pages held, {} of them touched by the processor before their hold ran out (ping-pongs avoided), {} went up after it; pools churning: {}",
        set.map_or("off".to_string(), |h| format!(
            "on ({} passes at least, {} ms doubling per strike up to {} ms)",
            h.passes, h.base_ms, h.max_ms
        )),
        n[UP] + n[UP_SEEN],
        n[DOWN_TOUCHED],
        n[HOLDS],
        n[HELD_PAGES],
        n[AVOIDED],
        n[RELEASED],
        if churning.is_empty() {
            "none".to_string()
        } else {
            churning.join(",")
        },
    )
}

/// A second line after [`line`]: the pages on the card by what is known of
/// the card's reads of them ([`Bucket`]), in all and for each pool of 4 MiB
/// and more.
pub(super) fn reads_line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut all = [0usize; 4];
    for (id, paged) in pools.iter().enumerate() {
        let Some(paged) = paged else {
            continue;
        };
        let mut n = [0usize; 4];
        for index in 0..paged.pages() {
            if let Some(bucket) = bucket_of(paged, index) {
                n[bucket as usize] += 1;
            }
        }
        for (sum, n) in all.iter_mut().zip(n) {
            *sum += n;
        }
        if paged.pages() >= 64 {
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}/{}",
                if paged.combined.load(Ordering::Relaxed) {
                    "w"
                } else {
                    ""
                },
                (n[0] * K64) >> 20,
                (n[1] * K64) >> 20,
                (n[2] * K64) >> 20,
                (n[3] * K64) >> 20,
            );
        }
    }
    Some(format!(
        "page residency, the card's reads of the pages on the card: {} MB marked as read since they came there, {} MB never marked but pointed at by address, {} MB shown at a title address and neither, {} MB shown at no title address; pools (the same four, MB):{text}",
        (all[0] * K64) >> 20,
        (all[1] * K64) >> 20,
        (all[2] * K64) >> 20,
        (all[3] * K64) >> 20,
    ))
}

/// For the log: the title memory of the textures the host writes
/// (`textures`: address and bytes of each, from
/// `crate::resource::host_written_memory`), each 64 KiB page once: how much
/// of it is on the card, how much of that lies under no title buffer, and
/// how much of that again nothing marked as read and nothing pointed the
/// card at ([`Bucket::Neither`]).
///
/// Locks: [`POOLS`] to copy the table, let go before the pages are walked;
/// then, a page at a time and alone, the title buffers' table for reading
/// (`crate::shadow::in_buffer`, `small_buffer_in`).
#[cfg(all(windows, feature = "diagnostics"))]
pub(super) fn behind_line(textures: &[(usize, usize)]) -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let pools: Vec<Option<Arc<Paged>>> = POOLS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut seen = vec![0u64; PAGES / 64];
    // Pages of each pool: on the card, of them under no buffer, of those
    // neither marked nor pointed at.
    let mut by_pool = vec![[0usize; 3]; pools.len()];
    let (mut bytes, mut merged, mut outside, mut heated) = (0u64, 0usize, 0usize, 0usize);
    let mut pool_pages = std::collections::HashSet::new();
    let mut shared = 0usize;
    for &(at, len) in textures {
        bytes += len as u64;
        for page in super::pages(at, len) {
            let bit = 1u64 << (page % 64);
            if seen[page / 64] & bit != 0 {
                continue;
            }
            seen[page / 64] |= bit;
            merged += 1;
            let found = forward(page).and_then(|(id, index)| {
                let paged = pools.get(id)?.as_ref()?;
                (index < paged.pages()).then_some((id, paged, index))
            });
            let Some((id, paged, index)) = found else {
                outside += 1;
                continue;
            };
            // A pool's page shown at several title addresses is one page of
            // memory (the first run counted 2,588 MB in a pool of 710 MB).
            if !pool_pages.insert((id, index)) {
                shared += 1;
                continue;
            }
            let Some(bucket) = bucket_of(paged, index) else {
                continue;
            };
            by_pool[id][0] += 1;
            if bucket == Bucket::Heated {
                heated += 1;
            }
            // A buffer of more than a page that lies over some of this one
            // holds its first byte or its last; a smaller one is looked for.
            let start = (page << 16) as u64;
            let under = crate::shadow::in_buffer(start, 1).is_some()
                || crate::shadow::in_buffer(start + K64 as u64 - 1, 1).is_some()
                || crate::shadow::small_buffer_in(start, K64 as u64, K64 as u64);
            if !under {
                by_pool[id][1] += 1;
                if bucket == Bucket::Neither {
                    by_pool[id][2] += 1;
                }
            }
        }
    }
    let mut text = String::new();
    let mut all = [0usize; 3];
    for (id, n) in by_pool.iter().enumerate() {
        for (sum, n) in all.iter_mut().zip(n) {
            *sum += n;
        }
        if n[0] * K64 >> 20 != 0 {
            let combined = pools[id]
                .as_ref()
                .is_some_and(|p| p.combined.load(Ordering::Relaxed));
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}",
                if combined { "w" } else { "" },
                n[0] * K64 >> 20,
                n[1] * K64 >> 20,
                n[2] * K64 >> 20,
            );
        }
    }
    Some(format!(
        "title memory behind host-written textures: {} textures, {} MB of title memory in {} MB of pages ({} MB of them outside the paged pools, not looked at; {} MB of them the same pool page shown at another address, counted once), on the card {} MB (pages merged), {} MB of that marked as read by the card, of them under no title buffer {} MB, of those never marked as read and never pointed at by address {} MB (windows and records have no lookup by address: a page the card reads through one counts as pointed at); pools (MB on the card/under no buffer/of those never marked nor pointed at):{text}",
        textures.len(),
        bytes >> 20,
        merged * K64 >> 20,
        outside * K64 >> 20,
        shared * K64 >> 20,
        all[0] * K64 >> 20,
        heated * K64 >> 20,
        all[1] * K64 >> 20,
        all[2] * K64 >> 20,
    ))
}
