use super::*;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

mod brake;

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
/// `VICTORY_PAGE_MOVE_PAGES` (1 to 16384 pages of 64 KiB), else
/// `VICTORY_PAGE_MOVE_MB` (1 to 1024 MiB), else [`MOST`]. A pass's moves
/// reach the card at the kick that ends it, so more of them make that kick
/// take longer. (Pages that go down because the processor touched them are
/// not counted: they always go.)
fn most() -> usize {
    if let Some(mb) = crate::live::PAGE_MOVE_MB.get() {
        return ((mb.clamp(1, 1024) as u64) << 20) as usize / K64;
    }
    static ON: OnceLock<usize> = OnceLock::new();
    *ON.get_or_init(|| {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        var("VICTORY_PAGE_MOVE_PAGES")
            .map(|pages| pages.clamp(1, 16384) as usize)
            .or_else(|| {
                var("VICTORY_PAGE_MOVE_MB")
                    .map(|mb| ((mb.clamp(1, 1024) << 20) / K64 as u64) as usize)
            })
            .unwrap_or(MOST)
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
const QUICK_MS: u64 = 2_000;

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
    /// For the log alone: `ORIGIN` and `HEATED_UP`.
    note: Box<[AtomicU8]>,
    /// `VICTORY_RESIDENCY_BRAKE=1` alone (empty otherwise): each page's
    /// cool-down word and each run's (`brake::Knobs::region` pages), read and
    /// written by the page residency thread alone.
    cool: Box<[AtomicU32]>,
    run_cool: Box<[AtomicU32]>,
}

impl Paged {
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
static COUNTS: [AtomicU64; 15] = [const { AtomicU64::new(0) }; 15];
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
    let bytes_of = |n: usize| {
        (0..n)
            .map(|_| AtomicU8::new(0))
            .collect::<Box<[AtomicU8]>>()
    };
    let paged = Arc::new(Paged {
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
        cool: words_of(brake::knobs().map_or(0, |_| pages)),
        run_cool: words_of(
            brake::knobs()
                .filter(|k| k.region != 0)
                .map_or(0, |k| pages.div_ceil(k.region)),
        ),
    });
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

fn words_of(n: usize) -> Box<[AtomicU32]> {
    (0..n).map(|_| AtomicU32::new(0)).collect()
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
    count(STRUCK, 1);
}

struct Move {
    id: usize,
    index: usize,
    weight: u8,
}

fn runs(mut moves: Vec<Move>, most: usize) -> Vec<(usize, usize, usize)> {
    moves.sort_unstable_by(|a, b| b.weight.cmp(&a.weight));
    moves.truncate(most);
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
    let mut brake = brake::knobs().map(|k| {
        tracing::info!("page residency brake on (VICTORY_RESIDENCY_BRAKE=1): {k:?}");
        brake::State::new(k, wave())
    });
    let tick_ms = TICK.as_millis() as u64;
    loop {
        std::thread::sleep(TICK);
        ticks += 1;
        // `residency_brake=0|1` in a `VICTORY_LIVE` file turns a brake that
        // `VICTORY_RESIDENCY_BRAKE=1` made off and on again (A/B in one
        // scene); without that switch the pages keep no history to brake by.
        let on = crate::live::RESIDENCY_BRAKE.on(|| true);
        tick(ticks, &mut budget, brake.as_mut().filter(|_| on));
        if let Some(line) = brake.as_mut().filter(|_| on).and_then(|b| {
            b.line(
                crate::host::now_ms(),
                tick_ms,
                wave(),
                COUNTS[FREE_MB].load(Ordering::Relaxed),
            )
        }) {
            tracing::info!("{line}");
        }
    }
}

/// Why a page that would go up does not, with the brake on.
fn braked(k: &brake::Knobs, paged: &Paged, index: usize, now_ms: u64) -> Option<brake::Blocked> {
    let page = paged.cool.get(index)?.load(Ordering::Relaxed);
    let run = (k.region != 0)
        .then(|| paged.run_cool.get(index / k.region))
        .flatten()
        .map(|w| w.load(Ordering::Relaxed));
    k.blocked(page, run, now_ms)
}

/// A page a touch brought down `elapsed` ms after it went up: with the brake
/// on and within its window, a bounce, which cools the page and its run.
fn bounced(
    brake: Option<&mut brake::State>,
    id: usize,
    paged: &Arc<Paged>,
    index: usize,
    elapsed: Option<u64>,
    now_ms: u64,
) {
    let Some(b) = brake else {
        return;
    };
    let k = b.k;
    if elapsed.is_none_or(|ms| ms > k.bounce_ms) {
        return;
    }
    if let Some(word) = paged.cool.get(index) {
        word.store(
            k.bounced(word.load(Ordering::Relaxed), now_ms, k.cool_max_ms),
            Ordering::Relaxed,
        );
    }
    if let Some(word) = (k.region != 0)
        .then(|| paged.run_cool.get(index / k.region))
        .flatten()
    {
        word.store(
            k.bounced(word.load(Ordering::Relaxed), now_ms, k.region_max_ms),
            Ordering::Relaxed,
        );
    }
    b.bounce(id, Arc::as_ptr(paged) as usize);
}

fn tick(ticks: u64, budget: &mut usize, mut brake: Option<&mut brake::State>) {
    let tick_ms = TICK.as_millis() as u64;
    let now_ms = crate::host::now_ms() + 1;
    if let Some(b) = brake.as_deref_mut() {
        b.decay(tick_ms);
    }
    let pools: Vec<(usize, Arc<Paged>)> = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .enumerate()
        .filter_map(|(id, p)| Some((id, p.clone()?)))
        .collect();
    SAMPLING.store(ticks.is_multiple_of(2), Ordering::Relaxed);
    if ticks.is_multiple_of(2) {
        ROUND.fetch_add(0x632b_e59b_d9b4_e019, Ordering::Relaxed);
        for word in &SEEN {
            word.store(0, Ordering::Relaxed);
        }
    }
    let by_id = |id: usize| pools.iter().find(|(i, _)| *i == id).map(|(_, p)| p);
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
        for (_, paged) in &pools {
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
    // `VICTORY_VRAM_GOVERNOR=1`: no more than the budget leaves free, less
    // when over it.
    let room = crate::governor::um_room(room);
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
    // With the brake, promotions (and the cold pages that go down to make
    // room for them) have a pass of their own, at its interval; pages the
    // processor touched and pages that go down for room keep the base wave.
    let base = ticks.is_multiple_of(wave());
    let promote = brake
        .as_deref()
        .map_or(base, |b| b.due(ticks, wave()));
    let pass = base || promote;
    let want_seen = promote && !pressed && moves() && seen_moves();
    let mut retires = RETIRES;
    let mut blocked = [0u64; 3];
    for (id, paged) in &pools {
        let combined = paged.combined.load(Ordering::Relaxed);
        // The brake, at a promotion pass: whether the pool is held to probes
        // (its hottest pages, `brake::Knobs::probe` a pass).
        let key = Arc::as_ptr(paged) as usize;
        let brake_here = brake
            .as_deref_mut()
            .filter(|_| promote)
            .map(|b| (b.k, b.refresh(*id, key)));
        let mut probes: Vec<Move> = Vec::new();
        let settled = BUSY_TICKS
            .load(Ordering::Relaxed)
            .saturating_sub(paged.opened)
            >= NEVER;
        for index in 0..paged.pages() {
            let flags = paged.flags[index].load(Ordering::Relaxed);
            let age = paged.age[index].load(Ordering::Relaxed);
            if flags & ON_CARD != 0 {
                let m = Move {
                    id: *id,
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
                if want_seen
                    && !combined
                    && seen.len() < *budget
                    && flags & (CROWDED | RETIRED | STRIKES) == 0
                    && paged.quiet[index].load(Ordering::Relaxed) == 0
                    && brake_here.is_none_or(|(k, excluded)| {
                        !excluded && braked(k, paged, index, now_ms).is_none()
                    })
                    && seen_untouched(paged, index)
                {
                    seen.push(Move {
                        id: *id,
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
            let m = Move {
                id: *id,
                index,
                weight: hits,
            };
            if let Some((k, excluded)) = brake_here {
                match braked(k, paged, index, now_ms) {
                    Some(brake::Blocked::Page) => blocked[0] += 1,
                    Some(brake::Blocked::Run) => blocked[1] += 1,
                    None if excluded => probes.push(m),
                    None => up.push(m),
                }
                continue;
            }
            up.push(m);
        }
        if let Some((k, _)) = brake_here.filter(|_| !probes.is_empty()) {
            probes.sort_unstable_by_key(|m| std::cmp::Reverse(m.weight));
            blocked[2] += probes.len().saturating_sub(k.probe) as u64;
            probes.truncate(k.probe);
            if let Some(b) = brake.as_deref_mut() {
                b.w.probes += probes.len() as u64;
            }
            up.append(&mut probes);
        }
    }
    if let Some(b) = brake.as_deref_mut().filter(|_| promote) {
        b.w.blocked_page += blocked[0];
        b.w.blocked_run += blocked[1];
        b.w.blocked_pool += blocked[2];
        b.last_blocked = blocked;
    }
    if !pass {
        return;
    }
    let mut remaining = *budget;
    // The brake's caps on a pass (none without it).
    let caps = brake.as_deref().map(|b| (b.k.up, b.k.down, b.k.room));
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
    let mut deferred = 0;
    if !reached.is_empty() {
        let mut all = usize::MAX;
        let touched = reached.len();
        let most = caps.map_or(DOWN_MOST, |(_, down, _)| down);
        let pages = planned(reached, most, false, DOWN_TOUCHED, &mut all);
        deferred = touched as u64 - pages.min(touched as u64);
        freed += pages * K64 as u64;
    }
    if pressed && moves() {
        let need = LOW.saturating_sub(free).max(live.saturating_sub(room));
        let most = (need.div_ceil(K64 as u64) as usize)
            .max(RUN)
            .min(caps.map_or(usize::MAX, |(_, _, room)| room));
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
    if !pressed && moves() && promote {
        let cap = caps.map_or(usize::MAX, |(up, _, _)| up);
        let live = LIVE_VRAM.load(Ordering::Relaxed);
        let space = room
            .saturating_sub(live)
            .min((free + freed).saturating_sub(RESERVE));
        let mut most = (space / K64 as u64) as usize;
        let lacking = up.len().min(remaining).min(cap).saturating_sub(most);
        if lacking != 0 {
            most += planned(
                std::mem::take(&mut cold),
                lacking,
                false,
                DOWN_COLD,
                &mut remaining,
            ) as usize;
        }
        let most = most.min(cap);
        COUNTS[HELD_BACK].store(up.len().saturating_sub(most) as u64, Ordering::Relaxed);
        let warm = planned(up, most, true, UP, &mut remaining) as usize;
        let left = most.saturating_sub(warm);
        if !seen.is_empty() && left != 0 && remaining != 0 {
            planned(seen, left, true, UP_SEEN, &mut remaining);
        }
    }
    // The pass's runs in order (down for a touch, for room, cold, then up),
    // in batches: one without the brake, else of `brake::Knobs::batch` pages,
    // each placed and kicked on its own with a gap after it, so no
    // submission of the title's validates more than a batch.
    let flat: Vec<((usize, bool, usize), usize, usize)> = plan
        .into_iter()
        .flat_map(|(runs, card, what)| {
            runs.into_iter()
                .map(move |(id, first, n)| ((id, card, what), first, n))
        })
        .collect();
    let batches = brake::batches(&flat, brake.as_deref().map_or(0, |b| b.k.batch));
    let gap = brake
        .as_deref()
        .map_or(Duration::ZERO, |b| Duration::from_millis(b.k.gap_ms));
    let started = Instant::now();
    let moving_before = COUNTS[MOVE_MICROS].load(Ordering::Relaxed);
    let quick_before = COUNTS[QUICK_RETURN].load(Ordering::Relaxed);
    let mut moved = 0u64;
    let (mut kicks, mut largest) = (0u64, 0u64);
    let mut by_what = [0u64; 4];
    let last = batches.len().saturating_sub(1);
    for (b, batch) in batches.into_iter().enumerate() {
        for &((id, card, _), first, n) in &batch {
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
        let mut here = 0u64;
        let pass_ms = crate::host::now_ms() + 1;
        let moving = lazy::moving();
        for ((id, card, what), first, n) in batch {
            let Some(paged) = by_id(id) else {
                continue;
            };
            if !place(paged, first, n, card, true) {
                continue;
            }
            here += n as u64;
            count(what, n as u64);
            if let Some(slot) = by_what.get_mut(what) {
                *slot += n as u64;
            }
            let key = Arc::as_ptr(paged) as usize;
            if let Some(b) = brake.as_deref_mut().filter(|_| card) {
                b.up(id, key, n as u64);
            }
            for index in first..first + n {
                if card {
                    paged.promoted[index].store(pass_ms, Ordering::Relaxed);
                    let origin = origin_of(
                        paged.combined.load(Ordering::Relaxed),
                        paged.flags[index].load(Ordering::Relaxed),
                    );
                    paged.note[index].store(origin, Ordering::Relaxed);
                    UP_FROM[origin as usize].fetch_add(1, Ordering::Relaxed);
                } else {
                    let elapsed = returned(paged, index, pass_ms, what == DOWN_TOUCHED);
                    if what == DOWN_TOUCHED {
                        strike(paged, index);
                        bounced(brake.as_deref_mut(), id, paged, index, elapsed, pass_ms);
                    }
                }
            }
            if card && !paged.combined.load(Ordering::Relaxed) {
                for index in first..first + n {
                    paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                    if touched_by_processor(paged, index) && place(paged, index, 1, false, true) {
                        count(DOWN_TOUCHED, 1);
                        by_what[DOWN_TOUCHED] += 1;
                        here += 1;
                        let elapsed = returned(paged, index, pass_ms, true);
                        strike(paged, index);
                        bounced(brake.as_deref_mut(), id, paged, index, elapsed, pass_ms);
                    }
                }
            }
        }
        // Every placement of the batch is told and every view it retired is
        // marked: the guard goes before the kick. The kick is where the
        // kernel moves the pages (and waits up to a second for that): under
        // the guard, every title thread that touched a page for the first
        // time meanwhile (`lazy::materialize`), any page, waited for the
        // whole move. Now only a thread that touches a page being moved
        // waits, in the kernel.
        drop(moving);
        if here != 0 {
            kick();
            kicks += 1;
        }
        moved += here;
        largest = largest.max(here);
        if b != last && !gap.is_zero() {
            std::thread::sleep(gap);
        }
    }
    if let Some(b) = brake {
        b.w.passes += 1;
        b.w.kicks += kicks;
        b.w.batches += kicks;
        b.w.largest_batch = b.w.largest_batch.max(largest);
        b.w.largest_pass = b.w.largest_pass.max(moved);
        b.w.down_touched += by_what[DOWN_TOUCHED];
        b.w.down_cold += by_what[DOWN_COLD];
        b.w.down_room += by_what[DOWN_ROOM];
        b.w.deferred += deferred;
        if promote {
            b.promoted(ticks, wave(), tick_ms, free >> 20);
        }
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

/// A page that went down: how long after its promotion, if a touch brought
/// it down and it had been promoted.
fn returned(paged: &Paged, index: usize, now_ms: u64, touched: bool) -> Option<u64> {
    let at = paged.promoted[index].swap(0, Ordering::Relaxed);
    let elapsed = (touched && at != 0).then(|| now_ms.saturating_sub(at));
    if elapsed.is_some_and(|ms| ms <= QUICK_MS) {
        count(QUICK_RETURN, 1);
    }
    if touched {
        let origin = paged.note[index].load(Ordering::Relaxed) & ORIGIN;
        BACK_FROM[origin as usize].fetch_add(1, Ordering::Relaxed);
    }
    elapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_expensive_passes_and_recovers_gradually() {
        assert_eq!(next_budget(512, 512, 600, 55_000), 256);
        assert_eq!(next_budget(16, 512, 3_000, 20_000), RUN);
        assert_eq!(next_budget(256, 512, 500, 33_000), 288);
        assert_eq!(next_budget(512, 512, 500, 33_000), 512);
        assert_eq!(next_budget(256, 512, 500, 0), 256);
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
    Some(format!(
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
    ))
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
                n[0] * K64 >> 20,
                n[1] * K64 >> 20,
                n[2] * K64 >> 20,
                n[3] * K64 >> 20,
            );
        }
    }
    Some(format!(
        "page residency, the card's reads of the pages on the card: {} MB marked as read since they came there, {} MB never marked but pointed at by address, {} MB shown at a title address and neither, {} MB shown at no title address; pools (the same four, MB):{text}",
        all[0] * K64 >> 20,
        all[1] * K64 >> 20,
        all[2] * K64 >> 20,
        all[3] * K64 >> 20,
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
