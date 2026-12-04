use super::*;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;

const BOUND: u64 = 1;
const REAL: u64 = 1 << 1;
const BUSY: u64 = 1 << 2;
const HELD: u64 = 1 << 3;
const EAGER: u64 = 1 << 4;
const SEEN: u64 = 1 << 5;
const KEPT: u64 = 1 << 6;
const ZAPPED: u64 = 1 << 7;
const POOL: u32 = 8;
const POOLS: usize = 1 << 16;
const INDEX: u32 = 24;

static TABLE: [AtomicU64; PAGES] = [const { AtomicU64::new(0) }; PAGES];
static CELLS: [AtomicU64; SPACE.1 / CELL / 64] = [const { AtomicU64::new(0) }; SPACE.1 / CELL / 64];
static WINDOWS: [AtomicUsize; POOLS] = [const { AtomicUsize::new(0) }; POOLS];
static SIZES: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static WARMED: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static WARMING: RwLock<()> = RwLock::new(());
static MOVING: [RwLock<()>; super::residency::MOST_POOLS] =
    [const { RwLock::new(()) }; super::residency::MOST_POOLS];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WANT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static ONWARD: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];

const BINDS: usize = 0;
const UNBINDS: usize = 1;
const BY_TITLE: usize = 2;
const BY_US: usize = 3;
const FOR_KERNEL: usize = 4;
const READ: usize = 5;
const WRITTEN: usize = 6;
const REFUSED: usize = 7;
const NOW_BOUND: usize = 8;
const NOW_REAL: usize = 9;
const NOT_MADE: usize = 10;
const WARM: usize = 11;
const AHEAD: usize = 12;
const NOW_SEEN: usize = 13;
const SEEN_AT_ONCE: usize = 14;
const NOT_SEEN: usize = 15;
const SEEN_LATER: usize = 16;
const NOT_REVEALED: usize = 17;
const RETIRED: usize = 18;
/// Pages something pointed the card at by address ([`want`]), each counted
/// the first time since its stretch was reserved.
const WANTED: usize = 19;
static COUNTS: [AtomicU64; 20] = [const { AtomicU64::new(0) }; 20];

const SITES: usize = 64;
static SITE: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_HITS: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Ordering::Relaxed);
}

fn uncount(what: usize) {
    COUNTS[what].fetch_sub(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Plain,
    Hole,
    Pending,
    Real,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Piece {
    Plain,
    Through(usize),
    Hole,
}

pub(super) fn probe(um: &Um) -> bool {
    const MARK: u64 = 0x6c61_7a79_7061_6765;
    if !crate::safecopy::on() {
        tracing::info!("lazy pages: off, copies of title memory go through the kernel");
        return false;
    }
    let at = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if at.is_null() {
        return false;
    }
    unsafe { at.cast::<u64>().write_volatile(MARK) };
    let mut seen = 0u64;
    let kept = um.show_card(um.anchor, K64, at as usize)
        && unsafe { crate::safecopy::copy((&raw mut seen).cast(), at.cast(), 8) }
        && seen == MARK;
    um.hide(at as usize, K64);
    unsafe { mem::VirtualFree(at, 0, mem::MEM_RELEASE) };
    if kept {
        tracing::info!(
            "lazy pages: a mapping of the title's is a line in a table; its address is mapped when the title touches it"
        );
    } else {
        tracing::warn!(
            "lazy pages: off, the driver maps title addresses for the processor whatever it is asked"
        );
    }
    kept
}

pub(super) fn probe_card(um: &Um) -> bool {
    const MARK: u64 = 0x6c61_7a79_6361_7264;
    let at = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if at.is_null() {
        return false;
    }
    unsafe { at.cast::<u64>().write_volatile(MARK) };
    let mut seen = 0u64;
    let kept = um.show_as((um.anchor, 0), 0, K64, at as usize, HIDDEN)
        && unsafe { crate::safecopy::copy((&raw mut seen).cast(), at.cast(), 8) }
        && seen == MARK
        && um.reveal(at as usize, K64);
    um.hide(at as usize, K64);
    unsafe { mem::VirtualFree(at, 0, mem::MEM_RELEASE) };
    if kept {
        tracing::info!(
            "lazy pages: the card is shown a mapping of the title's when something it runs reads the memory by address"
        );
    } else {
        tracing::warn!("lazy pages: the driver shows the card every mapping at once; as before");
    }
    kept
}

fn wanted(page: usize) -> bool {
    WANT[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0
}

/// Whether something pointed the card at the page of `at` by address
/// ([`want`]) since its stretch was reserved (for the log).
pub(crate) fn wanted_at(at: usize) -> bool {
    at < SPACE.1 && wanted(at >> 16)
}

fn reveal(page: usize) {
    let seen = TABLE[page].load(Ordering::Acquire);
    if seen & BUSY == 0 && seen & (BOUND | EAGER | SEEN) != BOUND {
        return;
    }
    let entry = lock(page);
    if entry & (BOUND | EAGER | SEEN) != BOUND {
        unlock(page, entry);
        return;
    }
    let shown = get().is_some_and(|um| um.reveal(page << 16, K64));
    unlock(page, if shown { entry | SEEN } else { entry });
    if shown {
        count(SEEN_LATER, 1);
        count(NOW_SEEN, 1);
    } else if COUNTS[NOT_REVEALED].fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{:#x}", page << 16),
            "lazy pages: a page the card is to read could not be shown to it"
        );
    }
}

pub(crate) fn want(at: usize, len: usize) {
    if len == 0 || at >= SPACE.1 {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if WANT[word].load(Ordering::Relaxed) & mask == mask {
            continue;
        }
        let mut new = mask & !WANT[word].fetch_or(mask, Ordering::AcqRel);
        count(WANTED, u64::from(new.count_ones()));
        while new != 0 {
            reveal(word * 64 + new.trailing_zeros() as usize);
            new &= new - 1;
        }
    }
}

pub(crate) fn want_onward(at: usize) {
    if at >= SPACE.1 {
        return;
    }
    let (word, bit) = ((at >> 16) / 64, 1u64 << ((at >> 16) % 64));
    if ONWARD[word].load(Ordering::Relaxed) & bit != 0 {
        return;
    }
    let end = (super::reach(at as u64) as usize).min(at.saturating_add(1 << 30));
    want(at, end.saturating_sub(at).max(CELL - at % CELL));
    ONWARD[word].fetch_or(bit, Ordering::Release);
}

fn marked(at: usize) -> bool {
    let cell = at / CELL;
    CELLS[cell / 64].load(Ordering::Relaxed) & 1 << (cell % 64) != 0
}

fn mark(at: usize, len: usize) {
    for cell in at / CELL..(at + len).div_ceil(CELL) {
        let bit = 1 << (cell % 64);
        if CELLS[cell / 64].load(Ordering::Relaxed) & bit == 0 {
            CELLS[cell / 64].fetch_or(bit, Ordering::Release);
        }
    }
    ACTIVE.store(true, Ordering::Release);
}

fn lock(page: usize) -> u64 {
    let mut spins = 0u32;
    loop {
        let entry = TABLE[page].fetch_or(BUSY, Ordering::AcqRel);
        if entry & BUSY == 0 {
            return entry;
        }
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

fn unlock(page: usize, entry: u64) {
    TABLE[page].store(entry & !BUSY, Ordering::Release);
}

fn kind(entry: u64) -> Kind {
    if entry & EAGER != 0 {
        Kind::Plain
    } else if entry & BOUND != 0 {
        if entry & REAL != 0 {
            Kind::Real
        } else {
            Kind::Pending
        }
    } else if entry & HELD != 0 {
        Kind::Hole
    } else {
        Kind::Plain
    }
}

fn through(entry: u64, at: usize) -> Option<usize> {
    if entry & (BOUND | EAGER) != BOUND {
        return None;
    }
    let window = WINDOWS[(entry >> POOL) as usize & (POOLS - 1)].load(Ordering::Acquire);
    (window != 0).then(|| window + (entry >> INDEX) as usize * K64 + (at & (K64 - 1)))
}

fn entry(at: usize) -> u64 {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return 0;
    }
    TABLE[at >> 16].load(Ordering::Acquire)
}

pub fn state(at: usize) -> Kind {
    kind(entry(at))
}

pub(crate) fn pending(at: usize) -> bool {
    state(at) == Kind::Pending
}

/// For a page never touched by the CPU at this address (pending and not
/// retired), whether the card has already been shown it (`SEEN`); `None` if
/// the CPU touched or retired it, or it is not lazily bound.
pub(super) fn untouched_seen(at: usize) -> Option<bool> {
    let e = entry(at);
    (e & (BOUND | EAGER | REAL | KEPT | ZAPPED) == BOUND).then_some(e & SEEN != 0)
}

pub(crate) fn touches(at: usize, len: usize) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return false;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    (at / CELL..end.div_ceil(CELL))
        .any(|cell| CELLS[cell / 64].load(Ordering::Relaxed) & 1 << (cell % 64) != 0)
}

pub(crate) fn run(at: usize, most: usize) -> (Piece, usize) {
    if most == 0 || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return (Piece::Plain, most);
    }
    let last = at.saturating_add(most).min(SPACE.1);
    if !marked(at) {
        let mut end = (at / CELL + 1) * CELL;
        while end < last && !marked(end) {
            end += CELL;
        }
        return (
            Piece::Plain,
            if end >= SPACE.1 {
                most
            } else {
                most.min(end - at)
            },
        );
    }
    let first = TABLE[at >> 16].load(Ordering::Acquire);
    let mut end = (at | (K64 - 1)) + 1;
    let next = |end: usize| TABLE[end >> 16].load(Ordering::Acquire);
    let piece = match (kind(first), through(first, at)) {
        (Kind::Pending | Kind::Real, Some(window)) => {
            while end < last && through(next(end), end) == Some(window + (end - at)) {
                end += K64;
            }
            Piece::Through(window)
        }
        (Kind::Hole, _) => {
            while end < last && kind(next(end)) == Kind::Hole {
                end += K64;
            }
            Piece::Hole
        }
        _ => {
            while end < last && marked(end) && {
                let e = next(end);
                kind(e) != Kind::Hole && through(e, end).is_none()
            } {
                end += K64;
            }
            Piece::Plain
        }
    };
    (piece, most.min(end - at))
}

pub fn linear(at: usize, len: usize) -> Option<usize> {
    match run(at, len) {
        (Piece::Through(window), n) if n == len && len != 0 => Some(window),
        _ => None,
    }
}

pub(crate) fn there(at: usize, len: usize) -> Option<bool> {
    if !touches(at, len) {
        return None;
    }
    let mut done = 0;
    while done < len {
        match run(at + done, len - done) {
            (Piece::Through(_), n) => done += n,
            (Piece::Hole, _) => return Some(false),
            (Piece::Plain, _) => return None,
        }
    }
    Some(true)
}

pub(crate) fn contiguous(at: usize, most: usize) -> usize {
    match run(at, most) {
        (Piece::Through(_), n) => n,
        _ => 0,
    }
}

pub(crate) fn touched_ahead(pages: u64) {
    count(AHEAD, pages);
}

pub fn bound(at: usize, len: usize) -> bool {
    there(at, len) == Some(true)
}

pub fn bound_run(at: usize, most: usize) -> usize {
    match run(at, most) {
        (Piece::Through(_), n) => {
            let mut done = n;
            while done < most {
                match run(at + done, most - done) {
                    (Piece::Through(_), n) => done += n,
                    _ => break,
                }
            }
            done
        }
        _ => 0,
    }
}

pub fn put(at: usize, data: &[u8]) -> bool {
    data.is_empty() || unsafe { crate::safecopy::copy(at as *mut u8, data.as_ptr(), data.len()) }
}

pub(crate) fn read_through(n: usize) {
    count(READ, n as u64);
}

pub(crate) fn wrote_through(n: usize) {
    count(WRITTEN, n as u64);
}

pub(crate) fn refused() {
    count(REFUSED, 1);
}

fn aligned(at: usize, len: usize) -> bool {
    (at | len) & (K64 - 1) == 0 && len != 0 && inside(at, len)
}

pub fn reserved(at: usize, len: usize) {
    if !aligned(at, len) {
        return;
    }
    mark(at, len);
    for page in at >> 16..(at + len) >> 16 {
        TABLE[page].fetch_or(HELD, Ordering::AcqRel);
    }
}

pub(super) fn released(at: usize, len: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || !aligned(at, len) || !touches(at, len) {
        return;
    }
    let mut left = 0u64;
    for page in at >> 16..(at + len) >> 16 {
        if TABLE[page].load(Ordering::Acquire) & BOUND != 0 {
            left += 1;
            unbind(page << 16, K64);
        }
        TABLE[page].fetch_and(BUSY, Ordering::AcqRel);
        WANT[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
        ONWARD[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
    }
    if left != 0 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            len,
            pages = left,
            "lazy pages: a reservation freed with pages still mapped in it; they were unmapped"
        );
    }
}

pub fn eager(at: usize, len: usize, set: bool) {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 || !inside(at, len) || !touches(at, len) {
        return;
    }
    for page in at >> 16..(at + len).div_ceil(K64) {
        let entry = TABLE[page].load(Ordering::Acquire);
        if set && entry & HELD != 0 && entry & EAGER == 0 {
            TABLE[page].fetch_or(EAGER, Ordering::AcqRel);
        } else if !set && entry & EAGER != 0 {
            TABLE[page].fetch_and(!EAGER, Ordering::AcqRel);
        }
    }
}

pub fn bind(id: u32, offset: u64, len: usize, at: usize) -> Option<bool> {
    if !aligned(at, len) || offset as usize & (K64 - 1) != 0 || id as usize >= POOLS {
        return None;
    }
    let first = at >> 16;
    let was: Vec<u64> = (first..first + (len >> 16)).map(lock).collect();
    if was.iter().any(|e| e & EAGER != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    mark(at, len);
    for (k, &e) in was.iter().enumerate() {
        if e & KEPT != 0 {
            unsafe {
                mem::VirtualFree(
                    (at + k * K64) as *mut c_void,
                    K64,
                    mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                )
            };
        }
    }
    let kind = |k: usize| (was[k] & (BOUND | REAL) == BOUND | REAL, wanted(first + k));
    let mut ok = true;
    let mut hid = false;
    let mut k = 0;
    while k < was.len() {
        let (touched, seen) = kind(k);
        let n = (k..was.len())
            .take_while(|&i| kind(i) == (touched, seen))
            .count();
        let (base, from) = (at + k * K64, offset + (k * K64) as u64);
        let protection = if touched { READ_WRITE } else { 0 } | hidden_unless(seen);
        hid |= protection & HIDDEN != 0;
        let shown = super::map(id, from, n * K64, base, protection);
        if shown {
            count(if seen { SEEN_AT_ONCE } else { NOT_SEEN }, n as u64);
        }
        if !shown {
            super::unalias(base, n * K64);
        }
        for i in 0..n {
            let e = was[k + i];
            let page_at = base + i * K64;
            if touched {
                let mut old = 0;
                unsafe {
                    if shown {
                        mem::VirtualProtect(
                            page_at as *const c_void,
                            K64,
                            mem::PAGE_READWRITE,
                            &mut old,
                        );
                    } else {
                        mem::VirtualFree(
                            page_at as *mut c_void,
                            K64,
                            mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                        );
                    }
                }
            }
            if e & (BOUND | SEEN) == BOUND | SEEN {
                uncount(NOW_SEEN);
            }
            let now = if shown {
                if e & BOUND == 0 {
                    count(NOW_BOUND, 1);
                }
                if seen {
                    count(NOW_SEEN, 1);
                }
                e & (HELD | REAL)
                    | BOUND
                    | if seen { SEEN } else { 0 }
                    | (id as u64) << POOL
                    | ((from >> 16) + i as u64) << INDEX
            } else {
                if e & BOUND != 0 {
                    uncount(NOW_BOUND);
                }
                if touched {
                    uncount(NOW_REAL);
                }
                e & HELD
            };
            unlock(first + k + i, now);
        }
        ok &= shown;
        k += n;
    }
    count(BINDS, was.len() as u64);
    // (A bind that hid pages while `walks_on_title` stopped hiding and
    // showed what was bound: its pages are shown here.)
    if hid && UNHIDDEN.load(Ordering::Acquire) {
        for page in first..first + was.len() {
            if TABLE[page].load(Ordering::Acquire) & (BOUND | EAGER | SEEN) == BOUND {
                reveal(page);
            }
        }
    }
    Some(ok)
}

pub fn unbind(at: usize, len: usize) -> Option<bool> {
    if !aligned(at, len) {
        return None;
    }
    let first = at >> 16;
    let was: Vec<u64> = (first..first + (len >> 16)).map(lock).collect();
    if !was.iter().any(|e| e & BOUND != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    let mut ok = super::unalias(at, len);
    for (k, &e) in was.iter().enumerate() {
        if e & BOUND != 0 {
            uncount(NOW_BOUND);
            count(UNBINDS, 1);
        }
        if e & (BOUND | SEEN) == BOUND | SEEN {
            uncount(NOW_SEEN);
        }
        if e & (BOUND | REAL) == BOUND | REAL {
            uncount(NOW_REAL);
        }
        if e & BOUND != 0 && e & (REAL | KEPT) != 0 {
            ok &= unsafe {
                mem::VirtualFree(
                    (at + k * K64) as *mut c_void,
                    K64,
                    mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                )
            } != 0;
        }
        unlock(first + k, e & (HELD | EAGER));
    }
    Some(ok)
}

fn reserve(base: usize) -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let commit = || unsafe {
        mem::VirtualAlloc2(
            GetCurrentProcess(),
            base as *const c_void,
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT | mem::MEM_REPLACE_PLACEHOLDER,
            mem::PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize
            == base
    };
    commit() || {
        unsafe {
            mem::VirtualFree(
                base as *mut c_void,
                K64,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        };
        commit()
    }
}

/// `HIDDEN` for a page the card has not been shown yet, so it is mapped
/// lazily ([`hiding`]), except with the card's own ray-tracing node test: its
/// walk reads title memory with no fault to reveal a hidden page, so a
/// hidden page reads as zeros and geometry goes black (#33, #38).
fn hidden_unless(seen: bool) -> u32 {
    if seen || !hiding() { 0 } else { HIDDEN }
}

/// What `VICTORY_LAZY_HIDDEN` (upstream issue #451's name) asks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hiding {
    /// Unset: unseen pages are hidden unless the card tests nodes itself,
    /// as before (34e84b4; upstream #451's default too).
    AsBefore,
    /// `=0`: never hidden.
    Never,
    /// `=1`: hidden, and with the card's node test too where that is safe
    /// ([`hidden_safe_with_node_test`]).
    Asked,
    /// `=2`: hidden whatever the node test (upstream #451's `=1`; for
    /// testing: with the walks or card reads below, black geometry).
    Forced,
}

fn hiding_asked() -> Hiding {
    static ASKED: std::sync::OnceLock<Hiding> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| match std::env::var("VICTORY_LAZY_HIDDEN").as_deref().map(str::trim) {
        Ok("0") => Hiding::Never,
        Ok("1") => Hiding::Asked,
        Ok("2") => Hiding::Forced,
        _ => Hiding::AsBefore,
    })
}

/// With the card's own node test, nothing the card runs reads title memory
/// by address without our knowing ([`want`]) when:
/// - hardware ray tracing is on and lifts the traversal loops: the walks
///   are `RayQuery`s over host structures, whose builds read their inputs
///   through `crate::shadow::find` (which wants them); a program that keeps
///   a loop on the walk turns hiding off and shows every page
///   ([`walks_on_title`]);
/// - and the walkers' reads by address are not card reads
///   (`VICTORY_BVH_CARD_READS`): those are made of every read by address of
///   a program that has node tests, lifted or not, and read the card's
///   mapping of title memory with no fault note, so a hidden page reads as
///   zeros. Without them such reads look in the directory of copies, as
///   they do without the node test, where hiding has always been on.
fn hidden_safe_with_node_test() -> bool {
    crate::hwrt::requested() && victory_shader::emit::hw_rt_lift() && !victory_shader::emit::card_reads()
}

/// A program kept a traversal loop on the walk with pages hidden from the
/// card's node test: hidden no more ([`walks_on_title`]).
static UNHIDDEN: AtomicBool = AtomicBool::new(false);

/// Whether a page bound now that the card was not pointed at is hidden
/// from it (`HIDDEN`; shown when something points the card at it,
/// [`reveal`]).
fn hiding() -> bool {
    let card_tests = victory_shader::emit::host_bvh();
    let asked = hiding_asked();
    let on = match asked {
        Hiding::AsBefore => !card_tests,
        Hiding::Never => false,
        Hiding::Forced => true,
        Hiding::Asked => !card_tests || (hidden_safe_with_node_test() && !UNHIDDEN.load(Ordering::Relaxed)),
    };
    if asked != Hiding::AsBefore {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            let why = match asked {
                Hiding::Never => "never: VICTORY_LAZY_HIDDEN=0",
                Hiding::Forced => "forced: VICTORY_LAZY_HIDDEN=2, whatever the card's node test",
                _ if !card_tests => "the card does not test nodes itself",
                _ if on => "the card tests nodes, but hardware ray tracing lifts the walks and card reads are off",
                _ if !crate::hwrt::requested() || !victory_shader::emit::hw_rt_lift() => {
                    "not: the card tests nodes over title memory (no hardware ray tracing to lift the walks)"
                }
                _ => "not: the card tests nodes and VICTORY_BVH_CARD_READS=1 reads title memory with no fault note",
            };
            if on || asked == Hiding::Never {
                tracing::info!(on, "lazy pages: pages the card was not pointed at are hidden from it ({why})");
            } else {
                tracing::warn!(on, "lazy pages: VICTORY_LAZY_HIDDEN=1 asked to hide pages from the card, {why}");
            }
        });
    }
    on
}

/// `crate::hwrt::note_program`: a program keeps `walks` traversal loops on
/// the walk. With pages hidden from the card's node test
/// (`VICTORY_LAZY_HIDDEN=1`) that walk would read zeros where it reads a
/// hidden page: hiding stops, and every page bound and hidden is shown
/// before the program can run.
pub(crate) fn walks_on_title(walks: u32) {
    if walks == 0
        || hiding_asked() != Hiding::Asked
        || !victory_shader::emit::host_bvh()
        || UNHIDDEN.swap(true, Ordering::AcqRel)
    {
        return;
    }
    let shown = reveal_all();
    tracing::error!(
        walks,
        shown,
        "lazy pages: a program walks the title's structures with the card's node test (a loop not lifted): pages are \
         hidden from the card no more, and the hidden ones were shown (VICTORY_LAZY_HIDDEN=1 off in effect)"
    );
}

/// Shows the card every page bound and not shown yet; how many.
fn reveal_all() -> u64 {
    let mut shown = 0;
    for cell in 0..SPACE.1 / CELL {
        if CELLS[cell / 64].load(Ordering::Acquire) & 1 << (cell % 64) == 0 {
            continue;
        }
        for page in cell * CELL >> 16..(cell + 1) * CELL >> 16 {
            if TABLE[page].load(Ordering::Acquire) & (BOUND | EAGER | SEEN) == BOUND {
                reveal(page);
                shown += 1;
            }
        }
    }
    shown
}

fn make(entry: u64, base: usize) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let id = (entry >> POOL) as usize & (POOLS - 1);
    let memory = um
        .state()
        .pools
        .get(id)
        .and_then(|pool| pool.as_ref())
        .map(|pool| (pool.memory, if pool.paged { pool.window } else { 0 }));
    let Some(memory) = memory else {
        return false;
    };
    if !reserve(base) {
        return false;
    }
    let protection = READ_WRITE | hidden_unless(entry & SEEN != 0);
    if !um.show_as(memory, (entry >> INDEX) * K64 as u64, K64, base, protection) {
        unsafe {
            mem::VirtualFree(
                base as *mut c_void,
                K64,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        };
        return false;
    }
    let mut old = 0;
    unsafe { mem::VirtualProtect(base as *const c_void, K64, mem::PAGE_READWRITE, &mut old) };
    true
}

/// `VICTORY_UM_POOL_LOCKS=1` (upstream #392, off by default): a residency
/// pass holds the moving lock of only the pools it migrates, so a first
/// touch of a page of another pool (`materialize`) does not wait for it, and
/// a closing pool's ID is not given to a new pool until its backing is
/// freed (`um::close_pool`). Off: one lock for every pool (`MOVING[0]`),
/// and no ID is held back, as before. Always on in tests.
pub(super) fn pool_locks_on() -> bool {
    #[cfg(test)]
    {
        true
    }
    #[cfg(not(test))]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = crate::switch::on("VICTORY_UM_POOL_LOCKS");
            if on {
                tracing::info!(
                    "lazy pages: residency moves lock only the pools they move (upstream #392, VICTORY_UM_POOL_LOCKS=1)"
                );
            }
            on
        })
    }
}

/// The moving lock a page of pool `id` waits on, with its place in
/// `MOVING`: its own with [`pool_locks_on`] (none past the pools residency
/// moves), else the one of every pool.
fn moving_lock(id: usize) -> Option<(usize, &'static RwLock<()>)> {
    if pool_locks_on() {
        MOVING.get(id).map(|lock| (id, lock))
    } else {
        Some((0, &MOVING[0]))
    }
}

pub(super) fn moving(
    pools: &[bool; super::residency::MOST_POOLS],
) -> Vec<std::sync::RwLockWriteGuard<'static, ()>> {
    if !pool_locks_on() {
        return vec![MOVING[0].write().unwrap_or_else(|e| e.into_inner())];
    }
    // Take each participating pool once, in ID order, even when it has several runs.
    MOVING
        .iter()
        .zip(pools)
        .filter(|(_, included)| **included)
        .map(|(lock, _)| lock.write().unwrap_or_else(|e| e.into_inner()))
        .collect()
}

pub(crate) fn materialize(at: usize) -> bool {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let page = at >> 16;
    let mut still = None;
    let (entry, kept) = loop {
        let entry = lock(page);
        if entry & (BOUND | EAGER) != BOUND {
            unlock(page, entry);
            return false;
        }
        if entry & REAL != 0 {
            unlock(page, entry);
            return true;
        }
        let kept = entry & KEPT != 0;
        let id = (entry >> POOL) as usize & (POOLS - 1);
        let waits_on = moving_lock(id);
        // bind() may have replaced this mapping while we waited without the page lock.
        if still.as_ref().is_some_and(|(held, _)| Some(*held) != waits_on.map(|(place, _)| place)) {
            drop(still.take());
        }
        let Some((held_at, moving)) = waits_on else {
            break (entry, kept);
        };
        if (kept && entry & ZAPPED == 0) || still.is_some() {
            break (entry, kept);
        }
        unlock(page, entry);
        #[cfg(all(test, windows))]
        let start = moving_bench::before_read(id);
        still = Some((held_at, moving.read().unwrap_or_else(|e| e.into_inner())));
        #[cfg(all(test, windows))]
        moving_bench::after_read(start);
    };
    let made = if kept {
        let mut old = 0;
        unsafe {
            mem::VirtualProtect(
                (page << 16) as *const c_void,
                K64,
                mem::PAGE_READWRITE,
                &mut old,
            ) != 0
        }
    } else {
        make(entry, page << 16)
    };
    if made && (!kept || entry & ZAPPED != 0 || still.is_some()) {
        unsafe { ((page << 16) as *const u8).read_volatile() };
    }
    unlock(
        page,
        if made {
            (entry | REAL) & !(KEPT | ZAPPED)
        } else {
            entry
        },
    );
    if made {
        count(NOW_REAL, 1);
        super::residency::touched(at);
    } else if COUNTS[NOT_MADE].fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            error = %std::io::Error::last_os_error(),
            "lazy pages: a page the title touched could not be mapped at its address"
        );
    }
    made
}

pub(crate) fn retire(at: usize) -> bool {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let page = at >> 16;
    let entry = lock(page);
    if entry & (BOUND | REAL | EAGER) != BOUND | REAL {
        unlock(page, entry);
        return false;
    }
    TABLE[page].store((entry & !REAL) | KEPT | BUSY, Ordering::Release);
    let mut old = 0;
    let kept = unsafe {
        mem::VirtualProtect(
            (page << 16) as *const c_void,
            K64,
            mem::PAGE_NOACCESS,
            &mut old,
        )
    } != 0;
    unlock(page, if kept { (entry & !REAL) | KEPT } else { entry });
    if kept {
        uncount(NOW_REAL);
        count(RETIRED, 1);
    }
    kept
}

pub(super) fn moves(at: usize) {
    if at >= SPACE.1 {
        return;
    }
    let page = at >> 16;
    let entry = lock(page);
    unlock(
        page,
        if entry & (BOUND | KEPT) == BOUND | KEPT {
            entry | ZAPPED
        } else {
            entry
        },
    );
}

pub(crate) fn each_pending(at: usize, len: usize, mut f: impl FnMut(usize)) {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let mut page = at & !(K64 - 1);
    while page < end {
        if !marked(page) {
            page = (page / CELL + 1) * CELL;
            continue;
        }
        if kind(TABLE[page >> 16].load(Ordering::Acquire)) == Kind::Pending {
            f(page);
        }
        page += K64;
    }
}

pub(crate) fn for_kernel(n: u64) {
    count(FOR_KERNEL, n);
}

fn image() -> (usize, usize) {
    static RANGE: OnceLock<(usize, usize)> = OnceLock::new();
    *RANGE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        if base == 0 {
            return (0, 0);
        }
        let size = unsafe {
            let header = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
            ((header + 0x50) as *const u32).read_unaligned() as usize
        };
        (base, base + size)
    })
}

pub(crate) fn touched(rip: usize) {
    let (base, end) = image();
    let ours = (base..end).contains(&rip);
    count(if ours { BY_US } else { BY_TITLE }, 1);
    if rip == 0 {
        return;
    }
    let key = if ours { rip - base } else { rip | 1 << 63 };
    for probe in 0..SITES {
        let slot = ((key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) + probe) % SITES;
        let held = SITE[slot]
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
            .unwrap_or_else(|held| held);
        if held == 0 || held == key {
            SITE_HITS[slot].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

pub(super) fn pool_opened(id: usize, window: usize, bytes: u64) {
    if id < POOLS {
        SIZES[id].store(bytes, Ordering::Release);
        WINDOWS[id].store(window, Ordering::Release);
    }
}

pub(super) struct Closed(#[allow(dead_code)] Option<std::sync::RwLockWriteGuard<'static, ()>>);

pub(super) fn pool_closing(id: usize) -> Closed {
    if id >= POOLS {
        return Closed(None);
    }
    WINDOWS[id].store(0, Ordering::Release);
    SIZES[id].store(0, Ordering::Release);
    if WARMED[id].swap(0, Ordering::AcqRel) == 0 {
        return Closed(None);
    }
    Closed(Some(WARMING.write().unwrap_or_else(|e| e.into_inner())))
}

pub fn warm_pool(id: u32) {
    const STEP: usize = 256;
    static TURN: AtomicU64 = AtomicU64::new(1);
    let id = id as usize;
    if id >= POOLS {
        return;
    }
    let (window, bytes) = (
        WINDOWS[id].load(Ordering::Acquire),
        SIZES[id].load(Ordering::Acquire) as usize,
    );
    if window == 0 || bytes == 0 {
        return;
    }
    let turn = TURN.fetch_add(1, Ordering::Relaxed);
    WARMED[id].store(turn, Ordering::Release);
    let spawned = std::thread::Builder::new()
        .name("pool warm".into())
        .spawn(move || {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            };
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            let started = crate::clock::Instant::now();
            let mut at = 0;
            while at < bytes {
                let warming = WARMING.read().unwrap_or_else(|e| e.into_inner());
                if WARMED[id].load(Ordering::Acquire) != turn {
                    return;
                }
                let end = (at + STEP * K64).min(bytes);
                while at < end {
                    unsafe { ((window + at) as *const u8).read_volatile() };
                    at += K64;
                }
                drop(warming);
            }
            count(WARM, (bytes >> 20) as u64);
            tracing::info!(
                id,
                mb = bytes >> 20,
                ms = started.elapsed().as_millis() as u64,
                "lazy pages: a pool's window touched whole, ahead of its first use"
            );
        });
    if spawned.is_err() {
        WARMED[id].store(0, Ordering::Release);
    }
}

pub(super) fn line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let mut sites: Vec<(u64, usize)> = SITE
        .iter()
        .zip(&SITE_HITS)
        .map(|(site, hits)| (hits.load(Ordering::Relaxed), site.load(Ordering::Relaxed)))
        .filter(|&(hits, site)| hits != 0 && site != 0)
        .collect();
    sites.sort_unstable_by(|a, b| b.cmp(a));
    let mut from = String::new();
    for (hits, site) in sites.into_iter().take(12) {
        if site >> 63 != 0 {
            let _ = write!(from, " title {:#x}={hits}", site & !(1 << 63));
        } else {
            let _ = write!(from, " exe+{site:#x}={hits}");
        }
    }
    let card = format!(
        "; {} of the mapped shown to the card, since the start {} at once, {} not, {} of those when first read",
        n[NOW_SEEN], n[SEEN_AT_ONCE], n[NOT_SEEN], n[SEEN_LATER]
    );
    // (Every page mapped is shown to the card but where unseen ones are
    // hidden: then only those something pointed the card at. Each is a page
    // the driver makes; upstream issue #451.)
    let hidden = hiding();
    let shown = if hidden { n[NOW_SEEN] } else { n[NOW_BOUND] };
    let card = format!(
        "{card}; page BOs shown to the card now {shown} ({} MiB; unseen pages hidden: {}), of them asked for by the \
         card {} ({} MiB); pages asked for by the card since the start {}",
        shown * K64 as u64 >> 20,
        if hidden { "yes" } else { "no" },
        n[NOW_SEEN],
        n[NOW_SEEN] * K64 as u64 >> 20,
        n[WANTED],
    );
    Some(format!(
        "lazy pages: {} mapped in the table, {} of them at the title's address{card}; since the start {} mappings and {} unmappings, {} pages touched by the title, {} by us, {} beside those, {} for the kernel ({} failed); {} MiB read and {} MiB written through pool windows, {} copies stopped at an unmapped page; {} MiB of windows touched ahead; touched from:{from}",
        n[NOW_BOUND],
        n[NOW_REAL],
        n[BINDS],
        n[UNBINDS],
        n[BY_TITLE],
        n[BY_US],
        n[AHEAD],
        n[FOR_KERNEL],
        n[NOT_MADE],
        n[READ] >> 20,
        n[WRITTEN] >> 20,
        n[REFUSED],
        n[WARM]
    ))
}

#[cfg(all(test, windows))]
mod moving_bench {
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    thread_local! {
        static LOCK_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
        static READ_ATTEMPT: std::cell::RefCell<Option<std::sync::mpsc::Sender<usize>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_read(id: usize) -> Option<Instant> {
        READ_ATTEMPT.with_borrow(|tx| {
            if let Some(tx) = tx {
                tx.send(id).unwrap();
            }
        });
        LOCK_WAIT.get().map(|_| Instant::now())
    }

    pub(super) fn after_read(start: Option<Instant>) {
        if let Some(start) = start {
            LOCK_WAIT.set(Some(start.elapsed()));
        }
    }

    struct View(usize);

    impl Drop for View {
        fn drop(&mut self) {
            unlock(self.0 / K64, 0);
            unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: self.0 as _ }) };
        }
    }

    fn views<const N: usize>() -> [View; N] {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        let section = unsafe {
            mem::CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE,
                0,
                K64 as u32,
                std::ptr::null(),
            )
        };
        assert!(!section.is_null());
        let views = std::array::from_fn(|_| {
            (1..=7)
                .find_map(|i| {
                    let address = i * (16usize << 30);
                    let view = unsafe {
                        mem::MapViewOfFileEx(
                            section,
                            mem::FILE_MAP_ALL_ACCESS,
                            0,
                            0,
                            K64,
                            address as _,
                        )
                    };
                    (!view.Value.is_null()).then(|| View(view.Value as usize))
                })
                .expect("a free address in title space")
        });
        unsafe { CloseHandle(section) };
        views
    }

    #[test]
    #[ignore = "run alone; rebinds a test address while materialize is waiting"]
    fn materialize_rechecks_pool_after_rebind() {
        let [view] = views();
        let at = view.0;
        const OLD: usize = 3;
        const NEW: usize = 4;
        let entry = |id| BOUND | KEPT | ZAPPED | (id as u64) << POOL;
        let timeout = Duration::from_secs(5);
        assert!(!ACTIVE.swap(true, Ordering::AcqRel));
        unlock(at / K64, entry(OLD));
        std::thread::scope(|scope| {
            let old = MOVING[OLD].write().unwrap();
            let new = MOVING[NEW].write().unwrap();
            let (attempt, observed) = std::sync::mpsc::channel();
            let reader = scope.spawn(move || {
                READ_ATTEMPT.replace(Some(attempt));
                materialize(at)
            });
            assert_eq!(observed.recv_timeout(timeout).unwrap(), OLD);
            assert_eq!(lock(at / K64), entry(OLD));
            unlock(at / K64, entry(NEW));
            drop(old);
            assert_eq!(observed.recv_timeout(timeout).unwrap(), NEW);
            assert_eq!(TABLE[at / K64].load(Ordering::Acquire), entry(NEW));
            drop(new);
            assert!(reader.join().unwrap());
        });
        assert_eq!(
            TABLE[at / K64].load(Ordering::Acquire),
            BOUND | REAL | (NEW as u64) << POOL
        );
        uncount(NOW_REAL);
        ACTIVE.store(false, Ordering::Release);
    }

    #[test]
    #[ignore = "run alone; closes and reuses a physical pool during a pending fault"]
    fn materialize_during_pool_close_and_reuse() {
        const ID: usize = 3;
        const OLD: u32 = 0xdecade;
        const NEW: u32 = 0xcafe;
        const WRITTEN: u32 = 0x1234;
        let entry = BOUND | KEPT | ZAPPED | (ID as u64) << POOL;
        use crate::um::tests::test_pool;
        assert!(
            !ACTIVE.swap(true, Ordering::AcqRel),
            "run in an isolated test process"
        );
        for reopen in [false, true] {
            let state = Mutex::new(State::default());
            let [view, old_alias] = views();
            let [rival] = views();
            let at = view.0;
            let page = at / K64;
            // Keep lower slots occupied. The old and replacement pools use the same
            // ID, title address, physical offset and entry bits, but distinct sections.
            for id in 0..ID {
                assert_eq!(state.lock().unwrap().insert_pool(test_pool(0)), id);
            }
            assert_eq!(
                state.lock().unwrap().insert_pool(test_pool(old_alias.0)),
                ID
            );
            pool_opened(ID, old_alias.0, K64 as u64);
            unsafe { (old_alias.0 as *mut u32).write_volatile(OLD) };
            unlock(page, entry);
            std::thread::scope(|scope| {
                let writer = MOVING[ID].write().unwrap();
                let (send, attempted) = std::sync::mpsc::channel();
                let reader = scope.spawn(move || {
                    READ_ATTEMPT.replace(Some(send));
                    materialize(at).then(|| unsafe {
                        let found = (at as *const u32).read_volatile();
                        (at as *mut u32).write_volatile(WRITTEN);
                        found
                    })
                });
                assert_eq!(attempted.recv_timeout(Duration::from_secs(5)).unwrap(), ID);
                drop(view); // Remove both the title mapping and the synthetic lazy entry.
                close_pool(&state, ID, |_| {
                    // Run another allocator while the old pool's destructor is active.
                    let other = state.lock().unwrap().insert_pool(test_pool(rival.0));
                    pool_opened(other, rival.0, K64 as u64);
                    drop(pool_closing(ID));
                    assert_eq!(WINDOWS[other].load(Ordering::Acquire), rival.0);
                    assert_ne!(other, ID);
                    drop(pool_closing(other));
                });
                let replacement = reopen.then(|| {
                    let [new_view, alias] = views();
                    assert_eq!(new_view.0, at);
                    assert_eq!(state.lock().unwrap().insert_pool(test_pool(alias.0)), ID);
                    pool_opened(ID, alias.0, K64 as u64);
                    unsafe { (alias.0 as *mut u32).write_volatile(NEW) };
                    let mut old = 0;
                    assert_ne!(
                        unsafe { mem::VirtualProtect(at as _, K64, mem::PAGE_NOACCESS, &mut old) },
                        0
                    );
                    unlock(page, entry);
                    (new_view, alias)
                });
                drop(writer);
                assert_eq!(reader.join().unwrap(), reopen.then_some(NEW));
                assert_eq!(unsafe { (old_alias.0 as *const u32).read_volatile() }, OLD);
                if let Some((_view, alias)) = replacement {
                    assert_eq!(unsafe { (alias.0 as *const u32).read_volatile() }, WRITTEN);
                    uncount(NOW_REAL);
                    drop(pool_closing(ID));
                }
            });
        }
        ACTIVE.store(false, Ordering::Release);
    }

    #[test]
    #[ignore = "run alone; exercises lazy materialization with synthetic Windows RAM"]
    fn materialize_while_batch_holds_moving() {
        const SAMPLES: usize = 240;
        const A: usize = 3;
        const B: usize = 4;
        assert!(
            !ACTIVE.swap(true, Ordering::AcqRel),
            "run in an isolated test process"
        );
        let [writer, alias] = views();
        let [independent] = views();
        let writer_at = writer.0;
        let (request, work) = sync_channel::<(Duration, u32)>(0);
        let (ready, acquired) = sync_channel::<()>(0);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut pools = [false; super::super::residency::MOST_POOLS];
                pools[A] = true;
                while let Ok((hold, marker)) = work.recv() {
                    let guard = moving(&pools);
                    if ready.send(()).is_err() {
                        return;
                    }
                    let start = Instant::now();
                    while start.elapsed() < hold {
                        std::hint::spin_loop();
                    }
                    unsafe { &*((writer_at + 64) as *const AtomicU32) }
                        .store(marker, Ordering::Release);
                    drop(guard);
                }
            });
            for (label, id, zapped, hold_us) in [
                ("idle", B, true, 0),
                ("independent 100us", B, true, 100),
                ("independent 500us", B, true, 500),
                ("independent 2000us", B, true, 2000),
                ("alias 2000us", A, true, 2000),
                ("kept independent 2000us", B, false, 2000),
            ] {
                let at = if id == A { alias.0 } else { independent.0 };
                let pool_bits = (id as u64) << POOL;
                let state = pool_bits | BOUND | KEPT | if zapped { ZAPPED } else { 0 };
                let mut total = Vec::with_capacity(SAMPLES);
                let mut lock = Vec::with_capacity(SAMPLES);
                for i in 0..SAMPLES + 12 {
                    let mut old = 0;
                    let guarded = unsafe {
                        mem::VirtualProtect(at as *const c_void, K64, mem::PAGE_NOACCESS, &mut old)
                    };
                    assert_ne!(guarded, 0);
                    TABLE[at / K64].store(state, Ordering::Release);
                    let marker = i as u32 + 1;
                    if hold_us != 0 {
                        request
                            .send((Duration::from_micros(hold_us), marker))
                            .unwrap();
                        acquired.recv().unwrap();
                    }
                    LOCK_WAIT.set(Some(Duration::ZERO));
                    let start = Instant::now();
                    let made = materialize(at);
                    let duration = start.elapsed();
                    let wait = LOCK_WAIT.replace(None).unwrap();
                    assert!(made);
                    assert_eq!(
                        TABLE[at / K64].load(Ordering::Acquire),
                        pool_bits | BOUND | REAL
                    );
                    if id == A {
                        assert_eq!(
                            unsafe { &*((at + 64) as *const AtomicU32) }.load(Ordering::Acquire),
                            marker
                        );
                    }
                    uncount(NOW_REAL);
                    if i >= 12 {
                        total.push(duration);
                        lock.push(wait);
                    }
                }
                total.sort_unstable();
                lock.sort_unstable();
                let ms = |d: Duration| d.as_secs_f64() * 1000.0;
                let percentile = |values: &[Duration], percent: usize| {
                    ms(values[(values.len() * percent).div_ceil(100) - 1])
                };
                println!(
                    "{label}: total p50={:.6} p99={:.6} ms; lock p50={:.6} p99={:.6} ms ({SAMPLES} samples)",
                    percentile(&total, 50),
                    percentile(&total, 99),
                    percentile(&lock, 50),
                    percentile(&lock, 99),
                );
            }
            drop(request);
        });
        ACTIVE.store(false, Ordering::Release);
    }
}
