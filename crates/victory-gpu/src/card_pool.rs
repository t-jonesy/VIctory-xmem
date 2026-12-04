//! Small device-local buffers placed together. Every buffer `Host::uav_buffer`
//! makes is a committed resource, and the AMD driver gives each committed
//! resource in local memory 256 KiB of the card however small it is. An RMV
//! trace of a foxhound run (2026-12-01, RX 7800 XT, Series X profile at 1440p,
//! 2.3 minutes into the world) had 8,622 such allocations, 2,156 MB of the card
//! holding 463 MB of buffers, while the 4 MiB blocks beside them were 90% full.
//! Most were:
//! - title buffers' card copies of 64 KiB (`crate::shadow`, `crate::ahead`);
//! - indirect batch buffers of 64 KiB, two or three per host list
//!   (`HostList::batch_place`);
//! - a list's indirect budget, 256 bytes (`HostList::make_card_budget`);
//! - a card copy's piece hashes, a few dozen bytes.
//!
//! Buffers of [`MOST`] bytes or less are placed in [`BLOCK`]-byte heaps of
//! their own instead, at [`SLOT`] multiples (a buffer's own alignment).
//!
//! The pool keeps a reference to each buffer it placed. A slot is free again
//! once that reference is the last one: no copy, list or heap slot holds the
//! buffer, so no work recorded or in flight can read it ([`Pool::reclaim`]).
//! Owners just drop their buffers, as they did committed ones.
//!
//! `VICTORY_CARD_POOL=0`: every such buffer committed, as before.

use std::collections::HashMap;
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

/// Bytes of one heap.
const BLOCK: u64 = 4 << 20;
/// Bytes of one slot: a buffer's placement alignment.
const SLOT: u64 = 64 << 10;
/// Slots in a block: one bit each in [`Block::used`].
const SLOTS: u32 = (BLOCK / SLOT) as u32;
/// The largest buffer placed here (four slots).
pub(crate) const MOST: u64 = 256 << 10;
/// Free slots are looked for among buffers nothing holds at most this often,
/// unless there is no room without them.
const RECLAIM_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

struct Block {
    heap: ID3D12Heap,
    used: u64,
}

#[derive(Default)]
struct Pool {
    blocks: Vec<Block>,
    /// Each buffer placed (by raw pointer), the pool's own reference to it,
    /// its block, first slot and slots.
    live: HashMap<usize, (ID3D12Resource, usize, u32, u32)>,
    reclaimed: Option<std::time::Instant>,
}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

/// Heaps made (never given back), for the VRAM governor's line.
static HEAPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The card's memory the pool's heaps take, in bytes.
pub(crate) fn bytes() -> u64 {
    HEAPS.load(std::sync::atomic::Ordering::Relaxed) * BLOCK
}

/// Whether small buffers are placed here (`VICTORY_CARD_POOL=0`: no).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_POOL").is_none_or(|v| v != "0"))
}

/// The bits of `n` slots from `first`.
fn mask(first: u32, n: u32) -> u64 {
    (if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }) << first
}

impl Pool {
    /// The slots of buffers only the pool holds any more are free again.
    fn reclaim(&mut self) {
        self.reclaimed = Some(std::time::Instant::now());
        let blocks = &mut self.blocks;
        self.live.retain(|_, (buffer, block, first, n)| {
            if crate::host::references(buffer) <= 1 {
                blocks[*block].used &= !mask(*first, *n);
                false
            } else {
                true
            }
        });
    }

    /// A block and its first slot of `n` free ones in a row.
    fn room(&self, n: u32) -> Option<(usize, u32)> {
        self.blocks.iter().enumerate().find_map(|(b, block)| {
            (0..=SLOTS - n)
                .find(|&first| block.used & mask(first, n) == 0)
                .map(|first| (b, first))
        })
    }

    /// Room for `n` slots: in a block there, else after a reclaim, else in a
    /// new block.
    fn place(&mut self, device: &ID3D12Device, n: u32) -> Option<(usize, u32)> {
        if self.reclaimed.is_none_or(|t| t.elapsed() >= RECLAIM_EVERY) {
            self.reclaim();
        }
        if let Some(at) = self.room(n) {
            return Some(at);
        }
        self.reclaim();
        if let Some(at) = self.room(n) {
            return Some(at);
        }
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BLOCK,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation of a device-local heap.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            tracing::warn!(error = %e, "no heap for small buffers; committed ones are made");
            return None;
        }
        self.blocks.push(Block {
            heap: heap?,
            used: 0,
        });
        HEAPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.blocks.len() % 16 == 1 {
            let used: u64 = self
                .blocks
                .iter()
                .map(|b| u64::from(b.used.count_ones()) * SLOT)
                .sum();
            tracing::info!(
                blocks = self.blocks.len(),
                mb = (self.blocks.len() as u64 * BLOCK) >> 20,
                used_mb = used >> 20,
                buffers = self.live.len(),
                "small device-local buffers: a heap more (VICTORY_CARD_POOL)"
            );
        }
        Some((self.blocks.len() - 1, 0))
    }
}

/// A buffer of `size` bytes in the card's own memory that shaders may write
/// and indirect execution may read, starting in the common state (as
/// `Host::uav_buffer` makes one), placed in a shared heap; `None` if it is
/// too big for the pool, the pool is off, or the heap or the buffer could
/// not be made (the caller then makes a committed one).
pub(crate) fn buffer(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
    if !on() || size == 0 || size > MOST {
        return None;
    }
    let n = size.div_ceil(SLOT) as u32;
    let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let pool = guard.get_or_insert_with(Pool::default);
    let (block, first) = pool.place(device, n)?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a buffer at a 64 KiB multiple of a buffer heap, inside it, over
    // slots no live buffer has.
    let made = unsafe {
        device.CreatePlacedResource(
            &pool.blocks[block].heap,
            u64::from(first) * SLOT,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buffer,
        )
    };
    if let Err(e) = made {
        tracing::warn!(error = %e, size, "no placed small buffer; a committed one is made");
        return None;
    }
    let buffer = buffer?;
    pool.blocks[block].used |= mask(first, n);
    pool.live
        .insert(buffer.as_raw() as usize, (buffer.clone(), block, first, n));
    Some(buffer)
}

/// Blocks made, and the bytes of the slots in use.
#[cfg(test)]
fn census() -> (usize, u64) {
    let guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map_or((0, 0), |p| {
        (
            p.blocks.len(),
            p.blocks
                .iter()
                .map(|b| u64::from(b.used.count_ones()) * SLOT)
                .sum(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_cover_the_slots_asked() {
        assert_eq!(mask(0, 1), 1);
        assert_eq!(mask(3, 2), 0b11000);
        assert_eq!(mask(0, 64), u64::MAX);
        assert_eq!(mask(60, 4), 0xf << 60);
    }

    #[test]
    fn room_finds_runs_of_free_slots() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let mut pool = Pool::default();
        assert_eq!(pool.room(1), None, "no blocks");
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BLOCK,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        unsafe { host.device.CreateHeap(&desc, &mut heap) }.unwrap();
        pool.blocks.push(Block {
            heap: heap.unwrap(),
            used: 0b1011,
        });
        assert_eq!(pool.room(1), Some((0, 2)));
        assert_eq!(pool.room(2), Some((0, 4)));
        pool.blocks[0].used = u64::MAX >> 1;
        assert_eq!(pool.room(1), Some((0, 63)));
        assert_eq!(pool.room(2), None);
    }

    /// A slot is placed again only once nothing but the pool holds the buffer
    /// that was there.
    #[test]
    fn a_slot_is_taken_again_only_when_nothing_holds_its_buffer() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let at = |r: &ID3D12Resource| unsafe { r.GetGPUVirtualAddress() };
        let held = buffer(&host.device, 64 << 10).expect("placed");
        let place = at(&held);
        // Many more while it is held: none lands on its slot.
        let others: Vec<_> = (0..200)
            .map(|_| buffer(&host.device, 256).expect("placed"))
            .collect();
        assert!(
            others.iter().all(|o| at(o) != place),
            "a held buffer's slot is not given out"
        );
        drop(others);
        drop(held);
        // Not held any more: its slot (and the others') come back.
        let mut guard = POOL.lock().unwrap();
        guard.as_mut().unwrap().reclaim();
        drop(guard);
        assert!(
            census().1 < 200 * SLOT,
            "the dropped buffers' slots are free again"
        );
    }
}
