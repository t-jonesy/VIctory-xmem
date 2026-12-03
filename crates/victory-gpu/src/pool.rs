//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders pick by
//! index (`draw.rs` `heap_textures`) got through 350-500 of the 24,000 queued
//! when the world loads in each of its 250 ms turns, some forty seconds of a
//! world without its textures.
//!
//! A piece given back is used again only once the card is through with it,
//! and by then no list names it (the owners' rule, as for allocations of
//! their own): a texture's piece comes back when the last reference to the
//! host texture goes (an object of ours the texture holds says so), a
//! staging buffer's when the last list that recorded its copy is reset.
//!
//! Through with it is said by the clock ([`REST`]: staging buffers, and a
//! card that is not running), and for a texture's piece by the fence: every
//! submission that may still read it finished [`FENCE_LAG`] submissions ago
//! ([`Pool::by_fence`]). By the clock alone, a texture let go to give its
//! block back was no one's to use for five seconds and its block could not
//! go back either: new textures went into new blocks, the card filled, more
//! was let go and made again (a 16 GB card at 94 % on Boat and Prison: 1,325
//! passes without room, 14,721 copies made again).

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`AHEAD`]: of more than one).
pub(crate) const BLOCK: u64 = 64 << 20;
/// Blocks with nothing in them that are kept even under high VRAM pressure
/// (overflow blocks are retired asynchronously via host::retire()).
const SPARE: usize = 2;
const SPARE_WITH_ROOM: usize = 6;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 2;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_WITH_ROOM`] below 80 %, else [`SPARE`].
/// Always reclaims idle empty blocks once a second, retiring GPU heaps
/// asynchronously via `host::retire`, and makes the pieces the card is
/// through with free ([`Pool::by_fence`]), so that blocks the sweep emptied
/// go back in the two frames the card takes, not five seconds later.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let limit = spares(memory);
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    let finished = crate::host::submissions().1;
    let dropped_tex = if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true, finished)
    } else {
        Vec::new()
    };
    for block in dropped_tex {
        let_go(block);
    }
    let dropped_stg = if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = limit;
        // The card's memory is not theirs: they rest by the clock alone.
        pool.reclaim(tick, staging_limit, true, 0)
    } else {
        Vec::new()
    };
    for block in dropped_stg {
        crate::host::retire(block);
    }
}

fn spares(memory: Option<[u64; 4]>) -> usize {
    let kept = crate::resource::targets_room_kept();
    match memory {
        Some([budget, used, ..]) if u128::from(used + kept) * 100 < u128::from(budget) * 80 => {
            SPARE_WITH_ROOM
        }
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again by the clock alone
/// (5 s gives multi-frame in-flight GPU work and deferred command lists
/// ample time to drain before a heap piece is reused or a 64 MiB heap block
/// is retired). All that a staging buffer waits for; a texture's piece does
/// not wait for it once the card is through with the piece
/// ([`Pool::by_fence`]).
const REST: u64 = 5000;

/// How many submissions must have finished after the newest one that may
/// name what a piece held, before the piece is used again by the fence
/// ([`Pool::by_fence`]): as `host::BURY_LAG`, about two frames, for the
/// same reasons (lists recorded and not yet sent; threads that overtake
/// each other), and what `host::retire` waits before it lets go of what it
/// holds.
const FENCE_LAG: u64 = 128;

fn now() -> u64 {
    crate::host::now_ms()
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken.
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
const AHEAD: usize = 2;

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe {
        started: 0,
        finished: 0,
        ahead: 0,
    };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe {
            started,
            finished,
            ahead: AHEAD.min(SPARES.load(Ordering::Relaxed)),
        }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>, Option<(u64, u64)>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]), None)
    }

    /// The tightest place for `len` bytes at a multiple of `align`: the free
    /// range with the least left over, the lowest such on a tie; an exact
    /// fit ends the look. The lowest place that fit cut small pieces from a
    /// block's big ranges while its small holes stayed, so big textures
    /// found no range and a block's holes seldom joined into a whole block
    /// to give back (foxhound b90bb90: 1.1 to 1.9 GB free in blocks while
    /// new textures went without).
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let mut best: Option<(u64, u64, u64, u64)> = None;
        for (&start, &size) in &self.0 {
            let at = start.next_multiple_of(align);
            if at + len > start + size {
                continue;
            }
            let left = start + size - at - len;
            // Ascending starts: a strict less keeps the lowest on a tie.
            if best.is_none_or(|(least, ..)| left < least) {
                best = Some((left, start, size, at));
            }
            if left == 0 {
                break;
            }
        }
        let (_, start, size, at) = best?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        if let Some((align, max)) = &mut self.1 {
            *max = (*max).max((start + len).saturating_sub(start.next_multiple_of(*align)));
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

impl Piece {
    pub(crate) fn block(&self) -> usize {
        self.block
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.len
    }
}

/// A piece given back: when it has rested by the clock, and from which
/// finished submission on the card is through with it ([`Pool::by_fence`]).
#[derive(Clone, Copy)]
struct Resting {
    rested_at: u64,
    free_from: u64,
    piece: Piece,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
    out: u64,
    leaving: u64,
    draining: bool,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, in the order they came ([`Resting`]).
    resting: VecDeque<Resting>,
    /// The least [`Resting::free_from`] of those (`u64::MAX`: none): nothing
    /// is looked for before the card has finished that many.
    least: u64,
    /// Bytes of those pieces: free in their blocks only once free
    /// ([`Pool::rested_now`], [`Pool::by_fence`]).
    resting_bytes: u64,
    /// Whether pieces the card is through with are used again before they
    /// rested ([`Pool::by_fence`]): the pool of textures, not that of
    /// staging buffers, which are the PC's memory.
    fenced: bool,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    /// No new block is asked for before this time after one was refused
    /// ([`Pool::grow`]).
    retry_growth_at: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize, fenced: bool) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            least: u64::MAX,
            resting_bytes: 0,
            fenced,
            spare: 0,
            most,
            retry_growth_at: 0,
        }
    }

    /// [`Pool::take_piece`] by the clock alone ([`Ripe::ALL`]), growing.
    #[cfg(test)]
    fn take(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        make: impl FnMut() -> Option<B>,
    ) -> (Option<(Piece, B, bool)>, Vec<B>) {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// [`Pool::take_piece`] from a block that is ripe, growing: `make` makes
    /// one ahead too, when few are empty.
    #[cfg(test)]
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        make: impl FnMut() -> Option<B>,
    ) -> (Option<(Piece, B, bool)>, Vec<B>) {
        self.take_piece(len, align, now, ripe, true, make)
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room
    /// and `grow` says so. With them the blocks that went empty past the
    /// spares ([`Pool::rested`]): the caller's to retire, never dropped
    /// where they stand.
    fn take_piece(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        grow: bool,
        mut make: impl FnMut() -> Option<B>,
    ) -> (Option<(Piece, B, bool)>, Vec<B>) {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return (None, Vec::new());
        }
        let mut dropped = self.rested(now);
        let ready = |block: &Block<B>| ripe.is(block) && (grow || block.made <= ripe.finished);
        let mut found = self.kept(len, align, ready);
        if found.is_none()
            && self.by_fence(ripe.finished)
        {
            // For want of room, what the card is through with is used again
            // now ([`Pool::by_fence`]): not a block being emptied, nor a new
            // one. (A block made whole goes unless it is one of the spares.)
            dropped.extend(self.spares(SPARES.load(Ordering::Relaxed), true));
            found = self.kept(len, align, ready);
        }
        if found.is_none() {
            found = self.emptying(len, align, ready);
        }
        if grow && found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| Some((b.as_ref()?.made, i)))
                .collect();
            unripe.sort_unstable();
            found = unripe
                .into_iter()
                .find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        let (i, start) = match found {
            Some(found) => found,
            None if !grow => return (None, dropped),
            None => {
                let Some(memory) = self.grow(now, &mut make) else {
                    return (None, dropped);
                };
                let i = self.add(memory, ripe.started);
                let Some(start) = self.blocks[i].as_mut().and_then(|b| b.free.take(len, align))
                else {
                    return (None, dropped);
                };
                (i, start)
            }
        };
        if grow && ripe.ahead > 0 {
            if self.blocks[i]
                .as_ref()
                .is_some_and(|block| !ripe.is(block))
            {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!(
                        "textures cut from blocks made while lists ran that still run: {n}"
                    );
                }
            }
            let empty = self
                .blocks
                .iter()
                .flatten()
                .filter(|b| b.free.whole(BLOCK))
                .count();
            if empty < ripe.ahead
                && let Some(memory) = self.grow(now, &mut make)
            {
                self.add(memory, ripe.started);
            }
        }
        let Some(block) = self.blocks[i].as_mut() else {
            return (None, dropped);
        };
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        block.out += len;
        if std::mem::take(&mut block.draining) {
            REFILLED.fetch_add(1, Ordering::Relaxed);
        }
        (
            Some((
                Piece {
                    block: i,
                    start,
                    len,
                },
                block.memory.clone(),
                again,
            )),
            dropped,
        )
    }

    /// A place for `len` bytes in a block `ready` says may be cut, of those
    /// not being emptied: the lowest that has room.
    fn kept(
        &mut self,
        len: u64,
        align: u64,
        ready: impl Fn(&Block<B>) -> bool,
    ) -> Option<(usize, u64)> {
        self.blocks.iter_mut().enumerate().find_map(|(i, block)| {
            let block = block.as_mut().filter(|b| !b.draining && ready(b))?;
            Some((i, block.free.take(len, align)?))
        })
    }

    /// The same of the blocks being emptied, the one with the least staying
    /// in it first: for want of a block that stays.
    fn emptying(
        &mut self,
        len: u64,
        align: u64,
        ready: impl Fn(&Block<B>) -> bool,
    ) -> Option<(usize, u64)> {
        let mut draining: Vec<(std::cmp::Reverse<u64>, usize)> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let b = b.as_ref().filter(|b| b.draining && ready(b))?;
                Some((std::cmp::Reverse(b.out.saturating_sub(b.leaving)), i))
            })
            .collect();
        draining.sort_unstable();
        draining
            .into_iter()
            .find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)))
    }

    /// A new block from `make`, unless one was refused less than 500 ms ago
    /// (codec-d/cool_fox 08e4574d: a refused 64 MiB block is not asked for
    /// again for each small texture; the blocks there are still used).
    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block {
            memory,
            free: Ranges::new(BLOCK),
            used_to: 0,
            made,
            since: crate::host::now_ms(),
            out: 0,
            leaving: 0,
            draining: false,
        });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        let begun = crate::host::submissions().0 + crate::queue::queued();
        self.give_at(piece, now, begun);
    }

    /// [`Pool::give`]; `begun` is the newest submission that may name what
    /// the piece held: those begun, and those the title made that the host
    /// has not (as `host::retire` counts it). That nothing else does is the
    /// owners' rule, by which the piece came back.
    fn give_at(&mut self, piece: Piece, now: u64, begun: u64) {
        if let Some(block) = self.blocks[piece.block].as_mut() {
            block.out = block.out.saturating_sub(piece.len);
        }
        self.resting_bytes += piece.len;
        let free_from = begun.saturating_add(FENCE_LAG);
        self.least = self.least.min(free_from);
        self.resting.push_back(Resting {
            rested_at: now + REST,
            free_from,
            piece,
        });
    }

    /// [`Pool::reclaim`] by the clock alone: makes the pieces that rested
    /// long enough free, and returns empty blocks past [`SPARES`] so the
    /// caller can retire them after unlocking. (What the card is through
    /// with is looked for only for want of room, [`Pool::take_piece`]: a
    /// look is a walk of all that rests.)
    fn rested(&mut self, now: u64) -> Vec<B> {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false, 0)
    }

    /// [`Pool::rested`] with at most `limit` empty blocks kept; `sweep`: the
    /// empty blocks are looked at even if no piece came back; `finished`: the
    /// card is through with every submission up to this one, so what it is
    /// through with is free now too ([`Pool::by_fence`]; 0: none).
    /// Returns overflow blocks so GPU heaps are retired asynchronously rather
    /// than unmapped live.
    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool, finished: u64) -> Vec<B> {
        let any = self.rested_now(now) | self.by_fence(finished);
        self.spares(limit, sweep || any)
    }

    /// The pieces that rested long enough ([`REST`]) are free in their
    /// blocks again: whether one is whole now that was not.
    fn rested_now(&mut self, now: u64) -> bool {
        let mut any = false;
        let mut least = false;
        while let Some(&r) = self.resting.front()
            && r.rested_at <= now
        {
            self.resting.pop_front();
            least |= r.free_from == self.least;
            any |= self.freed(r.piece);
        }
        if least {
            self.least = self
                .resting
                .iter()
                .map(|r| r.free_from)
                .min()
                .unwrap_or(u64::MAX);
        }
        any
    }

    /// The pieces the card is through with are free in their blocks, rested
    /// or not: whether any went (a block may be whole then). Nothing is
    /// looked at before the card has finished the least
    /// [`Resting::free_from`], so a look that finds nothing is no walk.
    ///
    /// A piece comes back when nothing names it any more (the owners' rule),
    /// so what may still read it are the submissions begun by then and the
    /// lists recorded that the host has not: the card is through with it
    /// [`FENCE_LAG`] submissions after the newest of those finished, as
    /// `host::retire` waits before it lets go of what it holds. Until then
    /// the piece is not touched, whatever the clock says; a pool that is
    /// not [`fenced`](Pool::fenced) goes by the clock alone.
    fn by_fence(&mut self, finished: u64) -> bool {
        if !self.fenced || finished < self.least {
            return false;
        }
        let mut freed = Vec::new();
        let mut least = u64::MAX;
        self.resting.retain(|r| {
            if r.free_from <= finished {
                freed.push(r.piece);
                false
            } else {
                least = least.min(r.free_from);
                true
            }
        });
        self.least = least;
        let freed_any = !freed.is_empty();
        for piece in freed.drain(..) {
            self.freed(piece);
        }
        freed_any
    }

    /// A resting piece is free in its block again: whether its block is whole.
    fn freed(&mut self, piece: Piece) -> bool {
        self.resting_bytes = self.resting_bytes.saturating_sub(piece.len);
        match self.blocks[piece.block].as_mut() {
            Some(block) => {
                block.free.give(piece.start, piece.len);
                block.free.whole(BLOCK)
            }
            None => false,
        }
    }

    /// Empty blocks past `most` of them go, for the caller to retire
    /// (`run`: whether to look at all; else only when fewer are kept than
    /// were).
    fn spares(&mut self, limit: usize, run: bool) -> Vec<B> {
        let mut dropped = Vec::new();
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        if run || most < self.spare {
            self.spare = most;
            let mut spare = 0;
            for block in &mut self.blocks {
                if let Some(b) = block.as_mut().filter(|b| b.free.whole(BLOCK)) {
                    b.draining = false;
                    b.leaving = 0;
                    spare += 1;
                    if spare > most
                        && let Some(old) = block.take()
                    {
                        dropped.push(old.memory);
                    }
                }
            }
        }
        dropped
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(64, true));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT, false));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds and no piece lies resting
/// in: the card's memory in use by us that new textures take first. A
/// resting piece is free only once it has rested ([`REST`]) or the card is
/// through with it ([`Pool::by_fence`], which leaves it so for want of room
/// at the latest); counted as room before, it let `resource::room` say yes
/// for textures its hole could not take yet.
pub(crate) fn texture_room() -> u64 {
    let pool = lock(&TEXTURES);
    (pool.blocks() as u64 * BLOCK)
        .saturating_sub(HELD.load(Ordering::Relaxed))
        .saturating_sub(pool.resting_bytes)
}

/// Textures the card had no room for, put in free space of blocks already
/// made (`texture_with_growth` without growth, `resource::in_existing_heap`),
/// and those that found none, since the start.
static IN_HOLES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`IN_HOLES`] for the memory line: placed, and found no place.
pub(crate) fn in_holes() -> [u64; 2] {
    IN_HOLES.each_ref().map(|n| n.load(Ordering::Relaxed))
}

static GOING: AtomicU64 = AtomicU64::new(0);
static GONE: AtomicU64 = AtomicU64::new(0);
static REFILLED: AtomicU64 = AtomicU64::new(0);

struct Going(#[allow(dead_code)] ID3D12Heap);

impl Drop for Going {
    fn drop(&mut self) {
        GOING.fetch_sub(BLOCK, Ordering::Relaxed);
        GONE.fetch_add(1, Ordering::Relaxed);
    }
}

fn let_go(block: ID3D12Heap) {
    GOING.fetch_add(BLOCK, Ordering::Relaxed);
    crate::host::retire(Going(block));
}

#[derive(Clone, Copy)]
pub(crate) struct Standing {
    pub(crate) out: u64,
    pub(crate) leaving: u64,
    pub(crate) draining: bool,
}

impl Standing {
    pub(crate) fn staying(&self) -> u64 {
        self.out.saturating_sub(self.leaving)
    }
}

pub(crate) fn texture_blocks() -> (Vec<Option<Standing>>, u64) {
    let each = lock(&TEXTURES)
        .blocks
        .iter()
        .map(|block| {
            block.as_ref().map(|b| Standing {
                out: b.out,
                leaving: b.leaving,
                draining: b.draining,
            })
        })
        .collect();
    (each, GOING.load(Ordering::Relaxed))
}

pub(crate) fn drain(only: &[usize]) {
    let mut pool = lock(&TEXTURES);
    for (i, block) in pool.blocks.iter_mut().enumerate() {
        if let Some(b) = block {
            b.draining = only.contains(&i) || b.draining && b.out == b.leaving;
        }
    }
}

pub(crate) fn drains() -> [u64; 5] {
    let (each, _) = texture_blocks();
    let count = |of: fn(&Standing) -> bool| each.iter().flatten().filter(|b| of(b)).count() as u64;
    [
        count(|_| true),
        count(|b| b.draining),
        count(|b| b.draining && b.out == b.leaving),
        GONE.load(Ordering::Relaxed),
        REFILLED.load(Ordering::Relaxed),
    ]
}

static STAGED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn staged() -> u64 {
    STAGED.load(Ordering::Relaxed)
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
pub(crate) fn memory() -> [u64; 2] {
    [
        lock(&TEXTURES).blocks() as u64 * (BLOCK >> 20),
        lock(&STAGING).blocks() as u64 * (BLOCK >> 20),
    ]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        STAGED.fetch_sub(self.0.len, Ordering::Relaxed);
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(
    host: &crate::host::Host,
    bytes: u64,
) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (taken, dropped) = lock(&STAGING).take_piece(bytes, 512, now(), Ripe::ALL, true, || {
        let (buffer, data) = host.texture_staging(BLOCK)?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some(Upload(buffer, data))
    });
    for old in dropped {
        crate::host::retire(old);
    }
    let (piece, memory, again) = taken?;
    STAGED.fetch_add(piece.len, Ordering::Relaxed);
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    leaving: AtomicBool,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([
    query as *const (),
    add_ref as *const (),
    release as *const (),
]);

unsafe extern "system" fn query(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe {
        (*this.cast::<Reclaim>())
            .references
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>())
            .references
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            let now = now();
            let mut pool = lock(&TEXTURES);
            if gone.leaving.load(Ordering::Relaxed)
                && let Some(block) = pool.blocks[gone.piece.block].as_mut()
            {
                block.leaving = block.leaving.saturating_sub(gone.piece.len);
            }
            pool.give(gone.piece, now);
        }
        left
    }
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly.
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else {
        return;
    };
    let Some(seen) = base.checked_sub(piece.start) else {
        return;
    };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe {
            host.device.GetCopyableFootprints(
                &desc,
                0,
                1,
                0,
                None,
                None,
                None,
                Some(&raw mut level),
            )
        };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            // (Debug only: it assumes a texture's address is its block's
            // start and its piece's offset, which this driver does not
            // keep: 56 false alarms in run pool-1.)
            tracing::debug!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .take_while(|r| r.1 >= since)
        .any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> =
    std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
pub(crate) fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index.
/// Every device loss with the pool in the report (runs n08, n11, n15,
/// steps-ab2, start-3 and the user's play-1125-2107) was a page fault at the
/// first byte of a texture made that very millisecond, its title slot
/// changed "at once" while lists sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

fn with_reclaim<T>(texture: &ID3D12Resource, read: impl FnOnce(&Reclaim) -> T) -> Option<T> {
    let mut object: *mut c_void = std::ptr::null_mut();
    let mut size = size_of::<*mut c_void>() as u32;
    unsafe {
        texture
            .GetPrivateData(&KEY, &mut size, Some((&raw mut object).cast()))
            .ok()?;
        if object.is_null() {
            return None;
        }
        let read = read(&*object.cast::<Reclaim>());
        release(object);
        Some(read)
    }
}

pub(crate) fn piece_of(texture: &ID3D12Resource) -> Option<Piece> {
    with_reclaim(texture, |reclaim| reclaim.piece)
}

pub(crate) fn leaving(texture: &ID3D12Resource) {
    with_reclaim(texture, |reclaim| {
        if !reclaim.leaving.swap(true, Ordering::Relaxed)
            && let Some(block) = lock(&TEXTURES).blocks[reclaim.piece.block].as_mut()
        {
            block.leaving += reclaim.piece.len;
        }
    });
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    let made = Box::into_raw(Box::new(Reclaim {
        methods: &RECLAIM.0,
        references: AtomicU32::new(1),
        piece,
        leaving: AtomicBool::new(false),
    }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

pub(crate) fn allocation_info(
    device: &ID3D12Device,
    desc: D3D12_RESOURCE_DESC,
) -> D3D12_RESOURCE_ALLOCATION_INFO {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ask = || unsafe { device.GetResourceAllocationInfo(0, &[desc]) };
    if !*ENABLED.get_or_init(|| {
        std::env::var_os("VICTORY_TEXTURE_ALLOCATION_INFO").is_some_and(|v| v == "1")
    }) {
        return ask();
    }
    type Cache = std::collections::HashMap<[u64; 8], D3D12_RESOURCE_ALLOCATION_INFO>;
    static CACHE: std::sync::LazyLock<std::sync::RwLock<Cache>> =
        std::sync::LazyLock::new(Default::default);
    let key = [
        device.as_raw() as u64,
        desc.Alignment,
        desc.Width,
        u64::from(desc.Height)
            | u64::from(desc.DepthOrArraySize) << 32
            | u64::from(desc.MipLevels) << 48,
        u64::from(desc.Dimension.0 as u32) | u64::from(desc.Format.0 as u32) << 32,
        u64::from(desc.SampleDesc.Count) | u64::from(desc.SampleDesc.Quality) << 32,
        u64::from(desc.Layout.0 as u32),
        u64::from(desc.Flags.0 as u32),
    ];
    if let Some(info) = CACHE.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return *info;
    }
    let info = ask();
    if info.SizeInBytes != u64::MAX {
        let mut cache = CACHE.write().unwrap_or_else(|e| e.into_inner());
        if cache.len() < 8192 {
            cache.insert(key, info);
        }
    }
    info
}

pub(crate) unsafe fn texture_with_growth(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    grow: bool,
) -> Option<ID3D12Resource> {
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most): 64 KiB each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = 0;
    // SAFETY: plain queries.
    let mut info = allocation_info(device, d);
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = allocation_info(device, d);
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    let (taken, dropped) = lock(&TEXTURES).take_piece(
        info.SizeInBytes,
        info.Alignment.max(1),
        now(),
        Ripe::now(),
        grow,
        || {
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: BLOCK,
                Properties: D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation.
            if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "no block of texture memory");
            }
            if let Some(h) = &heap
                && let Err(e) = crate::host::resident(h)
            {
                tracing::warn!(error = %e, "a block of texture memory is not resident");
                return None;
            }
            heap
        },
    );
    for old in dropped {
        let_go(old);
    }
    if !grow {
        IN_HOLES[usize::from(taken.is_none())].fetch_add(1, Ordering::Relaxed);
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = taken?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result =
        unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, BLOCK);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES)
                        .blocks
                        .get(piece.block)
                        .and_then(Option::as_ref)
                        .map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2, false);
        let calls = std::cell::Cell::new(0);
        let refuse = || {
            calls.set(calls.get() + 1);
            None
        };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).0.is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).0.is_some());
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    /// A small piece takes the tightest hole, not the lowest range that fits:
    /// the big ranges stay whole for big pieces (foxhound b90bb90's test).
    #[test]
    fn a_small_piece_takes_the_tightest_hole() {
        let mut r = Ranges::new(4096);
        assert_eq!(r.take(2048, 1), Some(0));
        assert_eq!(r.take(256, 1), Some(2048));
        assert_eq!(r.take(1536, 1), Some(2304));
        r.give(0, 2048);
        // Free: the big [0, 2048) and the exact hole [3840, 4096).
        assert_eq!(r.take(256, 1), Some(3840));
        assert_eq!(r.take(2048, 1), Some(0));
        // A tie goes to the lowest.
        let mut t = Ranges::new(1024);
        for _ in 0..3 {
            t.take(256, 1);
        }
        t.give(0, 256);
        t.give(512, 256);
        assert_eq!(t.take(128, 1), Some(0));
        // Free now: the hole [128, 256) and [512, 1024). Aligned to 256 the
        // hole has no place for 128 bytes; the big range does.
        assert_eq!(t.take(128, 256), Some(512));
    }

    /// Pieces resting are not room until they have rested, by the clock
    /// alone; given back, a piece is the card's [`FENCE_LAG`] submissions
    /// after the newest begun.
    #[test]
    fn resting_pieces_are_counted_until_they_have_rested() {
        let mut pool: Pool<u32> = Pool::new(SPARE, false);
        let (p, _, _) = pool.take(BLOCK / 4, 1, 0, || Some(1)).0.unwrap();
        assert_eq!(pool.resting_bytes, 0);
        pool.give(p, 0);
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        let begun = crate::host::submissions().0 + crate::queue::queued();
        assert!(pool.resting[0].free_from >= begun + FENCE_LAG);
        assert_eq!(
            (pool.resting[0].rested_at, pool.least),
            (REST, pool.resting[0].free_from)
        );
        pool.reclaim(REST - 1, SPARE, false, 0);
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        pool.reclaim(REST, SPARE, false, 0);
        assert_eq!(pool.resting_bytes, 0);
        assert_eq!(pool.least, u64::MAX);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE, false);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool
                .take(65536 * (1 + i % 7), 65536, 0, make)
                .0
                .unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block
                || p.start + p.len <= q.start
                || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool
            .take(first.len, 65536, 10 + REST - 1, make)
            .0
            .unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool
            .take(first.len, 65536, 10 + REST, make)
            .0
            .unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).0.is_none());
        let mut none: Pool<u32> = Pool::new(SPARE, false);
        assert!(none.take(65536, 65536, 0, || None).0.is_none());
    }

    /// What a pool lets go is given back to the caller, to retire
    /// (`host::retire`): never dropped where it stands.
    #[test]
    fn what_went_empty_is_given_back_to_the_caller() {
        let mut pool: Pool<u32> = Pool::new(SPARE, false);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken = Vec::new();
        for _ in 0..12 {
            taken.push(pool.take(BLOCK / 4, 1, 0, make).0.unwrap().0);
        }
        assert_eq!((pool.blocks(), made.get()), (3, 3));
        for p in taken {
            pool.give(p, 10);
        }
        assert!(pool.rested(10 + REST - 1).is_empty());
        assert_eq!(pool.blocks(), 3);
        let (_, gone) = pool.take(BLOCK / 4, 1, 10 + REST, make);
        assert_eq!(gone, vec![3]);
        assert_eq!((pool.blocks(), made.get()), (SPARE, 3));
    }

    /// Full blocks, every piece of `BLOCK / 4` taken (one block each four):
    /// for a piece given back and the card's submissions.
    fn full(fenced: bool, blocks: usize) -> (Pool<u32>, std::cell::Cell<u32>, Vec<Piece>) {
        let mut pool: Pool<u32> = Pool::new(SPARE, fenced);
        let made = std::cell::Cell::new(0u32);
        let mut taken = Vec::new();
        for _ in 0..4 * blocks {
            let make = || {
                made.set(made.get() + 1);
                Some(made.get())
            };
            taken.push(pool.take(BLOCK / 4, 1, 0, make).0.unwrap().0);
        }
        assert_eq!((pool.blocks(), made.get()), (blocks, blocks as u32));
        (pool, made, taken)
    }

    /// For want of room, as `in_existing_heap` asks (no new block): what the
    /// card has finished, at `now`.
    fn in_holes(pool: &mut Pool<u32>, len: u64, now: u64, finished: u64) -> Option<(Piece, bool)> {
        let ripe = Ripe {
            started: finished,
            finished,
            ahead: 0,
        };
        let (taken, dropped) = pool.take_piece(len, 1, now, ripe, false, || None);
        assert!(dropped.is_empty(), "nothing is whole that was not a spare");
        taken.map(|(p, _, again)| (p, again))
    }

    /// A piece the card is through with is used again at once, before it
    /// rested: for want of room, and never before [`FENCE_LAG`]
    /// submissions finished after the newest that may name what it held.
    #[test]
    fn a_piece_is_used_again_once_the_card_is_through_with_it() {
        let (mut pool, made, taken) = full(true, SPARE);
        pool.give_at(taken[1], 10, 1000);
        assert_eq!((pool.resting.len(), pool.resting_bytes), (1, BLOCK / 4));
        let free_from = 1000 + FENCE_LAG;
        // One short: no room, the piece rests.
        assert!(in_holes(&mut pool, BLOCK / 4, 11, free_from - 1).is_none());
        assert_eq!(pool.resting[0].piece, taken[1]);
        assert_eq!(made.get(), SPARE as u32);
        // Through with it: the same piece, and no block made for it.
        let (p, again) = in_holes(&mut pool, BLOCK / 4, 12, free_from).unwrap();
        assert_eq!((p, again), (taken[1], true));
        assert_eq!((pool.resting.len(), pool.resting_bytes), (0, 0));
        assert_eq!((pool.blocks(), made.get()), (SPARE, SPARE as u32));
        // By the clock alone for a piece the card is not through with: a
        // card that is not running finishes nothing.
        pool.give_at(p, 20, 5000);
        assert!(in_holes(&mut pool, BLOCK / 4, 20 + REST - 1, 0).is_none());
        let (q, _) = in_holes(&mut pool, BLOCK / 4, 20 + REST, 0).unwrap();
        assert_eq!(q, p);
    }

    /// Staging buffers are the PC's memory: they rest by the clock alone,
    /// whatever the card has finished.
    #[test]
    fn a_pool_that_is_not_fenced_rests_by_the_clock_alone() {
        let (mut pool, _, taken) = full(false, SPARE);
        pool.give_at(taken[1], 10, 1000);
        assert!(in_holes(&mut pool, BLOCK / 4, 11, u64::MAX).is_none());
        assert!(in_holes(&mut pool, BLOCK / 4, 10 + REST - 1, u64::MAX).is_none());
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        let (p, again) = in_holes(&mut pool, BLOCK / 4, 10 + REST, u64::MAX).unwrap();
        assert_eq!((p, again), (taken[1], true));
    }

    /// Of the pieces resting, the card is through with some and not with
    /// others: only the first are used again, each by its own count.
    #[test]
    fn only_what_the_card_is_through_with_is_used_again() {
        let (mut pool, made, taken) = full(true, SPARE);
        pool.give_at(taken[0], 10, 1000);
        pool.give_at(taken[4], 10, 2000);
        assert_eq!(pool.least, 1000 + FENCE_LAG);
        let (p, _) = in_holes(&mut pool, BLOCK / 4, 11, 1000 + FENCE_LAG).unwrap();
        assert_eq!(p, taken[0]);
        assert_eq!((pool.resting.len(), pool.least), (1, 2000 + FENCE_LAG));
        // The other rests on, for want of a block that stays.
        assert!(in_holes(&mut pool, BLOCK / 4, 12, 1000 + FENCE_LAG).is_none());
        let (q, _) = in_holes(&mut pool, BLOCK / 4, 13, 2000 + FENCE_LAG).unwrap();
        assert_eq!(q, taken[4]);
        assert_eq!((pool.resting_bytes, pool.least), (0, u64::MAX));
        assert_eq!(made.get(), SPARE as u32);
    }

    /// What the card is through with makes blocks whole, and those past the
    /// spares go at once (the sweep's look, and for want of room): a block
    /// the sweep emptied is back on the card two frames on, not five seconds.
    #[test]
    fn blocks_made_whole_by_the_fence_go_back_at_once() {
        let blocks = SPARE + 1;
        // The sweep's look, once a second.
        let (mut pool, _, taken) = full(true, blocks);
        for p in &taken {
            pool.give_at(*p, 10, 1000);
        }
        assert_eq!(pool.resting_bytes, blocks as u64 * BLOCK);
        assert!(pool.reclaim(11, SPARE, true, 1000 + FENCE_LAG - 1).is_empty());
        assert_eq!(pool.blocks(), blocks);
        assert_eq!(
            pool.reclaim(12, SPARE, true, 1000 + FENCE_LAG),
            vec![blocks as u32]
        );
        assert_eq!((pool.blocks(), pool.resting_bytes), (SPARE, 0));
        // For want of room: what went is the taker's.
        let (mut pool, made, taken) = full(true, blocks);
        for p in &taken {
            pool.give_at(*p, 10, 1000);
        }
        let ripe = Ripe {
            started: 1000 + FENCE_LAG,
            finished: 1000 + FENCE_LAG,
            ahead: 0,
        };
        let (taken, dropped) = pool.take_piece(BLOCK / 2, 1, 11, ripe, true, || {
            made.set(made.get() + 1);
            Some(made.get())
        });
        assert_eq!(dropped, vec![blocks as u32]);
        let (p, _, again) = taken.unwrap();
        assert_eq!((p.block, p.start, p.len, again), (0, 0, BLOCK / 2, true));
        assert_eq!((pool.blocks(), made.get()), (SPARE, blocks as u32));
    }

    /// Whatever comes, on a card that has no ninth block for it: pieces
    /// never overlap, a piece is not used again before it rested or the card
    /// is through with it, and what rests is counted
    /// ([`Pool::resting_bytes`], [`Pool::least`], the blocks' `out`).
    #[test]
    fn pieces_freed_by_the_fence_never_overlap_nor_come_too_soon() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        let made = std::cell::Cell::new(0u32);
        // The card's memory is eight blocks: no ninth is made.
        let make = || {
            (made.get() < 8).then(|| {
                made.set(made.get() + 1);
                made.get()
            })
        };
        let mut pool: Pool<u32> = Pool::new(64, true);
        // Held pieces, and those given back: when, and the newest
        // submission that may name them.
        let (mut held, mut given): (Vec<Piece>, Vec<(Piece, u64, u64)>) = (Vec::new(), Vec::new());
        // Takes the card had no room for, and ranges used again by the fence.
        let (mut refused, mut by_fence) = (0, 0);
        let (mut now, mut begun, mut finished) = (0, 0, 0);
        for _ in 0..4000 {
            now += u64::from(next() % 5);
            begun += u64::from(next() % 4);
            // As the card finishes them: never fewer than before.
            finished = finished.max(begun.saturating_sub(u64::from(next() % 40)));
            let ripe = Ripe {
                started: begun,
                finished,
                ahead: 0,
            };
            if held.len() < 1500 && next() % 3 != 0 {
                let len = 64 << (next() % 20);
                if let (Some((p, _, _)), _) = pool.take_piece(len, 64, now, ripe, true, make) {
                    for q in &held {
                        assert!(
                            q.block != p.block
                                || p.start + p.len <= q.start
                                || q.start + q.len <= p.start,
                            "{p:?} over {q:?}, held"
                        );
                    }
                    for &(q, at, by) in &given {
                        if q.block == p.block
                            && q.start < p.start + p.len
                            && p.start < q.start + q.len
                        {
                            assert!(
                                now >= at + REST || finished >= by + FENCE_LAG,
                                "{p:?} over {q:?}, given back at {at} while {by} may name it: \
                                 {now} ms, {finished} finished"
                            );
                            // Not rested: the fence let it go, and none too soon.
                            by_fence += usize::from(now < at + REST);
                        }
                    }
                    held.push(p);
                } else {
                    refused += 1;
                }
            } else if !held.is_empty() {
                let k = next() as usize % held.len();
                let p = held.swap_remove(k);
                pool.give_at(p, now, begun);
                given.push((p, now, begun));
            }
            // The counts.
            let resting = |block: usize| {
                pool.resting
                    .iter()
                    .filter(|r| block == usize::MAX || r.piece.block == block)
                    .map(|r| r.piece.len)
                    .sum::<u64>()
            };
            assert_eq!(pool.resting_bytes, resting(usize::MAX));
            assert_eq!(
                pool.least,
                pool.resting
                    .iter()
                    .map(|r| r.free_from)
                    .min()
                    .unwrap_or(u64::MAX)
            );
            for (i, b) in pool.blocks.iter().enumerate() {
                let Some(b) = b else {
                    assert_eq!(resting(i), 0, "a block that went holds nothing");
                    continue;
                };
                let out: u64 = held.iter().filter(|p| p.block == i).map(|p| p.len).sum();
                assert_eq!(b.out, out, "block {i}");
                let free: u64 = b.free.0.values().sum();
                assert_eq!(free, BLOCK - out - resting(i), "block {i}");
                assert_eq!(b.free.whole(BLOCK), out == 0 && resting(i) == 0);
            }
        }
        // It was the card being full, and the fence that made room.
        assert_eq!(made.get(), 8);
        assert!(refused > 100 && by_fence > 100, "{refused} refused, {by_fence} by the fence");
    }

    /// A texture placed in a heap holds no reference to it that its count
    /// shows (this host, 2026-11-25: 1 before placing, 1 with the texture):
    /// the pool must not count on one, and does not (a block goes only with
    /// every piece back and free, [`Pool::rested`]). Said here, and the
    /// count is the same again once the texture went.
    #[test]
    fn a_placed_texture_holds_its_heap() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: 1 << 20,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        unsafe { host.device.CreateHeap(&desc, &mut heap) }.unwrap();
        let heap = heap.unwrap();
        let before = crate::host::references(&heap);
        let texture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: a live heap, a valid description.
        unsafe {
            host.device.CreatePlacedResource(
                &heap,
                0,
                &texture_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
        }
        .unwrap();
        let made = made.unwrap();
        let held = crate::host::references(&heap);
        println!("heap references: {before} before placing, {held} with a texture in it");
        assert!(held >= before);
        drop(made);
        assert_eq!(crate::host::references(&heap), before);
    }
}
