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

/// With `VICTORY_STAGING_REST=1` (upstream #393, off by default): how long
/// a [`STAGING`] piece rests instead of [`REST`]. A staging piece comes back
/// with the last list that names it, which has finished by then, so the
/// clock alone only has to cover lists recorded but not yet sent: 250 ms
/// lets upload-heap blocks be reused and retired sooner during streaming
/// bursts, where 5 s would hold the GTT. Texture pieces keep [`REST`] and
/// the fence ([`Pool::by_fence`]).
const STAGING_REST: u64 = 250;

/// `VICTORY_STAGING_REST=1`: [`STAGING_REST`] for staging pieces. Always on
/// in tests, which pin upstream #393's behaviour.
fn staging_rest_on() -> bool {
    #[cfg(test)]
    {
        true
    }
    #[cfg(not(test))]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = crate::switch::on("VICTORY_STAGING_REST");
            if on {
                tracing::info!(
                    "pool: staging pieces rest {STAGING_REST} ms, not {REST} ms (upstream #393, VICTORY_STAGING_REST=1)"
                );
            }
            on
        })
    }
}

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
    /// Bytes of the pieces whose content was moved to another block since
    /// it was last marked to be emptied ([`Pool::mark_draining`]; blocks of
    /// structures only).
    moved: u64,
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
    /// The staging pool: a piece given back rests [`STAGING_REST`] with
    /// `VICTORY_STAGING_REST=1` ([`Pool::rest_ms`]).
    staging: bool,
    /// No new block is asked for before this time after one was refused
    /// ([`Pool::grow`]).
    retry_growth_at: u64,
    /// Blocks being emptied that a piece was cut from all the same, for
    /// want of room in the others, since the start.
    refilled: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize, fenced: bool) -> Pool<B> {
        Self::with_rest(most, fenced, false)
    }

    /// [`Pool::new`]; `staging`: the staging pool ([`Pool::rest_ms`]).
    const fn with_rest(most: usize, fenced: bool, staging: bool) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            least: u64::MAX,
            resting_bytes: 0,
            fenced,
            spare: 0,
            most,
            staging,
            retry_growth_at: 0,
            refilled: 0,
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
        if found.is_none() {
            let (freed, whole) = self.by_fence(ripe.finished);
            if freed {
                // For want of room, what the card is through with is used again
                // now ([`Pool::by_fence`]): retry `kept` before collecting
                // spares so a block just emptied by the fence can serve this
                // take instead of being retired and immediately rebuilt.
                found = self.kept(len, align, ready);
                if whole {
                    dropped.extend(self.spares(SPARES.load(Ordering::Relaxed), true));
                }
            }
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
        let memory = block.memory.clone();
        if std::mem::take(&mut block.draining) {
            self.refilled += 1;
        }
        (
            Some((
                Piece {
                    block: i,
                    start,
                    len,
                },
                memory,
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

    /// A piece of `len` bytes for what is moved out of a block being
    /// emptied ([`Pool::mark_draining`]): in the fullest block not being
    /// emptied that has a range for it. Never a new block, and never a
    /// block being emptied: `None` when the others have no range for it.
    fn take_packed(&mut self, len: u64, align: u64) -> Option<(Piece, B)> {
        if len == 0 || len > BLOCK / 2 {
            return None;
        }
        let mut fullest: Vec<(std::cmp::Reverse<u64>, usize)> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| Some((std::cmp::Reverse(b.as_ref().filter(|b| !b.draining)?.out), i)))
            .collect();
        fullest.sort_unstable();
        let (i, start) = fullest
            .into_iter()
            .find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)))?;
        let block = self.blocks[i].as_mut()?;
        block.used_to = block.used_to.max(start + len);
        block.out += len;
        Some((
            Piece {
                block: i,
                start,
                len,
            },
            block.memory.clone(),
        ))
    }

    /// Marks the emptiest blocks to be emptied ([`drain_pick`], with
    /// `reserve` bytes left free in the others): no piece is cut from them
    /// while another block has room ([`Pool::take_piece`]), and what they
    /// hold may be moved out ([`Pool::take_packed`]). A block stays marked
    /// until it is empty or a piece is cut from it for want of room. How
    /// many were marked now.
    fn mark_draining(&mut self, reserve: u64) -> usize {
        let blocks: Vec<(usize, u64, bool)> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.as_ref().map(|b| (i, b.out, b.draining)))
            .collect();
        let picked = drain_pick(&blocks, reserve);
        for &i in &picked {
            if let Some(b) = self.blocks[i].as_mut() {
                b.draining = true;
                b.moved = 0;
            }
        }
        picked.len()
    }

    /// The blocks being emptied: their place and the bytes pieces hold in
    /// each.
    fn draining(&self) -> Vec<(usize, u64)> {
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| Some((i, b.as_ref().filter(|b| b.draining)?.out)))
            .collect()
    }

    /// [`Pool::give_now`], and whether `piece` was the last of a block being
    /// emptied: `Some(moved)` then, `moved` if any of its content was moved
    /// out since it was marked ([`Block::moved`]) rather than all of it let
    /// go by its owners.
    fn give_marked(&mut self, piece: Piece, now: u64) -> (Vec<B>, Option<bool>) {
        let marked = self.blocks[piece.block]
            .as_ref()
            .filter(|b| b.draining && b.out == piece.len)
            .map(|b| b.moved > 0);
        (self.give_now(piece, now), marked)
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
            moved: 0,
        });
        i
    }

    /// How long a piece given back rests before the clock alone frees it:
    /// [`REST`], or [`STAGING_REST`] for the staging pool with
    /// `VICTORY_STAGING_REST=1`.
    fn rest_ms(&self) -> u64 {
        if self.staging && staging_rest_on() { STAGING_REST } else { REST }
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
            rested_at: now + self.rest_ms(),
            free_from,
            piece,
        });
    }

    /// `piece` given back by an owner that kept it until nothing the card
    /// was told names it any more: free at once, with no [`REST`]. Returns
    /// the empty blocks past the kept ones, as [`Pool::rested`] does, when
    /// this emptied its block.
    fn give_now(&mut self, piece: Piece, now: u64) -> Vec<B> {
        let Some(block) = self.blocks[piece.block].as_mut() else {
            return Vec::new();
        };
        block.out = block.out.saturating_sub(piece.len);
        block.free.give(piece.start, piece.len);
        if block.free.whole(BLOCK) {
            self.reclaim(now, SPARES.load(Ordering::Relaxed), true, 0)
        } else {
            Vec::new()
        }
    }

    /// For the reports: the bytes free in its blocks' ranges (resting pieces
    /// are not) and the largest of those ranges.
    fn free(&self) -> (u64, u64) {
        let ranges = || self.blocks.iter().flatten().flat_map(|b| b.free.0.values().copied());
        (ranges().sum(), ranges().max().unwrap_or(0))
    }

    /// For the reports: its blocks by the tenth of them that pieces hold
    /// (0 to 10 % first; a full block counts in the last).
    fn deciles(&self) -> [u64; 10] {
        let mut out = [0; 10];
        for block in self.blocks.iter().flatten() {
            out[(block.out.min(BLOCK) * 10 / BLOCK).min(9) as usize] += 1;
        }
        out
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
        let any = self.rested_now(now) | self.by_fence(finished).1;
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
    /// or not: returns `(freed_any, whole_any)` where `whole_any` is true only
    /// if at least one block became whole. Nothing is looked at before the card
    /// has finished the least [`Resting::free_from`], so a look that finds
    /// nothing is no walk.
    ///
    /// A piece comes back when nothing names it any more (the owners' rule),
    /// so what may still read it are the submissions begun by then and the
    /// lists recorded that the host has not: the card is through with it
    /// [`FENCE_LAG`] submissions after the newest of those finished, as
    /// `host::retire` waits before it lets go of what it holds. Until then
    /// the piece is not touched, whatever the clock says; a pool that is
    /// not [`fenced`](Pool::fenced) goes by the clock alone.
    fn by_fence(&mut self, finished: u64) -> (bool, bool) {
        if !self.fenced || finished < self.least {
            return (false, false);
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
        let mut whole_any = false;
        for piece in freed.drain(..) {
            whole_any |= self.freed(piece);
        }
        (freed_any, whole_any)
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
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::with_rest(STAGING_KEPT, false, true));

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
    // (Only textures' blocks were ever marked in this pool: its count is
    // what the one counter of all pools was.)
    let refilled = lock(&TEXTURES).refilled;
    [
        count(|_| true),
        count(|b| b.draining),
        count(|b| b.draining && b.out == b.leaving),
        GONE.load(Ordering::Relaxed),
        refilled,
    ]
}

/// Bytes of the copy footprints ([`footprint`]) of the textures that hold
/// pieces now, against [`HELD`]: what the pieces' rounding to their
/// placement costs. Diagnostics builds only (0 otherwise).
static PAYLOAD: AtomicU64 = AtomicU64::new(0);

/// The bytes of all of `texture`'s levels as a copy lays them out (each
/// level at a multiple of 512, its rows of 256): a little more than its
/// texels, most so for the smallest levels. One more question to the layer
/// under us for each texture, so in diagnostics builds only.
#[cfg(feature = "diagnostics")]
fn footprint(device: &ID3D12Device, texture: &ID3D12Resource) -> u64 {
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    let layers = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(desc.DepthOrArraySize)
    };
    let mut total = 0u64;
    // SAFETY: plain query of a valid description.
    unsafe {
        device.GetCopyableFootprints(
            &desc,
            0,
            u32::from(desc.MipLevels) * layers,
            0,
            None,
            None,
            None,
            Some(&raw mut total),
        )
    };
    if total == u64::MAX { 0 } else { total }
}

#[cfg(not(feature = "diagnostics"))]
fn footprint(_device: &ID3D12Device, _texture: &ID3D12Resource) -> u64 {
    0
}

/// The words of [`texture_blocks_report`]: `deciles` of the blocks by the
/// tenth of them that textures hold, `held` and `resting` bytes of pieces,
/// `free` bytes in ranges and the `largest` of those, and the `payload`
/// bytes of the textures' copy footprints (`None`: not measured).
fn texture_blocks_words(
    deciles: [u64; 10],
    [held, resting, free, largest]: [u64; 4],
    payload: Option<u64>,
) -> String {
    let blocks: u64 = deciles.iter().sum();
    let by_fill = deciles.map(|n| n.to_string()).join(" ");
    let payload = match payload {
        Some(payload) => format!(
            "the textures' copy footprints {} MB in those {} MB of pieces ({} MB lost to the pieces' rounding)",
            payload >> 20,
            held >> 20,
            held.saturating_sub(payload) >> 20
        ),
        None => "the textures' copy footprints not measured (a diagnostics build measures them)".into(),
    };
    format!(
        "texture blocks {blocks} ({} MB) by the tenth of them textures hold, 0-10 % first: [{by_fill}]; textures hold \
         {} MB, {} MB given back and resting, {} MB free (the largest free range {} KB); {payload}",
        blocks * (BLOCK >> 20),
        held >> 20,
        resting >> 20,
        free >> 20,
        largest >> 10,
    )
}

/// For the memory report: how full the blocks of textures are, one by one
/// (a block is given back only when empty), the largest free range of any
/// (a texture larger than it needs a new block) and what the pieces lose to
/// their rounding.
#[allow(dead_code)]
pub(crate) fn texture_blocks_report() -> String {
    let (deciles, resting, (free, largest)) = {
        let pool = lock(&TEXTURES);
        (pool.deciles(), pool.resting_bytes, pool.free())
    };
    let held = HELD.load(Ordering::Relaxed);
    let payload = cfg!(feature = "diagnostics").then(|| PAYLOAD.load(Ordering::Relaxed));
    texture_blocks_words(deciles, [held, resting, free, largest], payload)
}

/// A block of host ray-tracing structures (`crate::hwrt`): a buffer of
/// [`BLOCK`] bytes in the structures' state, and its GPU address.
///
/// Ours. Each bottom-level structure had a buffer of its own: 73,703 made
/// in a three-minute drive (6.9 s of it, the longest 73 ms), 7,800 alive
/// losing 364 MB to the 64 KiB their placement is rounded to
/// (play-20261203-052917).
#[derive(Clone)]
pub(crate) struct Structures(pub(crate) ID3D12Resource, pub(crate) u64);
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Structures {}

/// Empty blocks of structures kept.
const STRUCTURES_KEPT: usize = 1;
/// A structure's piece starts at a multiple of this and is as many bytes:
/// the layer under us makes one object for each place in a block a structure
/// was ever built at and keeps it while the block lives, and at 256 bytes
/// (what a structure needs) a block has 262,144 places.
pub(crate) const STRUCTURE_GRAIN: u64 = 4096;

/// Which blocks a structure is cut from, by how long it is expected to
/// live. A structure that soon goes (one built and then compacted into
/// another, or freed) left, among those that stay, a hole no block was ever
/// empty around: 26 blocks held 888 MB of structures at the end of a run,
/// 431 MB of them free in holes, and none was given back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Lived {
    Short = 0,
    Long = 1,
    /// Updatable ones, when sparse blocks are emptied (`crate::hwrt`'s
    /// `VICTORY_HW_RT_PACK`; with the long-lived otherwise): they are never
    /// moved, and one of them in a block of the long-lived keeps it from
    /// ever being empty.
    Updatable = 2,
}

/// How many [`Lived`] there are.
const LIVED: usize = 3;

/// The blocks of structures, by [`Lived`]: no block holds pieces of two.
static STRUCTURES: [Mutex<Pool<Structures>>; LIVED] =
    [const { Mutex::new(Pool::new(STRUCTURES_KEPT, false)) }; LIVED];
/// By [`Lived`]: bytes of the pieces structures hold now; blocks made and
/// given back since the start.
static STRUCTURES_HELD: [AtomicU64; LIVED] = [const { AtomicU64::new(0) }; LIVED];
static STRUCTURE_BLOCKS: [[AtomicU64; 2]; LIVED] = [const { [const { AtomicU64::new(0) }; 2] }; LIVED];

/// Blocks of the long-lived are marked to be emptied only while more than
/// a quarter of their bytes is free, this many blocks' worth at least
/// ([`drain_pick`]).
const DRAIN_FREE_BLOCKS: u64 = 4;

/// The blocks to mark for emptying now, of `blocks` (each one's place, the
/// bytes pieces hold in it, and whether it is marked already): the emptiest
/// first, while what all the marked ones hold fits the free bytes of the
/// others with `reserve` to spare (the room new pieces take meanwhile, so
/// that the emptying makes no new block). None while a quarter or less of
/// the blocks' bytes is free, or less than [`DRAIN_FREE_BLOCKS`] blocks'
/// worth; an empty block is not marked (it is the one kept, or goes).
fn drain_pick(blocks: &[(usize, u64, bool)], reserve: u64) -> Vec<usize> {
    let alive = blocks.len() as u64 * BLOCK;
    let free = alive.saturating_sub(blocks.iter().map(|b| b.1).sum());
    if free < DRAIN_FREE_BLOCKS * BLOCK || free * 4 <= alive {
        return Vec::new();
    }
    let room = |out: u64| BLOCK.saturating_sub(out);
    let mut leaving: u64 = blocks.iter().filter(|b| b.2).map(|b| b.1).sum();
    let mut rest: u64 = blocks.iter().filter(|b| !b.2).map(|b| room(b.1)).sum();
    let mut open: Vec<(u64, usize)> = blocks.iter().filter(|b| !b.2 && b.1 > 0).map(|b| (b.1, b.0)).collect();
    open.sort_unstable();
    let mut picked = Vec::new();
    for (out, i) in open {
        if leaving + out + reserve + room(out) > rest {
            break;
        }
        leaving += out;
        rest -= room(out);
        picked.push(i);
    }
    picked
}

/// Emptying sparse blocks of the long-lived, since the start: 0 blocks
/// marked, 1 marked blocks whose last piece its owner let go with none of
/// their content moved out, 2 with some moved out, 3 and 4 the blocks given
/// back to the card at those two moments.
static DRAINED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Bytes of the pieces whose content was moved to another block and that
/// are not free yet (the card may still read them), and the most that was.
static MOVED_HELD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A piece of a block of structures: given back when dropped and free at
/// once, with no [`REST`] (a texture's piece comes back the moment the
/// title lets its texture go; this one does not). Whoever may still name its
/// bytes on the card holds it (or an `Arc` of it) until the card is past
/// them: the structure's owner retires it (`crate::host::retire`), a list
/// that names it holds it until its reset (`HostList::hold`). The last of
/// them to let go drops it, as it would the buffer of a structure that has
/// one of its own.
///
/// The flag: its content was moved to another block ([`structure_moved`]).
pub(crate) struct StructurePiece(Piece, Lived, AtomicBool);

impl StructurePiece {
    pub(crate) fn bytes(&self) -> u64 {
        self.0.len
    }

    /// Its block's place among those of its [`Lived`].
    pub(crate) fn block(&self) -> usize {
        self.0.block
    }

    pub(crate) fn lived(&self) -> Lived {
        self.1
    }
}

impl Drop for StructurePiece {
    fn drop(&mut self) {
        let set = self.1 as usize;
        STRUCTURES_HELD[set].fetch_sub(self.0.len, Ordering::Relaxed);
        if self.2.load(Ordering::Relaxed) {
            MOVED_HELD[0].fetch_sub(self.0.len, Ordering::Relaxed);
        }
        let (dropped, marked) = lock(&STRUCTURES[set]).give_marked(self.0, now());
        if let Some(moved) = marked {
            DRAINED[1 + usize::from(moved)].fetch_add(1, Ordering::Relaxed);
            DRAINED[3 + usize::from(moved)].fetch_add(dropped.len() as u64, Ordering::Relaxed);
        }
        let_structures_go(set, dropped);
    }
}

/// The structure in `piece` was copied to a piece of another block
/// ([`structure_packed`]) that stands in its place from now on: `piece`
/// goes when the card is past it, and its block is one whose content was
/// moved out ([`Block::moved`]).
pub(crate) fn structure_moved(piece: &StructurePiece) {
    if piece.2.swap(true, Ordering::Relaxed) {
        return;
    }
    let held = MOVED_HELD[0].fetch_add(piece.0.len, Ordering::Relaxed) + piece.0.len;
    MOVED_HELD[1].fetch_max(held, Ordering::Relaxed);
    if let Some(block) = lock(&STRUCTURES[piece.1 as usize]).blocks[piece.0.block].as_mut() {
        block.moved += piece.0.len;
    }
}

/// Marks sparse blocks of the long-lived to be emptied
/// ([`Pool::mark_draining`], `reserve` bytes left free in the others), and
/// tells the ones being emptied now: each one's place and the bytes
/// structures hold in it.
pub(crate) fn structures_mark(reserve: u64) -> Vec<(usize, u64)> {
    let mut pool = lock(&STRUCTURES[Lived::Long as usize]);
    let marked = pool.mark_draining(reserve);
    DRAINED[0].fetch_add(marked as u64, Ordering::Relaxed);
    pool.draining()
}

/// A piece for a long-lived structure of `bytes` moved out of a block being
/// emptied ([`Pool::take_packed`]), the block's buffer and the piece's GPU
/// address. `None`: no block that stays has room for it (never a new one).
pub(crate) fn structure_packed(bytes: u64) -> Option<(StructurePiece, ID3D12Resource, u64)> {
    let set = Lived::Long as usize;
    let len = bytes.max(1).next_multiple_of(STRUCTURE_GRAIN);
    let (piece, Structures(buffer, base)) = lock(&STRUCTURES[set]).take_packed(len, STRUCTURE_GRAIN)?;
    STRUCTURES_HELD[set].fetch_add(piece.len, Ordering::Relaxed);
    Some((StructurePiece(piece, Lived::Long, AtomicBool::new(false)), buffer, base + piece.start))
}

/// Blocks of the long-lived alive (made less given back; no lock).
pub(crate) fn long_structure_blocks() -> u64 {
    let [made, back] = &STRUCTURE_BLOCKS[Lived::Long as usize];
    made.load(Ordering::Relaxed).saturating_sub(back.load(Ordering::Relaxed))
}

/// For the report: the emptying of sparse blocks of the long-lived.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct StructurePack {
    /// Blocks marked since the start, and marked now.
    pub(crate) marked: u64,
    pub(crate) draining: u64,
    /// Marked blocks that became empty, since the start: by their owners
    /// letting every piece go, and with some of their content moved out;
    /// and the blocks given back to the card at those moments.
    pub(crate) emptied: [u64; 2],
    pub(crate) back: [u64; 2],
    /// Marked blocks a piece was cut from for want of room in the others.
    pub(crate) refilled: u64,
    /// Bytes of pieces moved out and not free yet, and the most that was.
    pub(crate) moved_held: [u64; 2],
    /// The blocks by the tenth of them that structures hold.
    pub(crate) tenths: [u64; 10],
}

pub(crate) fn structure_pack() -> StructurePack {
    let pool = lock(&STRUCTURES[Lived::Long as usize]);
    let d = |i: usize| DRAINED[i].load(Ordering::Relaxed);
    StructurePack {
        marked: d(0),
        draining: pool.draining().len() as u64,
        emptied: [d(1), d(2)],
        back: [d(3), d(4)],
        refilled: pool.refilled,
        moved_held: MOVED_HELD.each_ref().map(|n| n.load(Ordering::Relaxed)),
        tenths: pool.deciles(),
    }
}

/// Blocks of structures with nothing in them, past the kept ones: every
/// piece of them was given back past the submissions that named it, and the
/// buffer goes as any other.
fn let_structures_go(set: usize, dropped: Vec<Structures>) {
    STRUCTURE_BLOCKS[set][1].fetch_add(dropped.len() as u64, Ordering::Relaxed);
    if dropped.is_empty() {
        return;
    }
    let past = lock(&SPARE_BLOCKS).keep(dropped, now());
    for Structures(buffer, _) in past {
        crate::host::retire_resource(buffer);
    }
}

/// `crate::hwrt`'s `VICTORY_HW_RT_POOL`: blocks of structures with nothing
/// in them, kept for a structure of any [`Lived`] to be cut from rather than
/// let go and made anew in play, and made ahead off the paths that build
/// ([`spare_blocks_tick`]). A block comes here exactly when it would have
/// been retired: once every piece of it came back, which its owners do only
/// past the submissions that named it; a free piece of a block is used again
/// at once in the same way.
struct SpareBlocks<B> {
    on: bool,
    /// The most kept.
    most: usize,
    /// How many are kept ready: one more for each block made where a
    /// structure was asked for since the last tick, one less after
    /// [`SPARE_CALM_MS`] with none (at least 1).
    ready: usize,
    /// The blocks, and when each came (ms).
    blocks: Vec<(B, u64)>,
    /// When a block was last made where a structure was asked for, or
    /// `ready` last lowered.
    missed_at: u64,
    /// Blocks made where a structure was asked for since the last tick.
    missed: u64,
    /// Since the start: 0 taken, 1 made where a structure was asked for
    /// (none spare), 2 made ahead, 3 given back to it, 4 let go (past `most`
    /// as they came, or lain too long).
    counts: [u64; 5],
}

impl<B> SpareBlocks<B> {
    const fn new() -> Self {
        Self { on: false, most: 0, ready: 1, blocks: Vec::new(), missed_at: 0, missed: 0, counts: [0; 5] }
    }

    /// `dropped` blocks came back at `now`: those it keeps, and the rest to
    /// let go.
    fn keep(&mut self, dropped: Vec<B>, now: u64) -> Vec<B> {
        if !self.on {
            return dropped;
        }
        let mut past = Vec::new();
        for block in dropped {
            if self.blocks.len() < self.most {
                self.counts[3] += 1;
                self.blocks.push((block, now));
            } else {
                self.counts[4] += 1;
                past.push(block);
            }
        }
        past
    }

    /// A spare block, the one that came last; `None` (counted a miss when
    /// on): one is made there and then.
    fn take(&mut self) -> Option<B> {
        if !self.on {
            return None;
        }
        match self.blocks.pop() {
            Some((block, _)) => {
                self.counts[0] += 1;
                Some(block)
            }
            None => {
                self.counts[1] += 1;
                self.missed += 1;
                None
            }
        }
    }

    /// At `now`: how many blocks to make ahead, and the one to let go (the
    /// oldest past `ready` that has lain `idle_ms`).
    fn tick(&mut self, now: u64, idle_ms: u64) -> (usize, Option<B>) {
        if self.missed > 0 {
            self.ready = (self.ready + self.missed as usize).min(self.most);
            self.missed = 0;
            self.missed_at = now;
        } else if self.ready > 1 && now.saturating_sub(self.missed_at) >= SPARE_CALM_MS {
            self.ready -= 1;
            self.missed_at = now;
        }
        let gone = (self.blocks.len() > self.ready)
            .then(|| {
                let (i, _) = self.blocks.iter().enumerate().min_by_key(|(_, (_, at))| *at)?;
                (now.saturating_sub(self.blocks[i].1) >= idle_ms).then(|| self.blocks.remove(i).0)
            })
            .flatten();
        if gone.is_some() {
            self.counts[4] += 1;
        }
        (self.ready.saturating_sub(self.blocks.len()).min(SPARE_STEP), gone)
    }
}

/// [`SpareBlocks::ready`] is lowered after this long with no block made where
/// a structure was asked for (ms).
const SPARE_CALM_MS: u64 = 60_000;
/// The most blocks [`spare_blocks_tick`] makes at once.
const SPARE_STEP: usize = 2;

static SPARE_BLOCKS: Mutex<SpareBlocks<Structures>> = Mutex::new(SpareBlocks::new());

/// Turns the spare blocks of structures on (`VICTORY_HW_RT_POOL`), keeping
/// at most `most`.
pub(crate) fn spare_blocks_on(most: usize) {
    let mut spare = lock(&SPARE_BLOCKS);
    spare.on = true;
    spare.most = most.max(1);
}

/// `crate::hwrt`'s live `hw_rt_pool`: the spare blocks of structures on
/// (keeping at most `most`) or off. Off, the spare ones are let go (nobody
/// holds them: every piece of them came back past the submissions that
/// named it); how many.
pub(crate) fn spare_blocks_set(on: bool, most: usize) -> usize {
    let gone: Vec<Structures> = {
        let mut spare = lock(&SPARE_BLOCKS);
        spare.on = on;
        spare.most = most.max(1);
        if on { Vec::new() } else { spare.blocks.drain(..).map(|(b, _)| b).collect() }
    };
    let n = gone.len();
    for Structures(buffer, _) in gone {
        crate::host::retire_resource(buffer);
    }
    n
}

/// A spare block of structures for [`structure`]'s `make`, if the switch is
/// on and one is spare (else counted, and the caller makes one).
pub(crate) fn spare_block_take() -> Option<Structures> {
    lock(&SPARE_BLOCKS).take()
}

/// Off the paths that build (the report, each second): makes blocks ahead
/// with `make` while fewer than wanted are spare, and lets go one that lay
/// `idle_ms` past those. The lock is not held while a block is made or let
/// go.
pub(crate) fn spare_blocks_tick(idle_ms: u64, mut make: impl FnMut() -> Option<Structures>) {
    let (n, gone) = {
        let mut spare = lock(&SPARE_BLOCKS);
        if !spare.on {
            return;
        }
        spare.tick(now(), idle_ms)
    };
    if let Some(Structures(buffer, _)) = gone {
        crate::host::retire_resource(buffer);
    }
    for _ in 0..n {
        let Some(block) = make() else { break };
        let mut spare = lock(&SPARE_BLOCKS);
        spare.counts[2] += 1;
        let at = now();
        spare.blocks.push((block, at));
    }
}

/// For the report: spare blocks of structures now, kept ready, the most
/// kept, and [`SpareBlocks::counts`].
pub(crate) fn spare_blocks() -> (usize, usize, usize, [u64; 5]) {
    let spare = lock(&SPARE_BLOCKS);
    (spare.blocks.len(), spare.ready, spare.most, spare.counts)
}

/// A piece for a structure of `bytes` (rounded up to [`STRUCTURE_GRAIN`])
/// in the blocks of those that live as long (`lived`), the block's buffer
/// and the piece's GPU address; `make` makes a block when none has room.
/// `None` for one of more than half a block, or when `make` made none: the
/// structure then has a buffer of its own.
pub(crate) fn structure(
    bytes: u64,
    lived: Lived,
    make: impl FnMut() -> Option<Structures>,
) -> Option<(StructurePiece, ID3D12Resource, u64)> {
    let set = lived as usize;
    let len = bytes.max(1).next_multiple_of(STRUCTURE_GRAIN);
    let mut made = 0;
    let mut make = make;
    let (taken, dropped) = lock(&STRUCTURES[set]).take_piece(len, STRUCTURE_GRAIN, now(), Ripe::ALL, true, || {
        let block = make();
        made += u64::from(block.is_some());
        block
    });
    STRUCTURE_BLOCKS[set][0].fetch_add(made, Ordering::Relaxed);
    let_structures_go(set, dropped);
    let (piece, Structures(buffer, base), _) = taken?;
    STRUCTURES_HELD[set].fetch_add(piece.len, Ordering::Relaxed);
    Some((StructurePiece(piece, lived, AtomicBool::new(false)), buffer, base + piece.start))
}

/// The blocks of structures of one [`Lived`], for the report.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct StructureBlocks {
    /// Blocks alive.
    pub(crate) blocks: u64,
    /// Bytes structures hold in them.
    pub(crate) held: u64,
    /// Bytes of pieces given back that rest: none, a structure's piece is
    /// free at once ([`Pool::give_now`]). Read from the pool, to show it.
    pub(crate) resting: u64,
    /// Bytes free in them, and the largest free range of any.
    pub(crate) free: u64,
    pub(crate) largest: u64,
    /// Blocks made and given back since the start.
    pub(crate) made: u64,
    pub(crate) back: u64,
}

/// For the report: the blocks of structures, by [`Lived`] (short first).
pub(crate) fn structures() -> [StructureBlocks; LIVED] {
    std::array::from_fn(|set| {
        let pool = lock(&STRUCTURES[set]);
        let (free, largest) = pool.free();
        StructureBlocks {
            blocks: pool.blocks() as u64,
            held: STRUCTURES_HELD[set].load(Ordering::Relaxed),
            resting: pool.resting_bytes,
            free,
            largest,
            made: STRUCTURE_BLOCKS[set][0].load(Ordering::Relaxed),
            back: STRUCTURE_BLOCKS[set][1].load(Ordering::Relaxed),
        }
    })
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
    /// What it added to [`PAYLOAD`].
    payload: u64,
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
            PAYLOAD.fetch_sub(gone.payload, Ordering::Relaxed);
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
fn give_back_with(texture: &ID3D12Resource, piece: Piece, payload: u64) {
    let made = Box::into_raw(Box::new(Reclaim {
        methods: &RECLAIM.0,
        references: AtomicU32::new(1),
        piece,
        leaving: AtomicBool::new(false),
        payload,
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

/// `D3D12_RESOURCE_FLAG_USE_TIGHT_ALIGNMENT`.
const TIGHT: D3D12_RESOURCE_FLAGS = D3D12_RESOURCE_FLAGS(0x400);

/// Whether `device` places resources with tight alignment
/// (`D3D12_FEATURE_D3D12_TIGHT_ALIGNMENT`, a tier of 1 or more).
fn tight(device: &ID3D12Device) -> bool {
    static TIER: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *TIER.get_or_init(|| {
        let mut tier = 0i32;
        // SAFETY: the feature's data is one tier, written in place.
        let asked = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE(54), (&raw mut tier).cast(), size_of::<i32>() as u32)
        };
        let tier = if asked.is_ok() { tier } else { 0 };
        tracing::info!(tier, "pool: the host's tight alignment tier");
        tier
    }) >= 1
}

pub(crate) unsafe fn texture_with_growth(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    grow: bool,
) -> Option<ID3D12Resource> {
    // Asked with tight alignment where the host has it: the piece is then
    // what the host says the texture takes at the alignment it says, less
    // than 64 KiB for a small one (at 64 KiB each, 1.1 GB of 2.7 GB of
    // pieces was rounding), and as before for a large one. The host is asked
    // once and never refuses a texture for the flag, so the description the
    // size was asked for is the one the texture is made with
    // (`small_textures_placed_back_to_back_keep_their_own_bytes`).
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = 0;
    if tight(device) {
        d.Flags |= TIGHT;
    }
    let info = allocation_info(device, d);
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    // A block is a heap aligned to 64 KiB, and a piece's place in it is only
    // as aligned as that: a texture wanting more (a multisampled one wants
    // 4 MiB) would be misplaced. None comes here (the one caller sends only
    // single-sampled ones, and the heaps take no render targets); if one
    // ever does, this says so in a debug build.
    debug_assert!(info.Alignment <= 64 << 10, "a texture aligned past a block's 64 KiB: {}", info.Alignment);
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
            crate::host::made_by(crate::host::MadeBy::Heap, BLOCK);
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
            // (Never more than its piece: the report's difference is what
            // the piece's rounding costs.)
            let payload = footprint(device, &made).min(piece.len);
            PAYLOAD.fetch_add(payload, Ordering::Relaxed);
            give_back_with(&made, piece, payload);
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

    /// `VICTORY_HW_RT_POOL`'s spare blocks of structures: off, everything
    /// goes as before; on, blocks that come back are kept up to the most,
    /// taken last first, a miss raises how many are kept ready, and one that
    /// lay past those goes at a tick.
    #[test]
    fn spare_blocks_are_kept_made_ahead_and_let_go() {
        let mut off: SpareBlocks<u32> = SpareBlocks::new();
        assert_eq!(off.keep(vec![1, 2], 0), [1, 2]);
        assert_eq!(off.take(), None);
        assert_eq!(off.counts, [0; 5], "off: not counted");
        let mut on: SpareBlocks<u32> = SpareBlocks::new();
        (on.on, on.most) = (true, 3);
        assert_eq!(on.tick(0, 1000), (1, None), "one made ahead from the start");
        assert_eq!(on.take(), None, "none spare: a miss");
        assert_eq!(on.take(), None);
        assert_eq!(on.tick(10, 1000), (2, None), "two misses: three ready, at most two made at once");
        assert_eq!(on.ready, 3);
        assert_eq!(on.keep(vec![1, 2, 3, 4], 20), [4], "past the most");
        assert_eq!(on.take(), Some(3));
        assert!(on.keep(vec![3], 30).is_empty());
        assert_eq!(on.counts, [1, 2, 0, 4, 1]);
        // Calm for a while: fewer kept ready, and what lay past them goes.
        assert_eq!(on.tick(10 + SPARE_CALM_MS, 1000), (0, Some(1)));
        assert_eq!(on.ready, 2);
        assert_eq!(on.tick(10 + SPARE_CALM_MS + 1, 1000), (0, None), "the rest are the ready ones");
        assert_eq!(on.tick(10 + 2 * SPARE_CALM_MS + 1, 1000), (0, Some(2)));
        assert_eq!(on.ready, 1);
        assert_eq!(on.tick(10 + 4 * SPARE_CALM_MS, 1000), (0, None), "never fewer than one ready");
        assert_eq!(on.blocks.len(), 1);
    }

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

    /// A piece whose owner kept it past the card's last use of it is room
    /// the moment it comes back: the next taker gets its place at the same
    /// time, nothing rests, and a block it emptied goes past the kept ones.
    #[test]
    fn a_piece_given_back_now_is_used_again_at_once() {
        let mut pool: Pool<u32> = Pool::new(1, false);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let (a, _, _) = pool.take(BLOCK / 2, 4096, 7, make).0.unwrap();
        let (b, _, _) = pool.take(BLOCK / 2, 4096, 7, make).0.unwrap();
        assert_eq!((a.block, b.block, made.get()), (0, 0, 1));
        // The block is full: with `a` resting, the same bytes need another.
        assert!(pool.give_now(a, 7).is_empty());
        assert_eq!(pool.resting_bytes, 0);
        assert_eq!(pool.free(), (BLOCK / 2, BLOCK / 2));
        let (c, memory, again) = pool.take(BLOCK / 2, 4096, 7, make).0.unwrap();
        assert_eq!((c.block, c.start, memory, again), (a.block, a.start, 1, true));
        assert_eq!(made.get(), 1, "no new block for bytes just given back");
        // A second block, then both emptied: one is kept, the other comes
        // back to be let go, at once.
        let (d, _, _) = pool.take(BLOCK / 2, 4096, 7, make).0.unwrap();
        assert_eq!((d.block, made.get(), pool.blocks()), (1, 2, 2));
        assert!(pool.give_now(b, 8).is_empty());
        assert!(pool.give_now(c, 8).is_empty(), "the one empty block is kept");
        assert_eq!(pool.give_now(d, 8), vec![2]);
        assert_eq!((pool.blocks(), pool.free()), (1, (BLOCK, BLOCK)));
    }

    /// The same pieces given back with a rest are not room yet (what a
    /// structure's piece did before: 343 MB of them lay resting in a run).
    #[test]
    fn a_piece_given_back_with_a_rest_is_not_room_at_once() {
        let mut pool: Pool<u32> = Pool::new(1, false);
        let (a, _, _) = pool.take(BLOCK / 2, 4096, 7, || Some(1)).0.unwrap();
        pool.take(BLOCK / 2, 4096, 7, || Some(1)).0.unwrap();
        pool.give(a, 7);
        assert_eq!(pool.free(), (0, 0));
        let (c, memory, _) = pool.take(BLOCK / 2, 4096, 7, || Some(2)).0.unwrap();
        assert_eq!((c.block, memory), (1, 2));
    }

    /// Sparse blocks are marked for emptying emptiest first, and only as
    /// many as the others have room for with the reserve; none while the
    /// blocks are not sparse, and an empty one never. A block marked stays
    /// so, and counts in what the others must take.
    #[test]
    fn sparse_blocks_are_marked_only_while_the_others_have_room_for_what_they_hold() {
        const M: u64 = 1 << 20;
        let of = |held: &[u64]| -> Vec<(usize, u64, bool)> {
            held.iter().enumerate().map(|(i, &mb)| (i, mb * M, false)).collect()
        };
        // Eight half full: four go into the four that stay, three with
        // 64 MB kept free.
        assert_eq!(drain_pick(&of(&[32; 8]), 0), vec![0, 1, 2, 3]);
        assert_eq!(drain_pick(&of(&[32; 8]), 64 * M), vec![0, 1, 2]);
        // The emptiest first: 62 MB into the 96 MB free of blocks 0, 4, 6, 7.
        let uneven = of(&[40, 4, 30, 8, 40, 20, 40, 40]);
        assert_eq!(drain_pick(&uneven, 0), vec![1, 3, 5, 2]);
        // Two marked before: only what still fits beside them is added.
        let mut marked = uneven.clone();
        marked[1].2 = true;
        marked[3].2 = true;
        assert_eq!(drain_pick(&marked, 0), vec![5, 2]);
        // Less than four blocks' worth free, or a quarter at most: none.
        assert_eq!(drain_pick(&of(&[60, 10, 40, 20, 50, 30, 60, 60]), 0), Vec::<usize>::new());
        assert_eq!(drain_pick(&of(&[48; 20]), 0), Vec::<usize>::new());
        // An empty block is room, not one to empty.
        assert_eq!(drain_pick(&of(&[0, 32, 32, 32, 32, 32, 32, 32, 32]), 0), vec![1, 2, 3, 4, 5]);

        // In a pool: eight blocks made full, then each half emptied.
        let mut pool: Pool<u32> = Pool::new(1, false);
        let pieces: Vec<Piece> = (0..16).map(|_| pool.take(BLOCK / 2, 4096, 0, || Some(1)).0.unwrap().0).collect();
        assert_eq!(pool.blocks(), 8);
        for piece in pieces.iter().step_by(2) {
            assert!(pool.give_now(*piece, 0).is_empty());
        }
        pool.blocks[2].as_mut().unwrap().moved = 7;
        assert_eq!(pool.mark_draining(0), 4);
        assert_eq!(pool.draining(), (0..4).map(|i| (i, BLOCK / 2)).collect::<Vec<_>>());
        assert_eq!(pool.blocks[2].as_ref().unwrap().moved, 0, "counted from its marking");
        assert_eq!(pool.mark_draining(0), 0, "the four that stay have no room for a fifth");
    }

    /// What is moved out of a block being emptied goes into the fullest
    /// block that stays and has room; never into a block being emptied, and
    /// never into a new one.
    #[test]
    fn what_is_moved_goes_into_the_fullest_block_that_stays_and_never_a_new_or_marked_one() {
        let mut pool: Pool<u32> = Pool::new(1, false);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut take = |len: u64| pool.take(len, 4096, 0, make).0.unwrap().0;
        let (_a, b) = (take(BLOCK / 2), take(BLOCK / 2));
        let (c, f) = (take(BLOCK / 2), take(BLOCK / 4));
        let e = take(BLOCK / 2);
        assert_eq!((b.block, c.block, f.block, e.block), (0, 1, 1, 2));
        pool.give_now(b, 0);
        // Block 0 half full, block 1 three quarters, block 2 half and marked.
        pool.blocks[2].as_mut().unwrap().draining = true;
        let (p, memory) = pool.take_packed(BLOCK / 4, 4096).unwrap();
        assert_eq!((p.block, memory), (1, 2), "the fullest that has room");
        assert_eq!(pool.take_packed(BLOCK / 4, 4096).unwrap().0.block, 0);
        assert_eq!(pool.take_packed(BLOCK / 4, 4096).unwrap().0.block, 0);
        assert_eq!(pool.free(), (BLOCK / 2, BLOCK / 2), "what was taken is held");
        assert!(pool.take_packed(BLOCK / 4, 4096).is_none(), "the marked block's room is not taken");
        assert_eq!((pool.blocks(), made.get()), (3, 3));
        assert!(pool.blocks[2].as_ref().unwrap().draining);
        assert!(pool.take_packed(0, 4096).is_none());
        assert!(pool.take_packed(BLOCK / 2 + 4096, 4096).is_none());
    }

    /// A new piece is cut from a block being emptied only when no other
    /// has room, before a new block is made: counted, and the block is one
    /// that stays from then on.
    #[test]
    fn a_marked_block_is_cut_from_only_for_want_of_room_elsewhere() {
        let mut pool: Pool<u32> = Pool::new(1, false);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let (a, _, _) = pool.take(BLOCK / 2, 4096, 0, make).0.unwrap();
        pool.take(BLOCK / 2, 4096, 0, make).0.unwrap();
        pool.take(BLOCK / 2, 4096, 0, make).0.unwrap();
        pool.give_now(a, 0);
        // Both half full; block 0, the first looked at, is marked.
        pool.blocks[0].as_mut().unwrap().draining = true;
        let (p, _, _) = pool.take(BLOCK / 2, 4096, 0, make).0.unwrap();
        assert_eq!((p.block, pool.refilled), (1, 0));
        let (q, _, _) = pool.take(BLOCK / 2, 4096, 0, make).0.unwrap();
        assert_eq!((q.block, pool.refilled, made.get()), (0, 1, 2), "rather than a third block");
        assert!(!pool.blocks[0].as_ref().unwrap().draining);
    }

    /// The last piece of a block being emptied tells how it came to be
    /// empty: its content moved out, or all let go by its owners. A piece
    /// that is not the last, or of a block not marked, tells nothing.
    #[test]
    fn a_marked_block_emptied_tells_whether_its_content_was_moved_out() {
        let mut pool: Pool<u32> = Pool::new(1, false);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut take = |len: u64| pool.take(len, 4096, 0, make).0.unwrap().0;
        let (a, b, c, d) = (take(BLOCK / 2), take(BLOCK / 2), take(BLOCK / 2), take(BLOCK / 2));
        let e = take(BLOCK / 2);
        assert_eq!((b.block, c.block, d.block, e.block), (0, 1, 1, 2));
        for i in [0, 1] {
            pool.blocks[i].as_mut().unwrap().draining = true;
        }
        pool.blocks[0].as_mut().unwrap().moved = a.len;
        assert_eq!(pool.give_marked(a, 0), (Vec::new(), None), "not the last");
        assert_eq!(pool.give_marked(b, 0), (Vec::new(), Some(true)), "empty, and the one kept");
        assert!(!pool.blocks[0].as_ref().unwrap().draining, "an empty block is no longer one being emptied");
        assert_eq!(pool.give_marked(c, 0), (Vec::new(), None));
        assert_eq!(pool.give_marked(d, 0), (vec![2], Some(false)), "by itself, and given back");
        assert_eq!(pool.give_marked(e, 0), (vec![3], None), "not marked");
    }

    /// Why structures that soon go have blocks of their own
    /// (`structure`'s `Lived`): cut from the blocks of those that stay, each
    /// leaves a hole and no block is ever empty; in their own, their blocks
    /// come back whole.
    #[test]
    fn short_lived_pieces_in_blocks_of_their_own_leave_whole_blocks() {
        const PIECE: u64 = BLOCK / 8;
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        // Together: a short one, a long one, and so on over three blocks.
        let mut one: Pool<u32> = Pool::new(1, false);
        let mut short = Vec::new();
        for i in 0..24 {
            let (p, _, _) = one.take(PIECE, 4096, 0, make).0.unwrap();
            if i % 2 == 0 {
                short.push(p);
            }
        }
        assert_eq!(one.blocks(), 3);
        let back: usize = short.into_iter().map(|p| one.give_now(p, 1).len()).sum();
        assert_eq!((back, one.blocks()), (0, 3), "half of every block is holes; none is empty");
        assert_eq!(one.free(), (12 * PIECE, PIECE));
        assert_eq!(one.deciles(), [0, 0, 0, 0, 0, 3, 0, 0, 0, 0]);
        // Apart: the same twenty-four pieces, each kind in its own pool.
        made.set(0);
        let mut pools: [Pool<u32>; 2] = [Pool::new(1, false), Pool::new(1, false)];
        let mut short = Vec::new();
        let mut blocks = [Vec::new(), Vec::new()];
        for i in 0..24 {
            let (p, memory, _) = pools[i % 2].take(PIECE, 4096, 0, make).0.unwrap();
            blocks[i % 2].push(memory);
            if i % 2 == 0 {
                short.push(p);
            }
        }
        assert!(blocks[0].iter().all(|b| !blocks[1].contains(b)), "no block holds both kinds");
        assert_eq!((pools[0].blocks(), pools[1].blocks()), (2, 2));
        let back: usize = short.into_iter().map(|p| pools[0].give_now(p, 1).len()).sum();
        // One of the two is kept empty for the next short-lived ones.
        assert_eq!((back, pools[0].blocks(), pools[0].free()), (1, 1, (BLOCK, BLOCK)));
        assert_eq!((pools[1].blocks(), pools[1].free()), (2, (4 * PIECE, 4 * PIECE)));
        assert_eq!(pools[1].deciles(), [0, 0, 0, 0, 0, 1, 0, 0, 0, 1]);
    }

    #[test]
    fn the_texture_blocks_line_says_fill_room_and_rounding() {
        let deciles = [1, 0, 0, 0, 0, 2, 0, 0, 0, 4];
        let bytes = [300 << 20, 20 << 20, 128 << 20, 3 << 20];
        assert_eq!(
            texture_blocks_words(deciles, bytes, Some(210 << 20)),
            "texture blocks 7 (448 MB) by the tenth of them textures hold, 0-10 % first: [1 0 0 0 0 2 0 0 0 4]; \
             textures hold 300 MB, 20 MB given back and resting, 128 MB free (the largest free range 3072 KB); the \
             textures' copy footprints 210 MB in those 300 MB of pieces (90 MB lost to the pieces' rounding)"
        );
        assert!(texture_blocks_words(deciles, bytes, None).ends_with("(a diagnostics build measures them)"));
    }

    /// A staging piece rests [`STAGING_REST`] where a texture's rests
    /// [`REST`]: the upload heap is reused and retired sooner during
    /// streaming bursts (upstream #393; `VICTORY_STAGING_REST=1`, on in
    /// tests).
    #[test]
    fn a_staging_piece_rests_less_than_a_texture_piece() {
        let mut staging: Pool<u32> = Pool::with_rest(STAGING_KEPT, false, true);
        let mut textures: Pool<u32> = Pool::new(64, true);
        let mut next = 0u32;
        let mut make = || {
            next += 1;
            Some(next)
        };
        let (stg, _, _) = staging.take(24 << 20, 65536, 100, &mut make).0.unwrap();
        let (tex, _, _) = textures.take(24 << 20, 65536, 100, &mut make).0.unwrap();
        staging.give(stg, 100);
        textures.give(tex, 100);
        staging.reclaim(100 + STAGING_REST - 1, 0, true, 0);
        assert!(staging.resting_bytes > 0);
        staging.reclaim(100 + STAGING_REST, 0, true, 0);
        assert_eq!(staging.resting_bytes, 0);
        textures.reclaim(100 + STAGING_REST, 0, true, 0);
        assert!(textures.resting_bytes > 0);
        textures.reclaim(100 + REST, 0, true, 0);
        assert_eq!(textures.resting_bytes, 0);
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
        // For want of room: a block just emptied by the fence serves the take
        // first, and only empty blocks still past `SPARE` are retired.
        let (mut pool, made, taken) = full(true, blocks + 1);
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
        assert_eq!(dropped, vec![(blocks + 1) as u32]);
        let (p, _, again) = taken.unwrap();
        assert_eq!((p.block, p.start, p.len, again), (0, 0, BLOCK / 2, true));
        // 1 occupied block + SPARE empty spares remain; no new block made.
        assert_eq!(
            (pool.blocks(), made.get()),
            (SPARE + 1, (blocks + 1) as u32)
        );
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

    /// Small textures placed back to back in one heap, each at the size and
    /// alignment the device reports for the way it was asked (alignment 0,
    /// alignment 4 KiB, the tight flag), keep their own bytes: every level
    /// of each is written with bytes of its own and read back by a copy,
    /// then read by a shader through a view of the whole chain and through
    /// one of each level, which must see what it sees of the same texture
    /// on a 64 KiB multiple. A texture the card lays out outside the bytes
    /// it reported lands on a neighbour. The first piece starts 0x6000 into
    /// its heap and is a 256x256 block-compressed texture of 7 levels: the
    /// kind and the place of the two device losses of 2026-11-25 with small
    /// textures at 4 KiB, whose cause was not proven (they do not happen
    /// here).
    #[test]
    fn small_textures_placed_back_to_back_keep_their_own_bytes() {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let Some(host) = crate::host::host() else {
            return;
        };
        let device = &host.device;
        let tex = |format, side: u32, levels: u16, layers: u16| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(side),
            Height: side,
            DepthOrArraySize: layers,
            MipLevels: levels,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let kinds = [
            ("BC1 256 7 levels", tex(DXGI_FORMAT_BC1_UNORM, 256, 7, 1)),
            ("BC3 256 7 levels", tex(DXGI_FORMAT_BC3_UNORM, 256, 7, 1)),
            ("BC7 256 9 levels", tex(DXGI_FORMAT_BC7_UNORM, 256, 9, 1)),
            ("BC7 128 8 levels", tex(DXGI_FORMAT_BC7_UNORM, 128, 8, 1)),
            ("BC1 64 7 levels", tex(DXGI_FORMAT_BC1_UNORM, 64, 7, 1)),
            ("BC3 4 1 level", tex(DXGI_FORMAT_BC3_UNORM, 4, 1, 1)),
            ("RGBA8 64 1 level", tex(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 1, 1)),
            ("RGBA8 64 7 levels", tex(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 7, 1)),
            ("RGBA8 128 1 level", tex(DXGI_FORMAT_R8G8B8A8_UNORM, 128, 1, 1)),
            ("BC1 256 1 level, 4 layers", tex(DXGI_FORMAT_BC1_UNORM, 256, 1, 4)),
            ("BC7 512 10 levels", tex(DXGI_FORMAT_BC7_UNORM, 512, 10, 1)),
        ];
        let modes = [
            ("alignment 0", 0u64, D3D12_RESOURCE_FLAG_NONE),
            ("alignment 4 KiB", 4096, D3D12_RESOURCE_FLAG_NONE),
            ("the tight flag", 0, TIGHT),
        ];
        // Two texels of one level through one view, to `seen`.
        const READ: &str = r#"
#define RS "DescriptorTable(SRV(t0)), RootConstants(num32BitConstants=4, b0), UAV(u0)"
Texture2DArray<float4> tex : register(t0);
cbuffer C : register(b0) { uint level; uint layer; uint slot; uint side; };
RWStructuredBuffer<float4> seen : register(u0);
[RootSignature(RS)] [numthreads(1, 1, 1)]
void main() {
    seen[slot * 2] = tex.Load(int4(0, 0, layer, level));
    seen[slot * 2 + 1] = tex.Load(int4(side / 2, side / 2, layer, level));
}
"#;
        // What the shader saw of (kind and round, whole chain or one level,
        // subresource) with the texture on a 64 KiB multiple.
        let mut reference: std::collections::HashMap<(usize, bool, usize), [u32; 8]> = std::collections::HashMap::new();
        let mut compared = 0usize;
        // The byte of texture `t`, subresource `s`, row `r`, column `b`.
        let byte = |t: usize, s: usize, r: usize, b: usize| {
            (t.wrapping_mul(131) ^ s.wrapping_mul(31) ^ r.wrapping_mul(7) ^ b.wrapping_mul(3)).wrapping_add(t + s) as u8
        };
        // SAFETY: plain creations and calls on a live device throughout; the
        // mappings are of buffers this test owns and are written and read
        // inside their sizes.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut signalled = 0u64;
            let (root, pso) = {
                use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
                let mut code = None;
                let mut errors: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
                let compiled = D3DCompile(
                    READ.as_ptr().cast(),
                    READ.len(),
                    windows::core::s!("read"),
                    None,
                    None,
                    windows::core::s!("main"),
                    windows::core::s!("cs_5_1"),
                    0,
                    0,
                    &mut code,
                    Some(&mut errors),
                );
                if let Some(errors) = errors {
                    let text = std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize());
                    println!("{}", String::from_utf8_lossy(text));
                }
                compiled.unwrap();
                let code = code.unwrap();
                let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
                let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).unwrap();
                let pso: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                        ..Default::default()
                    })
                    .unwrap();
                (root, pso)
            };
            let turn = |resource: &ID3D12Resource, before, after| D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(resource),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: before,
                        StateAfter: after,
                    }),
                },
            };
            let buffer = |bytes: u64, kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, flags: D3D12_RESOURCE_FLAGS| {
                let mut made: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: bytes,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            Flags: flags,
                            ..Default::default()
                        },
                        state,
                        None,
                        &mut made,
                    )
                    .unwrap();
                made.unwrap()
            };
            let mut failures: Vec<String> = Vec::new();
            for (mode, alignment, flags) in modes {
                let heap = {
                    let mut heap: Option<ID3D12Heap> = None;
                    device
                        .CreateHeap(
                            &D3D12_HEAP_DESC {
                                SizeInBytes: 16 << 20,
                                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                                Alignment: 0,
                                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                            },
                            &mut heap,
                        )
                        .unwrap();
                    heap.unwrap()
                };
                // Each kind three times over, so that every kind has every
                // other as a neighbour on some side.
                struct Placed {
                    name: &'static str,
                    /// The kind and the round: the same bytes go into it
                    /// however it is placed.
                    key: usize,
                    desc: D3D12_RESOURCE_DESC,
                    texture: ID3D12Resource,
                    layouts: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
                    rows: Vec<u32>,
                    row_bytes: Vec<u64>,
                    base: u64,
                    at: u64,
                    len: u64,
                }
                let mut placed: Vec<Placed> = Vec::new();
                // Not on a 64 KiB multiple, where the alignment allows it.
                let mut cursor = 0x6000u64;
                let mut total = 0u64;
                for round in 0..3 {
                    for (i, (name, desc)) in kinds.iter().enumerate() {
                        let (name, mut d) = (*name, *desc);
                        // Other neighbours each round.
                        if (i + round) % 3 == 2 && round != 0 {
                            continue;
                        }
                        d.Alignment = alignment;
                        d.Flags = flags;
                        let info = device.GetResourceAllocationInfo(0, &[d]);
                        if info.SizeInBytes == u64::MAX {
                            if round == 0 {
                                println!("{mode}: {name}: refused by the device");
                            }
                            continue;
                        }
                        if round == 0 {
                            println!("{mode}: {name}: {} bytes at {}", info.SizeInBytes, info.Alignment);
                        }
                        let at = cursor.next_multiple_of(info.Alignment.max(1));
                        let mut made: Option<ID3D12Resource> = None;
                        if let Err(e) = device.CreatePlacedResource(&heap, at, &d, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made) {
                            println!("{mode}: {name}: not placed at {at:#x}: {e}");
                            continue;
                        }
                        cursor = at + info.SizeInBytes;
                        let subs = usize::from(d.MipLevels) * usize::from(d.DepthOrArraySize);
                        let mut layouts = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); subs];
                        let (mut rows, mut row_bytes, mut bytes) = (vec![0u32; subs], vec![0u64; subs], 0u64);
                        device.GetCopyableFootprints(
                            &d,
                            0,
                            subs as u32,
                            0,
                            Some(layouts.as_mut_ptr()),
                            Some(rows.as_mut_ptr()),
                            Some(row_bytes.as_mut_ptr()),
                            Some(&raw mut bytes),
                        );
                        placed.push(Placed { name, key: i * 3 + round, desc: d, texture: made.unwrap(), layouts, rows, row_bytes, base: total, at, len: info.SizeInBytes });
                        total += bytes.next_multiple_of(512);
                    }
                }
                println!("{mode}: {} textures in {} KiB of the heap", placed.len(), (cursor - 0x6000) >> 10);
                let none = D3D12_RESOURCE_FLAG_NONE;
                let up = buffer(total, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, none);
                let back = buffer(total, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, none);
                let reads: usize = placed.iter().map(|p| p.layouts.len() * 2).sum();
                let seen = buffer(
                    reads as u64 * 32,
                    D3D12_HEAP_TYPE_DEFAULT,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                );
                let seen_back = buffer(reads as u64 * 32, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, none);
                let views: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: reads as u32,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .unwrap();
                let mut data = std::ptr::null_mut();
                up.Map(0, None, Some(&raw mut data)).unwrap();
                let bytes = std::slice::from_raw_parts_mut(data.cast::<u8>(), total as usize);
                for p in &placed {
                    let t = p.key;
                    for (s, layout) in p.layouts.iter().enumerate() {
                        for r in 0..p.rows[s] as usize {
                            let row = (p.base + layout.Offset) as usize + r * layout.Footprint.RowPitch as usize;
                            for b in 0..p.row_bytes[s] as usize {
                                bytes[row + b] = byte(t, s, r, b);
                            }
                        }
                    }
                }
                up.Unmap(0, None);
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: index as u32 },
                };
                let rows_of = |buffer: &ID3D12Resource, p: &Placed, s: usize| {
                    let mut footprint = p.layouts[s];
                    footprint.Offset += p.base;
                    D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                    }
                };
                // All written first, then all read: a texture written over
                // by a later neighbour shows.
                for p in &placed {
                    for s in 0..p.layouts.len() {
                        list.CopyTextureRegion(&part(&p.texture, s), 0, 0, 0, &rows_of(&up, p, s), None);
                    }
                }
                for p in &placed {
                    list.ResourceBarrier(&[turn(&p.texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                }
                for p in &placed {
                    for s in 0..p.layouts.len() {
                        list.CopyTextureRegion(&rows_of(&back, p, s), 0, 0, 0, &part(&p.texture, s), None);
                    }
                }
                // Then every level of each is read by a shader, through a
                // view of the whole chain and through one of that level.
                for p in &placed {
                    list.ResourceBarrier(&[turn(
                        &p.texture,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    )]);
                }
                list.SetDescriptorHeaps(&[Some(views.clone())]);
                list.SetComputeRootSignature(&root);
                list.SetPipelineState(&pso);
                list.SetComputeRootUnorderedAccessView(2, seen.GetGPUVirtualAddress());
                let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
                let (cpu, gpu) = (views.GetCPUDescriptorHandleForHeapStart(), views.GetGPUDescriptorHandleForHeapStart());
                let mut slots: Vec<(usize, bool, usize)> = Vec::new();
                for p in &placed {
                    let (levels, layers) = (u32::from(p.desc.MipLevels), u32::from(p.desc.DepthOrArraySize));
                    for s in 0..p.layouts.len() {
                        let (level, layer) = (s as u32 % levels, s as u32 / levels);
                        let side = (p.desc.Width as u32 >> level).max(1);
                        for whole in [true, false] {
                            let slot = slots.len();
                            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                Format: p.desc.Format,
                                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                                        MostDetailedMip: if whole { 0 } else { level },
                                        MipLevels: if whole { levels } else { 1 },
                                        FirstArraySlice: 0,
                                        ArraySize: layers,
                                        PlaneSlice: 0,
                                        ResourceMinLODClamp: 0.0,
                                    },
                                },
                            };
                            device.CreateShaderResourceView(
                                &p.texture,
                                Some(&view),
                                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu.ptr + slot * step },
                            );
                            list.SetComputeRootDescriptorTable(0, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu.ptr + (slot * step) as u64 });
                            let constants = [if whole { level } else { 0 }, layer, slot as u32, side];
                            list.SetComputeRoot32BitConstants(1, 4, constants.as_ptr().cast(), 0);
                            list.Dispatch(1, 1, 1);
                            slots.push((p.key, whole, s));
                        }
                    }
                }
                list.ResourceBarrier(&[turn(&seen, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyResource(&seen_back, &seen);
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                signalled += 1;
                queue.Signal(&fence, signalled).unwrap();
                // (A null event: the call returns when the fence is there.)
                fence.SetEventOnCompletion(signalled, windows::Win32::Foundation::HANDLE::default()).unwrap();
                if let Err(e) = device.GetDeviceRemovedReason() {
                    failures.push(format!("{mode}: the device was removed: {e}"));
                    break;
                }
                let mut data = std::ptr::null_mut();
                back.Map(0, None, Some(&raw mut data)).unwrap();
                let bytes = std::slice::from_raw_parts(data.cast::<u8>(), total as usize);
                for (t, p) in placed.iter().enumerate() {
                    let wrong = p.layouts.iter().enumerate().find(|&(s, layout)| {
                        (0..p.rows[s] as usize).any(|r| {
                            let row = (p.base + layout.Offset) as usize + r * layout.Footprint.RowPitch as usize;
                            (0..p.row_bytes[s] as usize).any(|b| bytes[row + b] != byte(p.key, s, r, b))
                        })
                    });
                    if let Some((s, _)) = wrong {
                        failures.push(format!(
                            "{mode}: texture {t} ({}) at {:#x}, {} bytes: subresource {s} does not hold its bytes",
                            p.name, p.at, p.len
                        ));
                    }
                }
                back.Unmap(0, None);
                let mut data = std::ptr::null_mut();
                seen_back.Map(0, None, Some(&raw mut data)).unwrap();
                let texels = std::slice::from_raw_parts(data.cast::<[u32; 8]>(), reads);
                let first = reference.is_empty();
                let mut differ = 0usize;
                for (slot, at) in slots.iter().enumerate() {
                    if first {
                        reference.insert(*at, texels[slot]);
                    } else if let Some(there) = reference.get(at) {
                        compared += 1;
                        if *there != texels[slot] {
                            differ += 1;
                            if differ <= 8 {
                                let name = placed.iter().find(|p| p.key == at.0).map_or("", |p| p.name);
                                failures.push(format!(
                                    "{mode}: {name} (key {}), {} view, subresource {}: the shader read {:x?}, on a 64 KiB multiple {:x?}",
                                    at.0,
                                    if at.1 { "whole" } else { "one level" },
                                    at.2,
                                    texels[slot],
                                    there
                                ));
                            }
                        }
                    }
                }
                println!("{mode}: {} shader reads, {differ} differ from those on a 64 KiB multiple", slots.len());
                seen_back.Unmap(0, None);
            }
            // The reads say something: the shader wrote, and what it read
            // differs from texture to texture.
            let distinct: std::collections::HashSet<[u32; 8]> = reference.values().copied().collect();
            println!("{} reference reads, {} distinct, {compared} compared", reference.len(), distinct.len());
            assert!(distinct.len() > reference.len() / 4, "the shader's reads say nothing");
            assert!(compared > 100);
            assert!(failures.is_empty(), "{failures:#?}");
        }
    }
}
