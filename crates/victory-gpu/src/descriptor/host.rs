//! Host descriptor heaps behind the title's shader-visible heaps (decision
//! 0007, step 3). Translated shaders index the heaps directly at the
//! title's descriptor positions, so each host heap keeps the title heap's
//! order: slot `i` is made from what the title wrote at slot `i`, when it
//! writes it (view creation and descriptor copies) and again when a draw
//! reads it through a table and finds the slot changed.

use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{VIEW_TAG, View, view_at};
use crate::host::host;

/// A set of a heap's slots, a bit for each: no lock (a pass that went through
/// a set of 70,000 under its lock kept everyone who writes slots waiting for
/// 5 ms of a frame, timeline thin-6).
struct Slots(Vec<std::sync::atomic::AtomicU64>);

impl Slots {
    fn new(count: usize) -> Self {
        let mut bits = Vec::new();
        bits.resize_with(count.div_ceil(64), Default::default);
        Slots(bits)
    }

    fn put(&self, slot: u32) {
        if let Some(bits) = self.0.get(slot as usize / 64) {
            bits.fetch_or(1 << (slot % 64), std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Whether it is there.
    fn has(&self, slot: u32) -> bool {
        self.0.get(slot as usize / 64).is_some_and(|bits| {
            bits.load(std::sync::atomic::Ordering::Acquire) & 1 << (slot % 64) != 0
        })
    }

    /// Whether it was there.
    fn remove(&self, slot: u32) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let bit = 1 << (slot % 64);
        self.0.get(slot as usize / 64).is_some_and(|bits| {
            bits.load(Acquire) & bit != 0 && bits.fetch_and(!bit, AcqRel) & bit != 0
        })
    }

    fn of(n: usize, mut bits: u64, out: &mut Vec<u32>) {
        while bits != 0 {
            out.push(n as u32 * 64 + bits.trailing_zeros());
            bits &= bits - 1;
        }
    }

    /// The set slots selected by the same mask in each 64-slot word, in order.
    fn all(&self, mask: u64) -> Vec<u32> {
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            Self::of(
                n,
                bits.load(std::sync::atomic::Ordering::Acquire) & mask,
                &mut out,
            );
        }
        out
    }

    /// One part of a round-robin scan. The pattern repeats at every word boundary.
    fn part<const PARTS: u32>(&self, part: u32) -> Vec<u32> {
        const { assert!(PARTS > 0 && u64::BITS % PARTS == 0) };
        if part >= PARTS {
            return Vec::new();
        }
        let mask = (part..u64::BITS)
            .step_by(PARTS as usize)
            .fold(0, |mask, bit| mask | (1 << bit));
        self.all(mask)
    }

    /// All of them, and none is left.
    fn take(&self) -> Vec<u32> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            if bits.load(Acquire) != 0 {
                Self::of(n, bits.swap(0, AcqRel), &mut out);
            }
        }
        out
    }
}

/// The record each slot of a heap was last made from, and a lock for every
/// few thousandth of the slots: whoever makes a slot holds its lock, and no
/// other.
///
/// One lock for the heap was what everything of a frame waited for once the
/// lists were translated by threads of ours: half of what those did, two
/// thirds of the heaps' records and half of the pass over the buffer views
/// (profile thin-2).
struct Made {
    keys: Vec<std::sync::atomic::AtomicU64>,
    locks: Box<[Mutex<()>]>,
}

impl Made {
    const LOCKS: usize = 1 << 14;

    fn new(count: usize) -> Self {
        let mut keys = Vec::new();
        keys.resize_with(count, Default::default);
        Made {
            keys,
            locks: (0..Self::LOCKS).map(|_| Mutex::new(())).collect(),
        }
    }

    /// The lock slot `index` is made under. Neighbours have different ones,
    /// and so have the slots that threads which go through parts of a heap in
    /// step are at (with one of 512 by the slot's lowest bits, they stood 2 to
    /// 4 ms a frame of each in each other's way, run b5-small).
    fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
        let lock = index.wrapping_mul(0x9E37_79B1) as usize >> (32 - 14);
        self.locks[lock].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, index: u32) -> Option<u64> {
        Some(
            self.keys
                .get(index as usize)?
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Under the slot's lock.
    fn set(&self, index: u32, key: u64) {
        if let Some(k) = self.keys.get(index as usize) {
            k.store(key, std::sync::atomic::Ordering::Release);
        }
    }
}

pub(crate) struct HostHeap {
    pub(crate) materials: crate::material_demand::Demand,
    pub(crate) buffer_sweep: Mutex<crate::draw::BufferSweep>,
    pub(crate) heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: u32,
    /// Slots mirroring the title's; view heaps have `dynamic` more.
    count: u32,
    /// Dynamic slots past `count`: [`DYNAMIC`] in view heaps, none in
    /// sampler heaps. (Upstream falls back to 2^16 on a capped host heap;
    /// ours keeps 2^18 there: 2^16 and 2^17 both ran out in this title.)
    dynamic: u32,
    sampler: bool,
    /// Where the raw twins of the title's slots start
    /// (`victory_shader::emit::raw_views`; 0: there are none), and which of
    /// them are not null.
    raw: u32,
    twins: Vec<std::sync::atomic::AtomicBool>,
    /// When each slot was written last (with `crate::book`; else empty).
    #[cfg(feature = "diagnostics")]
    written: Vec<std::sync::atomic::AtomicU32>,
    /// The record (view index and generation) each slot was last made from.
    made: Made,
    /// The same for a slot whose descriptor is made and stays (else 0): what
    /// [`HostHeap::mirror`] asks first, without the lock. Changed under it.
    quick: Vec<std::sync::atomic::AtomicU64>,
    /// The slots made from a texture whose memory was found away, with what
    /// they were made from and when that was
    /// ([`HostHeap::texture_slot_gone`]).
    away: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
    /// The host resource each slot views, held while the slot does: shaders
    /// index heaps directly, so a slot the title has not rewritten since it
    /// released the resource may still be read, and a freed host resource
    /// read there is a GPU page fault (the console reads stale memory).
    ///
    /// A lock for each slot: one for the heap was what the recording threads
    /// waited for most (5.6 % of their time, profile waits-1: each descriptor
    /// made for a draw takes it, and lets go of what the slot held under it).
    kept: Box<[Mutex<Option<ID3D12Resource>>]>,
    /// Where the search for free dynamic slots starts, and which are taken
    /// (by lists not yet reset).
    next: Mutex<(u32, Vec<bool>)>,
    /// How many dynamic slots are free (changed under `next`'s lock): with
    /// fewer than a table needs, the search is not made. Once the world
    /// had taken them all, every later table of the frame searched every
    /// slot before it was refused.
    free: std::sync::atomic::AtomicU32,
    /// The shortest table that found no run of free slots since slots were
    /// last given back (changed under `next`'s lock; `u32::MAX`: none).
    /// Until something is given back the free runs only shrink, so a table
    /// of that length or longer is refused without the search. Enough
    /// slots were free, but in pieces, and every such table walked the
    /// whole ring before it was refused: 0.33 ms each with 131,072 slots,
    /// 1.0 s of the recording threads in a frame that refused 3,143 (run
    /// 45), under the lock all of them need. (A free run that lies across
    /// the place the search starts from is seen by neither.)
    too_long: std::sync::atomic::AtomicU32,
    /// View heaps: the bytes per element of the buffer view at each title
    /// slot, for shaders that pick a buffer by an index they compute
    /// (`victory_shader::emit::SLOT_STRIDES`): an upload buffer of
    /// `SLOT_STRIDES_COUNT` dwords, its GPU address and its mapping.
    strides: Option<(ID3D12Resource, u64, usize)>,
    /// Title slots holding buffer views. Such a view gets its host slot
    /// (and its memory a host copy) only when something reads it: a draw
    /// through a table, or [`HostHeap::buffer_slots`] for shaders that pick
    /// buffers from the whole heap.
    buffers: Slots,
    /// Of those and of the slots that left the set: the ones written since
    /// [`HostHeap::buffer_changes`] last took them.
    changed: Slots,
    /// Title slots holding a view of a texture the title may fill itself (a
    /// placed texture, a texture object), with the frame from which they
    /// are due: such a texture is uploaded when a draw reads it through a
    /// table; one a shader picks by a computed index is brought up to date
    /// from here ([`HostHeap::texture_slots_due`]).
    textures: Mutex<TextureQueue>,
    /// Its slots ([`Queued`]).
    queued: std::sync::Arc<Queued>,
    /// Per title slot, the frame (plus one; 0: never) in which a draw last
    /// read it through a table, or made a table it lies in (with
    /// [`TABLED_READ`] set if the draw read it). The draw that
    /// reads such a slot brings its texture up to date itself and the slot
    /// then leaves `textures`; a write of a slot that was a table's within
    /// the last [`TABLED_FRAMES`] frames is due only [`TABLED_GRACE`]
    /// frames later, by when its draw has read it. A title that builds a
    /// table per draw writes thousands of texture views a frame into slots
    /// only tables read (the title: some 2,500 a frame in its
    /// opening cutscene, a few hundred textures over and over), and every
    /// one of them stood in the queue of textures picked by index, ahead
    /// of or behind the ones shaders do pick by index.
    tabled: Vec<std::sync::atomic::AtomicU32>,
    /// The title memory each placed texture view of this heap describes,
    /// by slot and by address ([`Spans`]): which slots a newer view of
    /// other memory there makes stale, and which to look at again when the
    /// runtime maps, unmaps or writes memory ([`remapped`]).
    placed: std::sync::Arc<Mutex<Spans>>,
    /// The slots that may be in `placed` (a slot noted there is put here
    /// under its lock, and taken out when it is forgotten there; a slot
    /// another's view made stale stays, which says only "may"): a write of
    /// any other view needs nothing of `placed`.
    spanned: Slots,
    content: std::sync::Arc<ContentWrites>,
    /// Per title slot, for the null-shown census ([`HostHeap::null_census`]):
    /// [`NULL_TEXTURE`] if the title's last write was a texture view a pass
    /// may upload, with [`NULL_STALE`] or [`NULL_GONE`] once its host slot
    /// was made null as stale or as its memory went. A write clears the
    /// reasons. Empty in sampler heaps.
    null_why: Box<[std::sync::atomic::AtomicU8]>,
    /// `VICTORY_STALE_ON_CHANGE=1` ([`stale_on_change`]; never in sampler
    /// heaps): the made slots a clash left shown ([`Doubt`]), a bit for each
    /// of them (most writes find theirs clear and take no lock), the frame
    /// they were last looked at, and per slot the start of the texture it
    /// was uploaded from and the print of its first block then
    /// ([`HostHeap::note_head`]).
    on_change: bool,
    doubts: Mutex<std::collections::HashMap<u32, Doubt>>,
    doubted: Slots,
    doubts_frame: std::sync::atomic::AtomicU64,
    heads: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
    /// [`rest_keep`]: the slots kept at rest (made, viewing their texture,
    /// out of the queue); named again, they are back in it
    /// ([`HostHeap::mirror`]). Any other making of the slot takes it out
    /// ([`HostHeap::keep`]).
    resting: Slots,
    /// Slots waiting for a texture object's host copy, with the frame they
    /// began to (for the longest wait, [`unmade_line`]); a bit for each so
    /// that a making looks at the map only for them.
    waits: Slots,
    waits_since: Mutex<std::collections::HashMap<u32, u64>>,
    /// [`waiting_first`]: those of them the texture pass serves first.
    waits_first: Mutex<Vec<u32>>,
    /// Per slot, why it shows nothing of its record now ([`Unmade`]; 0: it
    /// does or never did) and the frame (low 32 bits) it began to: counted
    /// when the slot is made from a record again ([`HostHeap::keep`]).
    unmade_why: Box<[std::sync::atomic::AtomicU8]>,
    unmade_since: Box<[std::sync::atomic::AtomicU32]>,
    /// [`gone_keep_ms`]: slots whose record's view went that still show it,
    /// with the record and when it went.
    gone_kept: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
}

/// [`HostHeap::null_why`]: the slot holds a texture view.
const NULL_TEXTURE: u8 = 1;
/// Made null as stale ([`HostHeap::unmake_stale`]).
const NULL_STALE: u8 = 2;
/// Made null as its memory went ([`HostHeap::texture_slot_gone`]).
const NULL_GONE: u8 = 4;

/// The spans of every view heap made ([`HostHeap::placed`]), for the
/// texture code, which has no heap at hand ([`first_viewed`]).
static PLACED_SPANS: Mutex<Vec<std::sync::Weak<Mutex<Spans>>>> = Mutex::new(Vec::new());

/// The lowest level that a view of the placed texture at `start` shows,
/// over the slots shaders pick by index that hold one now. The title
/// views a texture from the first level it holds. `None`: no such slot.
pub(crate) fn first_viewed(start: u64) -> Option<u32> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| {
            spans
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .first_viewed(start)
        })
        .min()
}

/// Where the placed textures start whose host copy changed for one with
/// more levels since a texture pass last took them
/// ([`HostHeap::texture_views_remade`]).
static RESHOWN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The slots that show `start` are looked at again ([`RESHOWN`]) once the
/// submissions begun so far (that of the list whose step calls this among
/// them) have run.
pub(crate) fn levels_changed_after(start: u64) {
    let after = crate::host::submissions().0;
    RESHOWN_AFTER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((after, start));
}

static RESHOWN_AFTER: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Starts of placed textures whose host copy was let go to move it out of a
/// texture block being emptied (`crate::resource` `move_out`): their slots are
/// made due at the next texture pass ([`HostHeap::texture_slots_remapped`]).
static MOVED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

pub(crate) fn moved(starts: Vec<u64>) {
    MOVED.lock().unwrap_or_else(|e| e.into_inner()).extend(starts);
}

/// Slots that show a placed texture from another level than the title's view
/// in them says now, and are made from that view when the upload it needs
/// has run ([`HostHeap::texture_slot_flip`]).
struct Flip {
    /// The submission to wait for.
    after: u64,
    /// The heap (its address), the slot, where its record is and which
    /// record it was.
    heap: usize,
    index: u32,
    handle: u64,
    key: u64,
    /// The frame it was asked in, of a slot that shows nothing of the
    /// texture until then ([`HostHeap::texture_slot_show_after`]).
    late: Option<u64>,
    /// When it was asked (`crate::host::now_ms`), for `crate::texlate`.
    asked: u64,
}

/// Slots held back now, until the lists sent before their texture was made
/// have run: heap, slot, record.
static NEW_PENDING: std::sync::LazyLock<Mutex<std::collections::HashSet<(usize, u32, u64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Slots held back so since the start.
pub(crate) static NEW_LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The submissions begun when the host texture `view` shows was made, if
/// one begun before that may still run ([`crate::pool::begun_before`]). The
/// host texture is made here if it is not yet, as [`make`] would.
fn begun_before(view: &View) -> Option<u64> {
    // (Resolved first: the texture made here, a moment ago, is the case.)
    let placed = placed_texture(view);
    let View::Shader(resource, _) = placed.as_deref().unwrap_or(view) else {
        return None;
    };
    let texture = crate::resource::host_resource(*resource as crate::object::This)?;
    crate::pool::begun_before(texture)
}

/// Slots shown late, the frames they waited, the longest;
/// those that were given the neutral texture meanwhile; those not shown any
/// more when their time came.
static LATE: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// What a texture slot showed before its last write: its record (0: null or
/// the neutral texture), when (ms), and the submissions begun and finished.
#[cfg(feature = "diagnostics")]
static BEFORE: Mutex<std::collections::BTreeMap<u32, (u64, u64, (u64, u64), &'static str)>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "diagnostics")]
fn note_before(index: u32, was: u64, by: &'static str) {
    if crate::book::on() {
        let entry = (was, crate::host::now_ms(), crate::host::submissions(), by);
        BEFORE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index, entry);
    }
}

/// The resources of the neutral textures ([`neutral`]): 2D, 2D of six
/// slices (cubes), 1D and 3D, each 1 texel (a slice) across.
const NEUTRAL_SHAPES: [(D3D12_RESOURCE_DIMENSION, u16); 4] = [
    (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1),
    (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 6),
    (D3D12_RESOURCE_DIMENSION_TEXTURE1D, 1),
    (D3D12_RESOURCE_DIMENSION_TEXTURE3D, 1),
];

/// The colours of the neutral textures (RGBA8): grey (2D textures and
/// arrays: a flat normal, half a mask), white (other dimensions: a tint or
/// palette of 1.0), and with `VICTORY_SLOT_DEBUG_COLORS` magenta (a stand-in
/// while an upload waits) and cyan (a slot not made yet).
const GREY: usize = 0;
const WHITE: usize = 1;
const MAGENTA: usize = 2;
const CYAN: usize = 3;
const NEUTRAL_COLOURS: [[u8; 4]; 4] = [
    [0x80, 0x80, 0x80, 0x80],
    [0xff, 0xff, 0xff, 0xff],
    [0xff, 0x00, 0xff, 0xff],
    [0x00, 0xff, 0xff, 0xff],
];

/// A 1x1 texture of shape `shape` ([`NEUTRAL_SHAPES`]) and colour `colour`
/// ([`NEUTRAL_COLOURS`]), in the place of one that is not there yet.
static NEUTRAL_TEXTURES: [[std::sync::OnceLock<Option<ID3D12Resource>>; 4]; 4] =
    [const { [const { std::sync::OnceLock::new() }; 4] }; 4];

/// Whether `resource` is one of the neutral textures ([`neutral`]): a slot
/// that views one shows nothing of the title's.
fn is_neutral(resource: &ID3D12Resource) -> bool {
    use windows::core::Interface;
    let raw = resource.as_raw();
    NEUTRAL_TEXTURES.iter().flatten().any(|t| {
        t.get()
            .and_then(Option::as_ref)
            .is_some_and(|t| t.as_raw() == raw)
    })
}

fn neutral(shape: usize, colour: usize) -> Option<&'static ID3D12Resource> {
    use NEUTRAL_TEXTURES as TEXTURES;
    let &(dimension, slices) = NEUTRAL_SHAPES.get(shape)?;
    let texel = *NEUTRAL_COLOURS.get(colour)?;
    TEXTURES[colour][shape]
        .get_or_init(|| {
            let host = host()?;
            let device = &host.device;
            let (from, data) = host.upload_buffer(256)?;
            // SAFETY: the buffer's mapping; plain creation and recording,
            // waited for before what it names goes.
            unsafe {
                for at in (0..256).step_by(4) {
                    std::ptr::copy_nonoverlapping(texel.as_ptr(), data.add(at), 4);
                }
                let mut made: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: dimension,
                            Width: 1,
                            Height: 1,
                            DepthOrArraySize: slices,
                            MipLevels: 1,
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut made,
                    )
                    .ok()?;
                let made = made?;
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })
                    .ok()?;
                let allocator: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
                    .ok()?;
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)
                    .ok()?;
                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: 1,
                        Height: 1,
                        Depth: 1,
                        RowPitch: 256,
                    },
                };
                // (Each slice from the same grey texel.)
                for slice in 0..u32::from(slices) {
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&made),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: slice,
                        },
                    };
                    let source = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&from),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: footprint,
                        },
                    };
                    list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
                }
                list.Close().ok()?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).ok()?)]);
                queue.Signal(&fence, 1).ok()?;
                // (Without an event: this waits.)
                fence
                    .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
                    .ok()?;
                Some(made)
            }
        })
        .as_ref()
}

/// The colour of the neutral texture of a view of the title's dimension
/// `dimension`: grey for 2D textures and arrays (as before), white (1.0, the
/// neutral of a tint or palette a material multiplies by) for the others.
fn neutral_colour(dimension: u32) -> usize {
    if matches!(dimension, 4 | 5) {
        GREY
    } else {
        WHITE
    }
}

/// The neutral texture ([`NEUTRAL_SHAPES`]) and view of a slot whose view
/// is of the title's view dimension `dimension`: 2D textures and arrays
/// always; with `every`, 1D textures and arrays, 3D textures, cubes and
/// cube arrays too. `None`: a null view (multisampled, a buffer, unknown).
fn neutral_view(dimension: u32, every: bool) -> Option<(usize, D3D12_SHADER_RESOURCE_VIEW_DESC)> {
    let (shape, view_dimension, anonymous) = match dimension {
        4 => (
            0,
            D3D12_SRV_DIMENSION_TEXTURE2D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        ),
        5 => (
            0,
            D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                    MipLevels: 1,
                    ArraySize: 1,
                    ..Default::default()
                },
            },
        ),
        _ if !every => return None,
        2 => (
            2,
            D3D12_SRV_DIMENSION_TEXTURE1D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1D: D3D12_TEX1D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        ),
        3 => (
            2,
            D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1DArray: D3D12_TEX1D_ARRAY_SRV {
                    MipLevels: 1,
                    ArraySize: 1,
                    ..Default::default()
                },
            },
        ),
        8 => (
            3,
            D3D12_SRV_DIMENSION_TEXTURE3D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture3D: D3D12_TEX3D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        ),
        9 => (
            1,
            D3D12_SRV_DIMENSION_TEXTURECUBE,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCube: D3D12_TEXCUBE_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        ),
        10 => (
            1,
            D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV {
                    MipLevels: 1,
                    NumCubes: 1,
                    ..Default::default()
                },
            },
        ),
        _ => return None,
    };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: view_dimension,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: anonymous,
    };
    Some((shape, desc))
}

/// Makes the descriptor of the neutral texture for a slot of `view` at
/// `at`, if the view is a 2D texture's or an array's (with
/// [`slot_keep_old`] on or [`slot_debug_colors`], of any dimension but
/// multisampled ones); else a null one of its kind. Grey for 2D textures and
/// arrays, white for the others; magenta with [`slot_debug_colors`].
fn neutral_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    let debug = slot_debug_colors();
    neutral_shaped(
        view,
        at,
        slot_keep_old() != 0 || debug,
        debug.then_some(MAGENTA),
    )
}

/// A slot of `view` at `at` that is not made (yet): a null view of its
/// kind, or with [`slot_debug_colors`] the cyan texture of a texture view's
/// dimension.
fn unmade_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    if slot_debug_colors() && is_texture_view(view) {
        return neutral_shaped(view, at, true, Some(CYAN));
    }
    null_for(view, at);
    None
}

/// [`neutral_for`], of every dimension or not, of colour `colour`
/// ([`NEUTRAL_COLOURS`]; `None`: grey for 2D textures and arrays, white for
/// the others).
fn neutral_shaped(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    every: bool,
    colour: Option<usize>,
) -> Option<ID3D12Resource> {
    let dimension = match view {
        View::Shader(_, Some(desc)) => desc[1],
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        _ => 0,
    };
    let Some((shape, desc)) = neutral_view(dimension, every) else {
        null_for(view, at);
        return None;
    };
    let colour = colour.unwrap_or(neutral_colour(dimension));
    let (Some(texture), Some(host)) = (neutral(shape, colour), host()) else {
        null_for(view, at);
        return None;
    };
    // SAFETY: a slot of our heap, a live texture.
    unsafe {
        host.device
            .CreateShaderResourceView(texture, Some(&desc), at)
    };
    Some(texture.clone())
}

static FLIPS: Mutex<Vec<Flip>> = Mutex::new(Vec::new());

/// Makes the slots whose new texture's upload has run
/// ([`HostHeap::texture_slots_flip`]); on any thread. Not if the heap is at
/// something else: the next texture pass does.
pub(crate) fn flip_now() {
    let _ = super::with_view_heap(HostHeap::texture_slots_flip);
}

/// Since the start: slots made from their new view after its upload had run,
/// and those the title had written again by then.
pub(crate) static FLIPPED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The key of the record at `handle`, a view's descriptor slot; 0: none.
fn record_key(handle: u64) -> u64 {
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    if tag == VIEW_TAG {
        u64::from(generation) << 32 | u64::from(i)
    } else {
        0
    }
}

/// Title memory by the placed texture views that describe it: per span of
/// memory (its start, its end at full size) the title slots holding a
/// view of a texture that takes exactly that span. A console title need
/// not clear a descriptor when it streams a texture out, so a newer view
/// that cannot be there together with an older one is all that says the
/// older one is stale ([`Spans::note_shaped`] says when that is). Views
/// of one span with different descriptions (the formats of one family,
/// say) are one texture's.
///
/// Spans may overlap: a texture's smallest levels lie at the start of its
/// memory, and a title that holds only those puts the next texture where
/// the larger ones would be (the title: three 512x256 textures
/// of 0x2c000 bytes each whose starts are 0x2000 and 0x4000 apart, all
/// three read by the same frame's draws, run 188). What is there of a
/// texture ends where the next one starts.
/// No host heap is needed, so it is tested without one.
#[derive(Default)]
pub(crate) struct Spans {
    /// Per start: the end, the slots, and the shape of the texture first
    /// noted there ([`Shape`], for the census lines).
    by_start: std::collections::BTreeMap<u64, (u64, std::collections::BTreeSet<u32>, Shape)>,
    by_slot: std::collections::HashMap<u32, u64>,
    /// The level each slot's view starts at, and where what it is read from
    /// ends ([`Spans::shows`]).
    first: std::collections::HashMap<u32, (u32, u64)>,
    /// The bytes a placed texture takes, by resource description: worked
    /// out once for each (a title writes the views of a few thousand
    /// descriptions, thousands of times a frame).
    sizes: std::collections::HashMap<[u32; 14], Option<u64>>,
    /// `VICTORY_STALE_SAME_START=keep` ([`keep_same_start`]): a view at
    /// the start of an older one with another length leaves the older
    /// one's slots as they are.
    keep_same_start: bool,
    /// `VICTORY_STALE_ON_CHANGE=1` ([`stale_on_change`]): a view that clashes
    /// with older ones (either kind) leaves their spans as they are and
    /// returns their slots as doubted, not stale ([`Spans::note_shaped`]).
    on_change: bool,
    /// `VICTORY_STALE_OVERLAP_ONLY=0` ([`stale_overlap_only`] false): any
    /// view that starts within [`HEAD`] of an older one clashes with it,
    /// whatever their sizes. False (the default): only views whose first
    /// blocks overlap.
    head_window: bool,
    /// Where each slot's texture ends at full size (its span may end
    /// further, where a longer view at its start does).
    ends: std::collections::HashMap<u32, u64>,
}

/// What [`Spans::note_shaped`] found of the slots of the older views a newer
/// one clashes with: those made stale (forgotten here: null them), and,
/// under [`stale_on_change`], those left in their spans as doubted, each
/// with whether its view starts where the newer one does.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Clashed {
    pub(crate) stale: Vec<u32>,
    pub(crate) doubted: Vec<(u32, bool)>,
}

/// A placed texture's shape for the stale census: width, height, layers
/// and levels (levels in the high half), format: words 4, 6, 7 and 8 of its
/// resource description. All 0: not known.
pub(crate) type Shape = [u32; 4];

/// The shape words of resource description `desc` ([`Shape`]).
pub(crate) fn shape_of(desc: &[u32; 14]) -> Shape {
    [desc[4], desc[6], desc[7], desc[8]]
}

/// `VICTORY_STALE_SAME_START=keep` (off by default): a placed texture view
/// written at the very start of an older view of other length does not make
/// the older view's slots stale (null, and out of the queue). Test switch for
/// distant objects that render black (lod-black H1): a title that streams a
/// texture's levels in place may keep a view of the levels it had (a far
/// LOD's material) next to the view of the whole texture, at one start.
pub(crate) fn keep_same_start() -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| {
        let keep = std::env::var("VICTORY_STALE_SAME_START").is_ok_and(|v| v.trim() == "keep");
        if keep {
            tracing::info!(
                "VICTORY_STALE_SAME_START=keep: a placed texture view at the start of another with another length leaves that one's slots shown and queued"
            );
        }
        keep
    })
}

/// `VICTORY_STALE_ON_CHANGE=1` (off by default): a placed texture view that
/// clashes with older ones (at their start with another length, or at
/// another start within [`HEAD`]) does not make their slots null at once.
/// A slot already made keeps showing its host copy, out of the upload
/// queue, as doubted ([`Doubt`]); it is made null (stale, as before) only
/// when its texture's memory is found written, unmapped or reused: a
/// print of it differs from the one at its last upload (or at the first
/// look), or fewer of its bytes are mapped. Subsumes
/// `VICTORY_STALE_SAME_START=keep`: views at one start share their span.
pub(crate) fn stale_on_change() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_STALE_ON_CHANGE").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                "VICTORY_STALE_ON_CHANGE=1: a placed texture view that clashes with older ones leaves their slots shown until their memory changes"
            );
        }
        on
    })
}

/// `VICTORY_STALE_OVERLAP_ONLY` (on by default; `=0` turns it off): a
/// placed texture view clashes with an older one at another start only when
/// their bytes overlap within the first `min(HEAD, size)` bytes of each
/// ([`Spans::note_shaped`]). Off, any view that starts within [`HEAD`] of
/// another clashes with it, as before. For textures of [`HEAD`] bytes or
/// more the two are the same; tiny ones a title packs end to end (16xN
/// RGBA16F and 133x1 sRGB palettes and tints, 0xa00-0xc00 bytes, 256-byte
/// aligned) made each other null under the old rule though they share no
/// byte (lod-black, review A finding 1).
pub(crate) fn stale_overlap_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_STALE_OVERLAP_ONLY").map_or(true, |v| v.trim() != "0");
        if !on {
            tracing::info!(
                "VICTORY_STALE_OVERLAP_ONLY=0: a placed texture view that starts within 4 KiB of another makes it stale, whatever their sizes"
            );
        }
        on
    })
}

/// `VICTORY_SKIP_ADDR0_SPANS` (live `skip_addr0_spans`; default 1, best1204n,
/// after rdna2-3 6f22413): a placed texture view at address 0 (no memory given
/// yet) is not noted in the [`Spans`]. Noted, it spanned `[0, bytes)`: it
/// pinned [`SPANNED`]'s low end to 0 for the rest of the run (every write
/// range then ran the overlap check), and the next address-0 view of another
/// size clashed with it at start 0 and made the earlier address-0 slots stale
/// (null, black). Such a view has no memory to keep apart from anything; its
/// slot shows the neutral texture until the title writes it again with an
/// address. 0: noted, as before.
pub(crate) fn skip_addr0_spans() -> bool {
    static LAUNCHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::live::SKIP_ADDR0_SPANS.on(|| {
        *LAUNCHED.get_or_init(|| {
            std::env::var("VICTORY_SKIP_ADDR0_SPANS").map_or(true, |v| v.trim() != "0")
        })
    })
}

/// Since the last five-second line: placed texture views at address 0 that
/// [`HostHeap::note_buffer`] noted in the spans (0) and left out of them
/// ([`skip_addr0_spans`], 1); and (2) the slots such noted views made stale.
pub(crate) static ADDR0_SPANS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The address a placed texture view's description gives (words 10 and 11
/// of a placed view's sixteen; 0: no memory given yet).
fn placed_address(desc: &[u32; 16]) -> u64 {
    u64::from(desc[10]) | u64::from(desc[11]) << 32
}

/// `VICTORY_STALE_KEEP_NAMED` (on by default; `=0` turns it off): a slot
/// of the heap of views by record that a cell of a title heap still names
/// ([`crate::records::named_slot`]) is never made null as stale or doubted
/// out; it stays shown and queued. A slot made null that the title still
/// names is made again when its cell is next told of
/// (`crate::records` `told_at`). Two slots that truly clash then both stay
/// shown (neither is made null, so neither is made again each round).
/// (lod-black, review A finding 3.)
pub(crate) fn stale_keep_named() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_STALE_KEEP_NAMED").map_or(true, |v| v.trim() != "0");
        if !on {
            tracing::info!(
                "VICTORY_STALE_KEEP_NAMED=0: view slots a title heap still names may be made null as stale"
            );
        }
        on
    })
}

/// Since the start: older spans within [`HEAD`] of a newer placed texture
/// view left alone as their bytes do not overlap its first block
/// (`VICTORY_STALE_OVERLAP_ONLY`); slots left shown as a title heap still
/// names them, where they would have been made stale or doubted
/// (`VICTORY_STALE_KEEP_NAMED`); such slots made null all the same (before
/// they were named, or with the switch off) and made again as the title
/// still names them; and under `VICTORY_STALE_ON_CHANGE=1`: doubted slots
/// whose blank first block was found filled (queued again, not made null),
/// and clashing slots not doubted as their host copy holds no title bytes
/// (left shown and queued).
pub(crate) static STALE_SKIPS: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the start, slots of placed texture views found clashing with a
/// newer view ([`Spans::note_shaped`]): made stale as it starts at the same address
/// with another length; made stale as it starts elsewhere within
/// [`HEAD`]; and left as they were (same start, another length) under
/// `VICTORY_STALE_SAME_START=keep`.
pub(crate) static STALE_KINDS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the start, under `VICTORY_STALE_ON_CHANGE=1` ([`Doubt`]): made slots
/// a clash left shown (doubted) at the same start with another length, and
/// at another start; of the doubted, those made null later as their memory
/// was found changed, and as it was found unmapped (or less of it mapped);
/// looks at doubted slots that found their memory as it was; and runtime
/// notices (memory mapped, unmapped or written there) that made a doubted
/// slot looked at at once. Then: slots doubted now (at the last pass).
pub(crate) static ON_CHANGE: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// The first bytes of a placed texture that are its own: the 4 KiB block
/// its smallest levels share. (Of 129
/// pairs of overlapping neighbours in the listings of runs 188 and 189,
/// none starts closer than 0x2000 to the one before it.)
const HEAD: u64 = 4096;

/// The first 48 clashes of a newer placed texture view (slot `index`,
/// `[start, end)`, `shape`) with an older span at `at` are said with both
/// spans and shapes, to tell a replacement from a neighbour in one
/// launch's log: those of views at address 0 (some at load) are left out,
/// and they used all 48 before. `kept`: the older one's slots are left as
/// they were (`VICTORY_STALE_SAME_START=keep`).
fn say_clash(
    index: u32,
    start: u64,
    end: u64,
    shape: Shape,
    at: u64,
    span: &(u64, std::collections::BTreeSet<u32>, Shape),
    kept: bool,
) {
    const LOW: u64 = 0x1_0000;
    if start < LOW || at < LOW {
        return;
    }
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 48 {
        return;
    }
    let (old_end, slots, old) = span;
    let first_slot = slots.iter().next().copied().unwrap_or(u32::MAX);
    let kind = if at == start {
        "same start, other length"
    } else {
        "other start"
    };
    tracing::info!(
        slot = index,
        kind,
        kept,
        start = format_args!("{start:#x}"),
        end = format_args!("{end:#x}"),
        shape = format_args!(
            "{}x{} levels {} layers {} format {}",
            shape[0],
            shape[1],
            shape[2] >> 16,
            shape[2] & 0xffff,
            shape[3]
        ),
        stale_start = format_args!("{at:#x}"),
        stale_end = format_args!("{old_end:#x}"),
        stale_shape = format_args!(
            "{}x{} levels {} layers {} format {}",
            old[0],
            old[1],
            old[2] >> 16,
            old[2] & 0xffff,
            old[3]
        ),
        stale_slots = slots.len(),
        stale_slot = first_slot,
        "a placed texture view makes older views of other memory stale"
    );
}

impl Spans {
    /// The bytes of title memory a placed texture with the resource
    /// description `desc` takes (`crate::resource::placed_bytes`).
    fn bytes(&mut self, desc: &[u32; 14]) -> Option<u64> {
        if let Some(&known) = self.sizes.get(desc) {
            return known;
        }
        let bytes = crate::resource::placed_bytes(desc);
        self.sizes.insert(*desc, bytes);
        bytes
    }

    /// The starts of the spans that overlap `[start, end)`, each taken to
    /// end where the next one starts: the last span that starts before
    /// `start`, if it reaches past it at full size, and every span that
    /// starts inside.
    fn overlapping(&self, start: u64, end: u64) -> Vec<u64> {
        let before = self
            .by_start
            .range(..start)
            .next_back()
            .filter(|(_, span)| span.0 > start)
            .map(|(at, _)| *at);
        before
            .into_iter()
            .chain(self.by_start.range(start..end).map(|(at, _)| *at))
            .collect()
    }

    /// [`Spans::note_shaped`] with no shape: the slots made stale.
    #[cfg(test)]
    fn note(&mut self, index: u32, start: u64, end: u64, newer: bool) -> Vec<u32> {
        self.note_shaped(index, start, end, newer, [0; 4], &|_| false)
            .stale
    }

    /// Slot `index` holds a view of a texture in `[start, end)`. `newer`:
    /// the title wrote it now, so the slots whose views cannot be there
    /// with it are stale: they are returned, and forgotten. Those are the
    /// views that start within [`HEAD`] bytes of it, at another address or
    /// with another length: no two textures share the block of their
    /// smallest levels, and a view that only reaches into the address range
    /// of an older texture's larger levels says nothing. (Any overlap at
    /// full size was the rule until run 188, where it made null the slots
    /// of textures packed that way: each view written took its neighbours
    /// out of the queue and off the card, for good.) Otherwise (a draw made
    /// the slot from what it held) a view that clashes with other spans is
    /// left out.
    ///
    /// With [`Spans::keep_same_start`] a view at the same start with
    /// another length is not stale: both views' slots share the span,
    /// which then ends where the longer of them does (what memory names
    /// its slots is then the most either reads; an extra upload at most).
    ///
    /// With [`stale_on_change`] views at one start share their span as
    /// with `keep_same_start`, and a newer view makes no slot stale here:
    /// the slots of the views it clashes with (those of the other length at
    /// its start, all of those at another start within [`HEAD`]) stay in
    /// their spans and are returned as doubted, for the heap to keep shown
    /// until their memory changes ([`Doubt`]).
    /// `shape`: of the texture the view is of ([`Shape`]), said in the
    /// stale census.
    ///
    /// Unless [`Spans::head_window`]: a view at another start clashes only
    /// when the first `min(HEAD, size)` bytes of the two overlap (tiny
    /// textures packed end to end do not; for textures of [`HEAD`] bytes or
    /// more this is the window above). `named`: slots a title heap still
    /// names ([`stale_keep_named`]): neither made stale nor doubted, they
    /// stay in their spans.
    fn note_shaped(
        &mut self,
        index: u32,
        start: u64,
        end: u64,
        newer: bool,
        shape: Shape,
        named: &dyn Fn(u32) -> bool,
    ) -> Clashed {
        use std::sync::atomic::Ordering::Relaxed;
        let on_change = self.on_change;
        let keep = self.keep_same_start || on_change;
        let same = |span: Option<&(u64, std::collections::BTreeSet<u32>, Shape)>| {
            span.is_some_and(|s| s.0 == end || keep && s.0 >= end)
        };
        let mut clashed = Clashed::default();
        if self.by_slot.get(&index) == Some(&start)
            && same(self.by_start.get(&start))
            && (!on_change || self.ends.get(&index) == Some(&end))
        {
            return clashed;
        }
        self.forget(index);
        if end <= start {
            return clashed;
        }
        // The spans the view cannot be there with: those whose first block
        // overlaps its own (each block is the first `HEAD` bytes, or fewer
        // for a smaller texture), or under `head_window` any within `HEAD`.
        let head_end = |s: u64, e: u64| s.saturating_add(HEAD.min(e.saturating_sub(s)));
        let head_window = self.head_window;
        let mut apart = 0u64;
        let clashing: Vec<u64> = self
            .by_start
            .range(start.saturating_sub(HEAD - 1)..start.saturating_add(HEAD))
            .filter(|&(&at, span)| {
                let overlap =
                    at == start || (at < head_end(start, end) && start < head_end(at, span.0));
                if !overlap && !head_window {
                    apart += 1;
                }
                overlap || head_window
            })
            .map(|(at, _)| *at)
            .collect();
        if apart != 0 && newer {
            STALE_SKIPS[0].fetch_add(apart, Relaxed);
        }
        for at in clashing {
            let span = self.by_start.get(&at);
            if on_change && newer {
                // Left where they are; the slots of other views doubted (at
                // the same start: those of another length), but for those
                // a title heap still names.
                let Some(span) = span else { continue };
                let mut kept_named = 0u64;
                let doubted: Vec<(u32, bool)> = span
                    .1
                    .iter()
                    .filter(|&&slot| at != start || self.ends.get(&slot) != Some(&end))
                    .filter(|&&slot| {
                        let keep = named(slot);
                        kept_named += u64::from(keep);
                        !keep
                    })
                    .map(|&slot| (slot, at == start))
                    .collect();
                if kept_named != 0 {
                    STALE_SKIPS[1].fetch_add(kept_named, Relaxed);
                }
                if !doubted.is_empty() {
                    say_clash(index, start, end, shape, at, span, true);
                }
                clashed.doubted.extend(doubted);
                continue;
            }
            if at == start && same(span) {
                continue;
            }
            // The same start with another length: kept, under the switch.
            let kept = keep && at == start;
            if kept || !newer {
                if kept && newer {
                    let slots = span.map_or(0, |s| s.1.len());
                    STALE_KINDS[2].fetch_add(slots as u64, Relaxed);
                    if let Some(span) = span {
                        say_clash(index, start, end, shape, at, span, true);
                    }
                }
                if kept {
                    continue;
                }
                return clashed;
            }
            // The slots a title heap still names stay, in their span.
            let Some(span) = self.by_start.get_mut(&at) else {
                continue;
            };
            let kept: std::collections::BTreeSet<u32> =
                span.1.iter().copied().filter(|&slot| named(slot)).collect();
            if !kept.is_empty() {
                STALE_SKIPS[1].fetch_add(kept.len() as u64, Relaxed);
            }
            let stale: Vec<u32> = if kept.is_empty() {
                let span = self.by_start.remove(&at).expect("looked up above");
                say_clash(index, start, end, shape, at, &span, false);
                span.1.into_iter().collect()
            } else {
                let stale: Vec<u32> = span.1.difference(&kept).copied().collect();
                span.1 = kept;
                stale
            };
            STALE_KINDS[usize::from(at != start)].fetch_add(stale.len() as u64, Relaxed);
            for slot in stale {
                self.by_slot.remove(&slot);
                self.ends.remove(&slot);
                clashed.stale.push(slot);
            }
        }
        let span = self
            .by_start
            .entry(start)
            .or_insert_with(|| (end, Default::default(), shape));
        span.0 = span.0.max(end);
        span.1.insert(index);
        self.by_slot.insert(index, start);
        self.ends.insert(index, end);
        clashed
    }

    /// The view in slot `index` starts at level `first` of its texture; the
    /// memory of that and the smaller levels ends at `end`.
    fn shows(&mut self, index: u32, first: u32, end: u64) {
        self.first.insert(index, (first, end));
    }

    /// Whether slot `index`'s view is read from memory at or past `start`.
    fn reaches(&self, index: u32, start: u64) -> bool {
        self.first.get(&index).is_none_or(|&(_, end)| end > start)
    }

    /// The lowest level a view of the texture at `start` starts at.
    fn first_viewed(&self, start: u64) -> Option<u32> {
        self.by_start
            .get(&start)?
            .1
            .iter()
            .filter_map(|slot| self.first.get(slot))
            .map(|&(first, _)| first)
            .min()
    }

    /// The slots that hold a view of the texture at `start`.
    fn slots_at(&self, start: u64) -> Vec<u32> {
        self.by_start
            .get(&start)
            .map(|span| span.1.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Slot `index` holds no placed texture view any more.
    fn forget(&mut self, index: u32) {
        self.first.remove(&index);
        self.ends.remove(&index);
        let Some(start) = self.by_slot.remove(&index) else {
            return;
        };
        if let Some(span) = self.by_start.get_mut(&start) {
            span.1.remove(&index);
            if span.1.is_empty() {
                self.by_start.remove(&start);
            }
        }
    }

    /// The slots whose texture's memory overlaps `[start, end)`.
    fn slots_in(&self, start: u64, end: u64) -> Vec<u32> {
        self.overlapping(start, end)
            .iter()
            .filter_map(|at| self.by_start.get(at))
            .flat_map(|span| span.1.iter().copied())
            .filter(|&slot| self.reaches(slot, start))
            .collect()
    }

    /// The slots of the textures that hold bytes of `[start, end)`, for a
    /// write there: as [`Spans::slots_in`], but when a texture starts at
    /// `start` itself the one before it is left out (it ends where that
    /// one starts, and a request that fills a texture begins at its first
    /// byte: `slots_in` would name its neighbour with every such write).
    fn slots_holding(&self, start: u64, end: u64) -> Vec<u32> {
        if end <= start {
            return Vec::new();
        }
        let before = if self.by_start.contains_key(&start) {
            None
        } else {
            self.by_start
                .range(..start)
                .next_back()
                .filter(|(_, span)| span.0 > start)
                .map(|(_, span)| span)
        };
        before
            .into_iter()
            .chain(self.by_start.range(start..end).map(|(_, span)| span))
            .flat_map(|span| span.1.iter().copied())
            .filter(|&slot| self.reaches(slot, start))
            .collect()
    }
}

type ContentWrites = Mutex<std::collections::BTreeMap<u64, u64>>;
static INBOXES: Mutex<Vec<std::sync::Weak<ContentWrites>>> = Mutex::new(Vec::new());

pub(crate) fn may_hold_texture(start: usize, end: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    (end as u64) > SPANNED[0].load(Relaxed) && (start as u64) < SPANNED[1].load(Relaxed)
}

pub(crate) fn texture_writes(mut ranges: Vec<(u64, u64)>, writer: &'static str) {
    if ranges.is_empty() {
        return;
    }
    join(&mut ranges);
    static TRACE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let trace = TRACE.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_TRACE")
            .ok()
            .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
    });
    for &(start, end) in &ranges {
        if trace.is_some_and(|at| start <= at && at < end) {
            tracing::info!(writer, start, end, "texture content written");
        }
    }
    let sinks = INBOXES.lock().unwrap_or_else(|e| e.into_inner());
    for inbox in sinks.iter().filter_map(std::sync::Weak::upgrade) {
        let mut pending = inbox.lock().unwrap_or_else(|e| e.into_inner());
        for &(mut start, mut end) in &ranges {
            if let Some((&a, &b)) = pending.range(..=start).next_back()
                && b >= start
            {
                if b >= end {
                    continue;
                }
                pending.remove(&a);
                start = a;
            }
            while let Some((&a, &b)) = pending.range(start..=end).next() {
                pending.remove(&a);
                end = end.max(b);
            }
            pending.insert(start, end);
            if pending.len() >= 32768 {
                let low = *pending.first_key_value().unwrap().0;
                let high = *pending.last_key_value().unwrap().1;
                pending.clear();
                pending.insert(low, high);
            }
        }
    }
}

/// Since the last frame line: slots of placed textures that held bytes of
/// content written under them ([`texture_writes`]) when a pass took the
/// ranges, and of those the slots whose texture had been uploaded before
/// the write, which are uploaded again.
pub(crate) static CONTENT_SLOTS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Title memory the runtime mapped, unmapped or is about to write since a
/// texture pass last took the ranges ([`remapped`]).
static REMAPPED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// The lowest start and the highest end of any span of [`Spans`] so far
/// (the start is `u64::MAX` until there is one): what the runtime does to
/// memory outside is none of the texture pass's business.
static SPANNED: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(u64::MAX),
    std::sync::atomic::AtomicU64::new(0),
];

/// Since the start: slots whose view a newer view of other memory there
/// made stale; ranges of memory noted as mapped, unmapped or written;
/// ranges dropped because no pass took them; slots made due by such
/// ranges; and made slots whose memory was found unmapped (made null).
pub(crate) static STALE: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// A host slot made null as stale ([`HostHeap::unmake_stale`]), looked at
/// again 2 s later ([`stale_samples_check`]): whether the memory of the
/// texture it showed is still mapped and unchanged, a texture still there
/// that we show black (lod-black D1).
struct StaleSample {
    slot: u32,
    at: u64,
    len: u64,
    /// When it was made null (`crate::host::now_ms`).
    blanked: u64,
    /// The first look's print and mapped bytes (print 0: not looked yet).
    print: u64,
    mapped: u64,
}

/// At most this many samples wait at once: a few dozen a second are looked
/// at, of the hundreds of slots made stale (a look reads 12 KiB).
const STALE_SAMPLES_MOST: usize = 64;
static STALE_SAMPLES: Mutex<Vec<StaleSample>> = Mutex::new(Vec::new());
/// How many wait (so a full list costs a slot made null no lock).
static STALE_SAMPLES_WAITING: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Since the start, of the slots made null as stale that were sampled: how
/// many were looked at 2 s later, how many of those found their texture's
/// memory still mapped and unchanged ("nulled while its texture is still
/// there"), how many of those the title had not written again by then (still
/// shown null), and how many found it unmapped or changed.
pub(crate) static STALE_THERE: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Host slot `slot`, made from the record `key`, was made null as stale:
/// sampled for [`stale_samples_check`] if there is room. On the writing
/// thread: no look at memory here.
fn stale_sample(slot: u32, key: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    if STALE_SAMPLES_WAITING.load(Relaxed) >= STALE_SAMPLES_MOST {
        return;
    }
    let Some(View::Placed(false, resource, desc)) = view_at(key as u32, (key >> 32) as u32) else {
        return;
    };
    if resource[0] == 1 {
        return;
    }
    let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let len = crate::resource::placed_bytes_from(&resource, crate::resource::first_mip(&desc))
        .unwrap_or(0);
    if at == 0 || len == 0 {
        return;
    }
    let mut samples = STALE_SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
    if samples.len() >= STALE_SAMPLES_MOST {
        return;
    }
    if samples.capacity() == 0 {
        samples.reserve_exact(STALE_SAMPLES_MOST);
    }
    samples.push(StaleSample {
        slot,
        at,
        len,
        blanked: crate::host::now_ms(),
        print: 0,
        mapped: 0,
    });
    STALE_SAMPLES_WAITING.store(samples.len(), Relaxed);
}

/// A print of title memory `[at, at + len)` without side effects (nothing
/// followed or watched): three 4 KiB windows, at its start, middle and end,
/// read through the copy that stands unmapped pages; and how many of its
/// bytes are mapped.
pub(crate) fn quiet_print(at: u64, len: u64) -> (u64, u64) {
    const WINDOW: u64 = 4096;
    let mapped = crate::texture::mapped_bytes(at as *const u8, len as usize);
    let mut buf = [0u8; WINDOW as usize];
    let mut print = 0u128;
    for from in [0, (len / 2) & !0xfff, len.saturating_sub(WINDOW)] {
        let bytes = WINDOW.min(len - from.min(len)) as usize;
        buf[..bytes].fill(0);
        crate::host::copy_mapped(
            buf.as_mut_ptr(),
            at.saturating_add(from) as *const u8,
            bytes,
            false,
        );
        print = print.rotate_left(37) ^ crate::texture::digest(&buf[..bytes]).0;
    }
    ((print as u64 ^ (print >> 64) as u64) | 1, mapped)
}

/// Looks at the sampled stale slots ([`stale_sample`]): first as soon as
/// can be (the print to compare with), then again 2 s after each was made
/// null. On the meter thread, about once a second.
pub(crate) fn stale_samples_check() {
    use std::sync::atomic::Ordering::Relaxed;
    const AFTER_MS: u64 = 2000;
    let now = crate::host::now_ms();
    let mut samples = std::mem::take(&mut *STALE_SAMPLES.lock().unwrap_or_else(|e| e.into_inner()));
    if samples.is_empty() {
        return;
    }
    let mut there: Vec<u32> = Vec::new();
    samples.retain_mut(|s| {
        if s.print == 0 {
            (s.print, s.mapped) = quiet_print(s.at, s.len);
            if s.mapped == 0 {
                STALE_THERE[0].fetch_add(1, Relaxed);
                STALE_THERE[3].fetch_add(1, Relaxed);
                return false;
            }
            return true;
        }
        if now.saturating_sub(s.blanked) < AFTER_MS {
            return true;
        }
        let (print, mapped) = quiet_print(s.at, s.len);
        STALE_THERE[0].fetch_add(1, Relaxed);
        if mapped != 0 && mapped == s.mapped && print == s.print {
            STALE_THERE[1].fetch_add(1, Relaxed);
            there.push(s.slot);
        } else {
            STALE_THERE[3].fetch_add(1, Relaxed);
        }
        false
    });
    // Still shown null: the slot not made again since.
    if !there.is_empty() {
        let null = crate::descriptor::with_view_heap(|heap| {
            there
                .iter()
                .filter(|&&slot| heap.made.get(slot) == Some(0))
                .count()
        })
        .unwrap_or(0);
        STALE_THERE[2].fetch_add(null as u64, Relaxed);
    }
    let mut waiting = STALE_SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
    // (Samples taken meanwhile go after the older ones, room permitting.)
    let newer = std::mem::take(&mut *waiting);
    samples.extend(newer);
    samples.truncate(STALE_SAMPLES_MOST);
    STALE_SAMPLES_WAITING.store(samples.len(), Relaxed);
    *waiting = samples;
}

/// A made slot whose view a newer one clashed with, kept shown under
/// `VICTORY_STALE_ON_CHANGE=1` ([`stale_on_change`]): out of the upload queue
/// (what is uploaded from its memory may be the newer texture's), showing
/// the host copy it was made with, until a look finds its memory changed.
///
/// What a look compares is what the stale rule stands on: no two textures
/// share the block of their smallest levels ([`HEAD`]), so a newer texture
/// at its start or within 4 KiB of it writes that block when the title
/// fills it, and memory let go is unmapped. A print of the first [`HEAD`]
/// bytes of the slot's texture ([`head_print`]), and how many of its bytes
/// are mapped. The larger levels are not looked at: a title that streams a
/// texture's levels in place writes them past the smaller ones' block, and
/// the view of the smaller levels alone, at the same start, stays good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Doubt {
    /// The record the slot was made from (it stays doubted while it is).
    key: u64,
    /// The texture's memory: address, and bytes from its first level viewed.
    at: u64,
    len: u64,
    /// The print of its first block to compare with: taken at its first
    /// upload that found it filled ([`HostHeap::note_head`]), or at the first
    /// look. 0: not known yet.
    head: u64,
    /// Its bytes mapped at the first look (`u64::MAX`: not looked yet).
    mapped: u64,
    /// The frame from which it is looked at, and looks so far.
    due: u64,
    looks: u8,
}

/// What a look at a doubted slot found ([`Doubt::judge`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Its memory as it was: it stays shown, looked at again later.
    Kept,
    /// Its first block reads otherwise: written, or reused for another
    /// texture. Made null.
    Written,
    /// Less of it is mapped, or none: let go. Made null.
    Unmapped,
    /// Its first block read all zero at the look before and holds bytes
    /// now: filled (the title commits, writes the view, then streams or
    /// has the card fill it), not rewritten. It stays shown, compared
    /// with these bytes from now on, and is queued again so that its copy
    /// is uploaded.
    Filled,
}

/// Frames between looks at a doubted slot whose memory was found as it
/// was, at most (a runtime notice of the memory makes it due at once).
const DOUBT_FRAMES_MOST: u64 = 128;
/// Looks at doubted slots in a frame, at most (each reads 4 KiB and asks
/// how much of the texture is mapped).
const DOUBT_LOOKS_MOST: usize = 512;

impl Doubt {
    fn new(key: u64, at: u64, len: u64, head: Option<u64>, frame: u64) -> Doubt {
        Doubt {
            key,
            at,
            len,
            head: head.unwrap_or(0),
            mapped: u64::MAX,
            due: frame,
            looks: 0,
        }
    }

    /// A look at `frame` found the print `head` ([`head_print`]) and `mapped`
    /// bytes of the texture mapped.
    fn judge(&mut self, head: u64, mapped: u64, frame: u64) -> Verdict {
        if mapped == 0 || (self.mapped != u64::MAX && mapped < self.mapped) {
            return Verdict::Unmapped;
        }
        // Blank, then not: a fill.
        let filled = self.head == HEAD_BLANK && head != HEAD_BLANK;
        if !filled && self.head != 0 && head != self.head {
            return Verdict::Written;
        }
        self.head = head;
        self.mapped = if self.mapped == u64::MAX {
            mapped
        } else {
            self.mapped.max(mapped)
        };
        self.looks = self.looks.saturating_add(1);
        self.due = frame + (2u64 << self.looks.min(6)).min(DOUBT_FRAMES_MOST);
        if filled {
            Verdict::Filled
        } else {
            Verdict::Kept
        }
    }
}

/// The print of the first [`HEAD`] bytes of a texture at `at` of `len`
/// bytes (the block its smallest levels share), read through the copy that
/// stands unmapped pages (as zeros), without side effects; never 0, and
/// `None` where they all read zero.
pub(crate) fn head_print(at: u64, len: u64) -> Option<u64> {
    let bytes = HEAD.min(len) as usize;
    let mut buf = [0u8; HEAD as usize];
    if bytes == 0 {
        return None;
    }
    crate::host::copy_mapped(buf.as_mut_ptr(), at as *const u8, bytes, false);
    let read = &buf[..bytes];
    if read.iter().all(|&b| b == 0) {
        return None;
    }
    let print = crate::texture::digest(read).0;
    Some((print as u64 ^ (print >> 64) as u64) | 1)
}

/// The print [`head_print`] says of a block that reads all zero.
const HEAD_BLANK: u64 = 2;

/// The memory of the texture the record `key` views (a placed texture):
/// address, and bytes from the first level viewed.
fn doubt_span(key: u64) -> Option<(u64, u64)> {
    let View::Placed(false, resource, desc) = view_at(key as u32, (key >> 32) as u32)? else {
        return None;
    };
    if resource[0] == 1 {
        return None;
    }
    let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let len = crate::resource::placed_bytes_from(&resource, crate::resource::first_mip(&desc))?;
    (at != 0 && len != 0).then_some((at, len))
}

/// Whether the host copy the record `key` shows holds title bytes: one
/// upload filled it ([`crate::resource::HostTexture::holds`]) from memory
/// that did not read all zero.
fn copy_holds_title_bytes(key: u64) -> bool {
    let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
        return false;
    };
    shown_copy(&view).is_some_and(|copy| {
        copy.content.load(std::sync::atomic::Ordering::Relaxed) != crate::resource::CONTENT_BLANK
            && copy
                .holds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    })
}

/// The runtime mapped or unmapped title memory `[at, at + len)`, or is
/// about to write it through the kernel (`crate::watch`): the placed
/// textures there may have arrived, gone, or changed with no descriptor
/// written. The range is kept for the next texture pass
/// ([`HostHeap::texture_slots_remapped`]). Called with the runtime's own
/// locks held: this locks one mutex of its own and calls nothing.
pub(crate) fn remapped(at: usize, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    /// Ranges kept until a pass takes them.
    const MOST: usize = 1 << 15;
    let (start, end) = (at as u64, at.saturating_add(len) as u64);
    if end <= SPANNED[0].load(Relaxed) || start >= SPANNED[1].load(Relaxed) {
        return;
    }
    let mut ranges = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
    STALE[1].fetch_add(1, Relaxed);
    // Pages are mapped one after the other.
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
        return;
    }
    if ranges.len() >= MOST {
        // No pass runs (no shader that picks textures by index is bound):
        // the slots there are looked at when they are due, as before.
        STALE[2].fetch_add(ranges.len() as u64, Relaxed);
        ranges.clear();
    }
    ranges.push((start, end));
}

/// Ranges of memory, those that touch made one (DexNom/VIctory 921d8d3b:
/// several threads map and write, some 5,000 ranges a frame, the same
/// textures' over and over, and each was looked up).
fn join(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable();
    ranges.dedup_by(|next, last| {
        if next.0 > last.1 {
            return false;
        }
        last.1 = last.1.max(next.1);
        true
    });
}

/// Frames for which a slot a draw read through a table counts as a table's
/// slot ([`HostHeap::tabled`]).
const TABLED_FRAMES: u64 = 240;

/// Frames a write of a table's slot waits in the queue for the draw that
/// reads it, before the slot is taken for one shaders pick by index.
/// Frames as `crate::frame::current` counts them: in its opening cutscene
/// The title begins two or three of them per frame it presents
/// (435 begun in the 353 s of run 52's, for some 140 presented).
const TABLED_GRACE: u64 = 8;

/// Frames for which a record copied into a slot a draw read through a
/// table is left to such a draw ([`HostHeap::copied_tabled`]).
const COPIED_FRAMES: u32 = 8;

/// In [`HostHeap::tabled`]: a draw read the slot in that frame.
const TABLED_READ: u32 = 1 << 31;

/// Since the start: writes of texture views into slots that count as a
/// table's (due later), and slots that left the queue because a draw read
/// them through a table.
pub(crate) static TABLED_WRITES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the queue of textures picked by index knows of a title slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Waiting {
    /// The frame from which the slot is due.
    due: u64,
    /// The frame it was written in.
    written: u64,
    /// Which write of the queue put it here: the pass hands it back with
    /// what it did, so a slot written again meanwhile stays as written.
    write: u64,
    /// Looks in a row that found nothing to upload (its memory not mapped,
    /// or no more of it than at the last upload).
    looks: u8,
    /// Bytes of its memory that were mapped when it was last uploaded
    /// without all of it there; 0: not uploaded yet.
    mapped: u64,
    /// For a slot uploaded whole and looked at again
    /// ([`TextureQueue::recheck`]): where its memory is (address, bytes),
    /// the fingerprint it had at the upload, how many looks found it
    /// unchanged, and the frame of the upload. A fingerprint of 0: none.
    checked: (u64, u64, u64, u8, u64, Option<u64>),
    /// When the slot first waited for this (`crate::host::now_ms`), for
    /// `crate::texlate`: kept over writes until it is brought up to date;
    /// and whether it waited for its memory meanwhile.
    since: u64,
    waited: bool,
    /// When a look last found its memory away (or no more of it): 0 none.
    away: u64,
}

impl Waiting {
    /// For the census: 1 uploaded in part, 2 waiting for a look again
    /// after a whole upload, 3 its memory was away at the last look, 0 none.
    fn kind(&self) -> usize {
        if self.mapped > 0 {
            1
        } else if self.looks == 1 && self.checked.2 != 0 {
            2
        } else if self.looks > 0 {
            3
        } else {
            0
        }
    }
}

/// Puts `w` of slot `index` into a [`TextureQueue`]'s `by_due` and `kinds`
/// (`add`), or takes it out.
fn index_waiting(
    by_due: &mut std::collections::BTreeSet<(u64, u32)>,
    kinds: &mut [u64; 4],
    index: u32,
    w: &Waiting,
    add: bool,
) {
    if add {
        by_due.insert((w.due, index));
        kinds[w.kind()] += 1;
    } else {
        by_due.remove(&(w.due, index));
        kinds[w.kind()] -= 1;
    }
}

/// The queue of title slots whose texture view waits to be brought up to
/// date for shaders that pick textures by index: which are due, and in
/// which order (no host heap needed, so it is tested without one).
#[derive(Default)]
pub(crate) struct TextureQueue {
    slots: std::collections::BTreeMap<u32, Waiting>,
    writes: u64,
    /// Slots held back because the card had no room for the host copy
    /// they need ([`TextureQueue::hold`]), each with the write it was
    /// held as.
    held: std::collections::BTreeMap<u32, u64>,
    sleepers: std::collections::BTreeSet<(u64, u32)>,
    active: std::collections::HashSet<u32>,
    release_frame: Option<u64>,
    last_woken: (u64, u32),
    /// Which slots are in `slots`, for those who only want one out
    /// ([`Queued`]).
    queued: std::sync::Arc<Queued>,
    /// Every slot of `slots` by the frame it is due from: the pass takes
    /// the due ones from the front ([`TextureQueue::scan`]). Walking all of
    /// `slots` for them took 1.9 ms a frame on the pass's thread with the
    /// queue locked (27,000 slots waiting, some 150 of them due).
    by_due: std::collections::BTreeSet<(u64, u32)>,
    /// Slots of `slots` of each [`Waiting::kind`], for the census.
    kinds: [u64; 4],
}

/// A bit for each slot of a heap's [`TextureQueue`], changed under its lock
/// and read without it: most of the 50,000 descriptors a frame written,
/// looked at and made are not textures, and all of them took that lock to
/// take nothing out of the queue (12 ms a frame of waiting, run city1).
/// Empty: not known.
#[derive(Default)]
pub(crate) struct Queued(Box<[std::sync::atomic::AtomicU64]>);

impl Queued {
    fn new(slots: u32) -> Queued {
        Queued(
            (0..slots.div_ceil(64))
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
        )
    }

    fn set(&self, slot: u32, there: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        if let Some(word) = self.0.get(slot as usize / 64) {
            let bit = 1 << (slot % 64);
            if there {
                word.fetch_or(bit, SeqCst);
            } else {
                word.fetch_and(!bit, SeqCst);
            }
        }
    }

    /// Whether `slot` may be in the queue.
    fn may(&self, slot: u32) -> bool {
        let word = self.0.get(slot as usize / 64);
        word.is_none_or(|w| w.load(std::sync::atomic::Ordering::SeqCst) >> (slot % 64) & 1 != 0)
    }
}

/// Slots due of a [`TextureQueue`], of those looked at before and of the
/// others: the frame each was written in, the slot and its write's number.
type Due = [Vec<(u64, u32, u64)>; 2];

pub(crate) struct TextureLease<'a>(&'a HostHeap, u32);
impl Drop for TextureLease<'_> {
    fn drop(&mut self) {
        self.0
            .textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .remove(&self.1);
    }
}

impl TextureQueue {
    fn forget_hold(&mut self, index: u32) {
        if let Some(write) = self.held.remove(&index) {
            self.sleepers.remove(&(write, index));
        }
    }

    fn insert(&mut self, index: u32, waiting: Waiting) {
        self.forget_hold(index);
        if let Some(old) = self.slots.get(&index) {
            index_waiting(&mut self.by_due, &mut self.kinds, index, old, false);
        }
        index_waiting(&mut self.by_due, &mut self.kinds, index, &waiting, true);
        if self.slots.insert(index, waiting).is_none() {
            self.queued.set(index, true);
        }
    }

    fn take_out(&mut self, index: u32) -> bool {
        self.forget_hold(index);
        let old = self.slots.remove(&index);
        let was = old.is_some();
        if let Some(old) = old {
            index_waiting(&mut self.by_due, &mut self.kinds, index, &old, false);
            self.queued.set(index, false);
        }
        was
    }

    /// A texture view was written into slot `index` in `frame`, due from
    /// frame `due`. `seen`: it was not written, a draw or the pass made
    /// the host slot from a view the queue may hold already, which then
    /// stays as it is.
    fn written(&mut self, index: u32, frame: u64, due: u64, seen: bool) {
        if seen && self.slots.contains_key(&index) {
            return;
        }
        self.writes += 1;
        let write = self.writes;
        let (since, waited, away) = self.kept(index);
        self.insert(
            index,
            Waiting {
                due,
                written: frame,
                write,
                looks: 0,
                mapped: 0,
                checked: (0, 0, 0, 0, 0, None),
                since,
                waited,
                away,
            },
        );
    }

    /// What a slot written again keeps of its wait.
    fn kept(&self, index: u32) -> (u64, bool, u64) {
        self.slots.get(&index).map_or_else(
            || (crate::host::now_ms(), false, 0),
            |w| (w.since, w.waited || w.looks > 0 || w.mapped > 0, w.away),
        )
    }

    /// When slot `index` began to wait, whether it waited for its memory, and
    /// when a look last found that away.
    fn since(&self, index: u32) -> Option<(u64, bool, u64)> {
        self.slots
            .get(&index)
            .map(|w| (w.since, w.waited || w.looks > 0 || w.mapped > 0, w.away))
    }

    fn remove(&mut self, index: u32) {
        self.take_out(index);
    }

    #[cfg(test)]
    fn due(&self, frame: u64, max: usize) -> Vec<(u32, u64)> {
        Self::in_order(self.scan(frame, true).0, max, frame)
    }

    /// What [`TextureQueue::due`] says of `due` (with nothing held: some
    /// ten thousand slots are sorted).
    fn in_order([mut again, mut fresh]: Due, max: usize, frame: u64) -> Vec<(u32, u64)> {
        again.sort_unstable_by_key(|v| v.2);
        fresh.sort_unstable_by_key(|v| v.2);
        let count = max.min(again.len() + fresh.len());
        let mut newest = again.is_empty() || frame & 2 == 0;
        let mut retry = frame & 1 == 0;
        let mut fresh = fresh.into_iter();
        let mut order = Vec::with_capacity(count);
        while order.len() < count {
            let (_, index, write) = if !again.is_empty() && (retry || fresh.len() == 0) {
                again.pop().unwrap()
            } else {
                let next = if newest {
                    fresh.next_back()
                } else {
                    fresh.next()
                };
                newest = !newest;
                next.unwrap()
            };
            order.push((index, write));
            retry = !retry;
        }
        order
    }

    /// The entry of `index` if it is still the write the pass was handed.
    fn same(&self, index: u32, write: u64) -> Option<&Waiting> {
        self.slots.get(&index).filter(|w| w.write == write)
    }

    fn edit_wait(&mut self, index: u32, write: u64, edit: impl FnOnce(&mut Waiting)) -> bool {
        let Some(w) = self.slots.get_mut(&index).filter(|w| w.write == write) else {
            return false;
        };
        index_waiting(&mut self.by_due, &mut self.kinds, index, w, false);
        edit(w);
        index_waiting(&mut self.by_due, &mut self.kinds, index, w, true);
        true
    }

    /// Slot `index` is up to date: out of the queue until written again.
    fn done(&mut self, index: u32, write: u64) {
        if self.same(index, write).is_some() {
            self.take_out(index);
        }
    }

    /// Nothing to upload at slot `index` now: looked at again after 1, 2,
    /// 4, ... frames, at most `most`.
    fn later(&mut self, index: u32, write: u64, frame: u64, most: u64) {
        self.edit_wait(index, write, |w| {
            w.due = frame + (1u64 << w.looks.min(16)).min(most.max(1));
            w.looks = w.looks.saturating_add(1);
            w.away = crate::host::now_ms();
        });
    }

    /// The card has no room for the host copy slot `index` needs: it is
    /// not handed out again before the card has room again
    /// ([`TextureQueue::room`]). Nothing else of it changes: it
    /// is not a slot "waiting for its memory", and when it is due it has
    /// its old place among the slots never looked at. (It stayed due, so
    /// every pass on a full card looked at the same few hundred slots
    /// again and stopped there, and the slots behind them were never
    /// reached: the ones whose host copy exists and only wants bringing up
    /// to date, and the ones whose memory went, which is what lets host
    /// copies go and makes room.)
    fn hold(&mut self, index: u32, write: u64) {
        if self.edit_wait(index, write, |w| w.due = u64::MAX) {
            self.held.insert(index, write);
            self.sleepers.insert((write, index));
        }
    }

    /// The card has room again at `frame`: the slots held back for lack of
    /// it are due now, as if they had never been held. Returns how many.
    fn room(&mut self, frame: u64) -> usize {
        self.sleepers.clear();
        let held = std::mem::take(&mut self.held);
        let mut back = 0;
        for (index, write) in held {
            if self.edit_wait(index, write, |w| w.due = w.due.min(frame)) {
                back += 1;
            }
        }
        back
    }

    fn wake(&mut self, frame: u64, room: bool, wanted: &[(u32, u64)]) {
        for &(index, observed) in wanted {
            if let Some(&write) = self.held.get(&index)
                && write <= observed
            {
                self.forget_hold(index);
                self.edit_wait(index, write, |w| w.due = frame);
            }
        }
        if self.release_frame.replace(frame) == Some(frame) {
            return;
        }
        let limit = if room { 192 } else { 32 };
        for _ in 0..limit {
            use std::ops::Bound::{Excluded, Unbounded};
            let next = self
                .sleepers
                .range((Excluded(self.last_woken), Unbounded))
                .next()
                .or_else(|| self.sleepers.first())
                .copied();
            let Some((write, index)) = next else { break };
            self.last_woken = (write, index);
            self.sleepers.remove(&(write, index));
            self.held.remove(&index);
            self.edit_wait(index, write, |w| w.due = frame);
        }
    }

    /// Slot `index` was uploaded with `mapped` bytes of its memory there,
    /// not all of it: looked at again from frame `due`.
    fn partly(&mut self, index: u32, write: u64, due: u64, mapped: u64) {
        self.edit_wait(index, write, |w| {
            (w.due, w.looks, w.mapped) = (due, 0, mapped.max(1));
        });
    }

    /// Slot `index` was uploaded whole from memory `at` (address, bytes)
    /// with fingerprint `print`: looked at again from frame `due`, for a
    /// title that fills a texture's memory after it wrote the view (the
    /// `looks`-th such look; `uploaded` is the upload's frame).
    #[allow(clippy::too_many_arguments)]
    fn recheck(
        &mut self,
        index: u32,
        write: u64,
        due: u64,
        at: (u64, u64),
        print: u64,
        looks: u8,
        uploaded: u64,
        watch: Option<u64>,
    ) {
        self.edit_wait(index, write, |w| {
            (w.due, w.looks, w.mapped) = (due, 1, 0);
            w.checked = (at.0, at.1, print, looks, uploaded, watch);
        });
    }

    /// What [`TextureQueue::recheck`] noted of slot `index`, if it is
    /// waiting for such a look.
    fn checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64, Option<u64>)> {
        self.slots
            .get(&index)
            .map(|w| w.checked)
            .filter(|c| c.2 != 0)
    }

    /// The memory slot `index`'s texture lies in was mapped, unmapped or
    /// written in `frame`: the slot is looked at from frame `due` as one
    /// written now, whatever was known of it (a pass at work on it does
    /// not take it out).
    fn changed(&mut self, index: u32, frame: u64, due: u64) {
        self.writes += 1;
        let write = self.writes;
        let due = self.slots.get(&index).map_or(due, |w| w.due.min(due));
        let (since, waited, away) = self.kept(index);
        self.insert(
            index,
            Waiting {
                due,
                written: frame,
                write,
                looks: 0,
                mapped: 0,
                checked: (0, 0, 0, 0, 0, None),
                since,
                waited,
                away,
            },
        );
    }

    /// Bytes of slot `index`'s memory that were mapped at its last upload
    /// (0: not uploaded, or all of it was).
    fn mapped(&self, index: u32) -> u64 {
        self.slots.get(&index).map_or(0, |w| w.mapped)
    }

    /// Collect the due slots (the front of `by_due`) and the frame
    /// statistics under the queue lock. A scheduled recheck sets looks to one too, but
    /// already has a complete upload. A subsequent later() increments
    /// looks again even if the old fingerprint is still present.
    fn scan(&self, frame: u64, collect: bool) -> (Due, [u64; 7]) {
        let mut due = Due::default();
        let (mut count, mut oldest, mut overdue) = (0, 0, 0);
        for &(_, index) in self.by_due.range(..=(frame, u32::MAX)) {
            let Some(w) = self.slots.get(&index) else {
                continue;
            };
            count += 1;
            oldest = oldest.max(frame.saturating_sub(w.written));
            // A write due immediately uses zero. Its wait only starts
            // when the current view was written.
            overdue = overdue.max(frame.saturating_sub(w.due.max(w.written)));
            if collect {
                let fresh = usize::from(w.looks == 0 && w.mapped == 0);
                due[fresh].push((w.written, index, w.write));
            }
        }
        // In slot order, as a walk of `slots` gives them.
        for d in &mut due {
            d.sort_unstable_by_key(|v| v.1);
        }
        let [_, partly, rechecks, away] = self.kinds;
        let slots = self.slots.len() as u64;
        (due, [slots, count, away, partly, oldest, rechecks, overdue])
    }

    #[cfg(test)]
    fn census(&self, frame: u64) -> [u64; 7] {
        self.scan(frame, false).1
    }
}

/// Whether `view` is of a texture the title may fill itself: a texture it
/// placed in memory, or a texture object.
pub(crate) fn is_texture_view(view: &View) -> bool {
    match view {
        View::Placed(false, resource, _) => resource[0] != 1,
        View::Shader(r, _) => crate::resource::buffer_bytes(*r as crate::object::This).is_none(),
        _ => false,
    }
}

/// [`waiting_first`]: whether one more slot waiting for a texture object's
/// host copy may pass the card's room line in frame `frame` (counted).
pub(crate) fn waiting_admit(frame: u64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    static SPENT: AtomicU64 = AtomicU64::new(0);
    if FRAME.swap(frame, Relaxed) != frame {
        SPENT.store(0, Relaxed);
    }
    let ok = SPENT.fetch_add(1, Relaxed) < u64::from(waiting_first());
    if ok {
        UNMADE_MORE[MORE_ADMITTED].fetch_add(1, Relaxed);
    }
    ok
}

/// Whether `view` is a shader view of a placed texture at address 0 (no
/// memory given yet: [`unmade_shader_texture`]).
fn placed_at_zero(view: &View) -> bool {
    matches!(view, View::Placed(false, resource, desc)
        if resource[0] != 1 && desc[10] == 0 && desc[11] == 0)
}

/// Buffer views left null because the host would refuse them
/// ([`buffer_view_ok`]), since the start.
pub(crate) static REFUSED_VIEWS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Whether the host device is gone, and why (the first time it is asked
/// after that): for passes that make many views, to name the one that did
/// it.
pub(crate) fn device_removed() -> Option<String> {
    let host = host()?;
    // SAFETY: a plain query.
    let reason = unsafe { host.device.GetDeviceRemovedReason() };
    reason.err().map(|e| e.to_string())
}

/// Writes of title view-heap slots with a placed texture view and with a
/// view of a texture object, since the start (diagnostic counts).
pub(crate) static PLACED_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(crate) static OBJECT_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Bytes per element of a buffer view, as the console's descriptor holds
/// them for indexed reads (structured: the stride; raw: 1, the index is the
/// byte; typed: the format's); `None` if `view` is not a buffer view.
fn view_stride(view: &View) -> Option<u32> {
    let (stride, raw, format) = view_elements(view)?;
    Some(if stride > 0 {
        stride
    } else if raw {
        1
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes as u32)
    })
}

/// What else the table of strides says of a typed buffer view of an integer
/// format (`victory_shader::emit::VIEW_INTEGER`); 0 for any other view.
fn view_kind(view: &View) -> u32 {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    match view_elements(view) {
        Some((0, false, 3 | 7 | 12 | 17 | 25 | 30 | 36 | 42 | 50 | 57 | 62)) => VIEW_INTEGER,
        Some((0, false, 4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64)) => {
            VIEW_INTEGER | VIEW_SIGNED
        }
        _ => 0,
    }
}

fn raw_half_word(view: &View) -> u32 {
    if matches!(view, View::Unordered(..) | View::Placed(true, ..))
        && matches!(
            view_elements(view),
            Some((0, false, 12 | 14 | 36 | 38 | 57 | 59))
        )
        && buffer_range(view)
            .is_some_and(|(at, len)| at.is_multiple_of(RAW_ALIGN) && len.is_multiple_of(4))
    {
        victory_shader::emit::VIEW_RAW_HALF
    } else {
        0
    }
}

pub(crate) fn slot_word(view: &View) -> u32 {
    view_stride(view).unwrap_or(0) | view_kind(view) | raw_half_word(view)
}

/// A buffer view's structure stride, whether it is raw, and its format;
/// `None` if `view` is not a buffer view.
pub(crate) fn view_elements(view: &View) -> Option<(u32, bool, u32)> {
    const BUFFER: u32 = 1;
    let (words, unordered): (&[u32; 10], bool) = match view {
        View::Shader(_, Some(d)) if d[1] == BUFFER => (d, false),
        View::Unordered(_, _, Some(d)) if d[1] == BUFFER => (d, true),
        View::Placed(unordered, resource, d) if resource[0] == BUFFER => {
            (d[..10].try_into().ok()?, *unordered)
        }
        _ => return None,
    };
    // SAFETY: buffer views' union members.
    Some(unsafe {
        if unordered {
            let d = uav_desc(words);
            let b = d.Anonymous.Buffer;
            (
                b.StructureByteStride,
                b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0,
                d.Format.0 as u32,
            )
        } else {
            let d = srv_desc(words);
            let b = d.Anonymous.Buffer;
            (
                b.StructureByteStride,
                b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0,
                d.Format.0 as u32,
            )
        }
    })
}

/// Whether a buffer view that begins `offset` bytes into its host copy begins
/// where no host view can: raw views begin on 16 bytes, others on a multiple
/// of their elements (`stride` of a structured one, which is made raw where it
/// can be, `element` of a typed one). The console's begin on any dword, and
/// the title puts parameter blocks at ring positions: a raw view of 128 bytes
/// at 8 (the colour table bakes'), structured ones of elements that are no
/// divisor of their place (the culling's 456-byte constants). A typed one is
/// made on the same memory from further in ([`crate::shadow::phase`]); the
/// others are refused. With no raw twin, an untyped structured view also
/// has to begin on the raw alignment. A typed view of 12-byte elements is off
/// them when its start is a multiple of 16 but not a multiple of 12.
fn off_elements(offset: u64, stride: u32, raw: bool, element: u64, has_raw_twins: bool) -> bool {
    let align = RAW_ALIGN;
    let needs_raw = stride > 0 && stride.is_multiple_of(4) && !has_raw_twins;
    if raw || needs_raw {
        !offset.is_multiple_of(align)
    } else if stride > 0 {
        !offset.is_multiple_of(align) && !offset.is_multiple_of(u64::from(stride))
    } else {
        element > 0 && !offset.is_multiple_of(element)
    }
}

pub(crate) const RAW_ALIGN: u64 = 4;

/// Whether `view` has a raw twin when its host slot is made:
/// a buffer view or a constant buffer's.
fn twinned(view: &View) -> bool {
    matches!(view, View::Constant(..)) || view_elements(view).is_some()
}

/// The buffer the view at `start` is made on: `shadow`, the one its buffer
/// has, or the same memory from further in where the view is off that one's
/// elements ([`off_elements`]).
fn view_home(
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    start: u64,
    (stride, raw, format): (u32, bool, u32),
) -> std::sync::Arc<crate::shadow::Shadow> {
    let Some(offset) = shadow.offset_in(start).map(|_| shadow.offset(start)) else {
        return shadow;
    };
    let element = crate::resource::element(format).map_or(0, |(bytes, _)| bytes);
    // Pick the same copy when creating the descriptor and when refreshing it,
    // even if the latter lookup comes before the title creates its view heap.
    if stride > 0 {
        probe_view_limit();
    }
    let has_raw_twins = victory_shader::emit::raw_views() != 0;
    if !off_elements(offset, stride, raw, element, has_raw_twins) {
        return shadow;
    }
    if stride == 0
        && !raw
        && shadow.in_place()
        && let Some(phase) = crate::shadow::phase(&shadow, element, offset)
    {
        return phase;
    }
    shadow
}

/// For device-removed reports: what the slots of the title's view heap that
/// the words of user data may name hold now ([`crate::host::indirects`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn describe_slots(words: &[u32]) -> Vec<(usize, u32, String)> {
    super::with_view_heap(|host| {
        crate::host::indirects::slots(words, host.count, 6)
            .into_iter()
            .take(24)
            .map(|(word, slot)| (word, slot, host.describe_slot(slot).unwrap_or_default()))
            .collect()
    })
    .unwrap_or_default()
}

/// For `crate::book`: the bytes of up to `n` descriptors of the view heap from
/// slot `at` on (from the first twin on, where `at` lies before it and past
/// the others), as the card's heap has them: the first slot, the bytes, and
/// the slot behind the last one worth reading.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_bytes(at: u32, n: u32) -> Option<(u32, Vec<u8>, u32)> {
    super::with_view_heap(|host| {
        let own = host.count + host.dynamic;
        let end = if host.raw == 0 { own } else { host.raw + own };
        let at = if at >= own && at < host.raw {
            host.raw
        } else {
            at
        };
        let stop = if at < own { own } else { end };
        let n = n.min(stop.saturating_sub(at));
        if n == 0 || host.step != 32 {
            return None;
        }
        let mut bytes = vec![0u8; n as usize * 32];
        crate::host::read_into(host.cpu(at).ptr as *const u8, &mut bytes)
            .then_some((at, bytes, end))
    })?
}

/// For `crate::book`: what our books say of a slot of the view heap.
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_story(slot: u32) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::core::Interface;
    super::with_view_heap(|host| {
        let (index, twin) = if host.raw != 0 && slot >= host.raw { (slot - host.raw, true) } else { (slot, false) };
        let mut text = if index < host.count {
            format!("title slot {index}, made from {}", host.describe_slot(index).unwrap_or_default())
        } else {
            let taken = host.next.lock().unwrap_or_else(|e| e.into_inner()).1.get((index - host.count) as usize).copied();
            format!("dynamic slot {} (taken {taken:?})", index - host.count)
        };
        if twin {
            let made = host.twins.get(index as usize).map(|t| t.load(Relaxed));
            text.push_str(&format!(", its raw twin (made {made:?})"));
        }
        if let Some(at) = host.written.get(slot as usize) {
            text.push_str(&format!(", written last at {:.1} s", f64::from(at.load(Relaxed)) / 1e3));
        }
        let before = BEFORE.lock().unwrap_or_else(|e| e.into_inner()).get(&index).copied();
        if let Some((was, at, (started, finished), by)) = before {
            let what = match view_at(was as u32, (was >> 32) as u32) {
                _ if was == 0 => "nothing (or the neutral texture)".into(),
                None => "a view that is gone".into(),
                Some(view) => format!("{view:?}").chars().take(160).collect::<String>(),
            };
            text.push_str(&format!(
                ", changed ({by}) at {:.3} s with submissions {started} begun and {finished} finished, showed before: {what}",
                at as f64 / 1e3
            ));
        }
        let kept = host.kept_in(index);
        match kept {
            None => text.push_str(", holds nothing"),
            Some(resource) => {
                // SAFETY: a resource the slot holds.
                let d = unsafe { resource.GetDesc() };
                let gpu = if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                    // SAFETY: as above.
                    unsafe { resource.GetGPUVirtualAddress() }
                } else {
                    0
                };
                text.push_str(&format!(
                    ", holds {:#x}: dimension {} {}x{}x{} levels {} f{} at {gpu:#x}, {} references",
                    resource.as_raw() as usize,
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.MipLevels,
                    d.Format.0,
                    crate::host::references(&resource)
                ));
            }
        }
        text
    })
    .unwrap_or_default()
}

/// Host heaps' GPU ranges (start, bytes, bytes per slot, sampler), for
/// device-removed reports: a shader indexing a heap past its end faults.
static GPU_RANGES: Mutex<Vec<(u64, u64, u64, bool)>> = Mutex::new(Vec::new());

/// For device-removed reports: where host GPU address `va` lies against
/// the host descriptor heaps.
pub(crate) fn near_heaps(va: u64) -> String {
    let ranges = GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for &(start, bytes, step, sampler) in ranges.iter() {
        let kind = if sampler { "sampler" } else { "view" };
        let place = if va < start {
            format!("{:#x} below", start - va)
        } else if va < start + bytes {
            format!("inside, slot {}", (va - start) / step)
        } else {
            format!(
                "{:#x} past its end (slot {})",
                va - start - bytes,
                (va - start) / step
            )
        };
        text.push_str(&format!("; {kind} heap {start:#x}+{bytes:#x}: {place}"));
    }
    text
}

/// The size of every host view heap, more than the 1,000,000 views of
/// resource binding tiers 1 and 2 (a host that stops there does not run the
/// title, [`probe_view_limit`]): the title's heap (a little over 1,000,000
/// views in the retail game) plus [`DYNAMIC`] fits with room to spare, and
/// the last slot is the null slot every view index at or past it reads.
const VIEWS: u32 = 1 << 21;

/// The smaller heap a host that cannot hold [`VIEWS`] takes instead: the
/// title's own heap (its highest seen slot is about 720,000) plus the
/// dynamic slots, and the null slot at the end. Ported from the
/// delacor/VIctory fork's `PORTABLE_VIEWS` fallback, which runs the same
/// title on a Navi 14 with a 256 MiB BAR that refuses a 2^21-view heap.
const PORTABLE_VIEWS: u32 = 1_000_000;

/// Picks, once, the null slot at the end of every host view heap and tells
/// the translator now (`set_view_heap_limit`) instead of when the title's
/// heap is made: a shader keeps the limit it was translated with, and the
/// title makes 25 pipelines (their shaders translated at once) before it
/// makes its view heap. Called before a shader is translated and before a
/// view heap is made.
///
/// Every host clamps. A host that caps view heaps at 1,000,000 views
/// (NVIDIA) hung on a view index past the heap; one that does not (AMD
/// RDNA3, RX 7900 XT) took a page fault and removed the device on entering
/// the world: a compute program read view slot 16,777,088 (0xffff80) of a
/// heap of 1,507,328, past its end. Unclamped, that index is undefined on
/// any host.
pub(crate) fn probe_view_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(host) = host() else { return };
        let fits = |count: u32| {
            // SAFETY: plain heap creation; the heap is released at once.
            let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            };
            made.is_ok()
        };
        // A host that cannot hold VIEWS (its descriptor allocation fails) may
        // still hold PORTABLE_VIEWS: on such a host the title's heap fills
        // most of the slots, and a view index past the null slot reads the
        // null slot (never an address past the heap). Checked from the first
        // shader on, before the title makes its heap.
        let views = if fits(VIEWS) {
            VIEWS
        } else if fits(PORTABLE_VIEWS) {
            PORTABLE_VIEWS
        } else {
            crate::host::fail(format_args!(
                "the host makes no view heap of {PORTABLE_VIEWS} views: the title's view records are read through one"
            ))
        };
        tracing::info!(
            views,
            "host view heaps hold {views} views; view indices are clamped to the null slot at the end from the first shader on"
        );
        victory_shader::emit::set_view_heap_limit(views - 1);
        victory_shader::emit::set_records(views - 1 - crate::records::RESERVED);
        if fits(2 * victory_shader::emit::RECORD_TWINS) {
            victory_shader::emit::set_record_twins(victory_shader::emit::RECORD_TWINS);
        } else {
            tracing::warn!("records: no room for integer twins of typed buffer views; shaders that move their 16-bit channels as integers read them converted");
        }
    });
}

/// Slots past the title's in a view heap, for tables a draw needs made
/// afresh (constant buffers copied per draw). A list holds the slots it
/// took until it is reset (its submissions have run) or released.
/// 2^16 ran out in the world ("no free dynamic descriptor slots", run 11;
/// upstream PR #336 takes 2^18).
pub(crate) const DYNAMIC: u32 = 1 << 18;

/// [`DYNAMIC`] for a heap of `count` title slots whose null slot is `null` (0:
/// none): up to four times as many where the host heap has the room. 2^18 ran
/// out in the title's bigger places (session play-1125-0127: 27,000 to 35,000
/// tables a frame, up to 3,285 of them refused, with 2,639 indirect draws and
/// dispatches).
fn dynamic_slots(count: u32, null: u32) -> u32 {
    let most = 1048576;
    null.saturating_sub(count).min(most).max(DYNAMIC)
}

impl HostHeap {
    pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
        let host = host()?;
        let kind = if sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        let make = |count: u32| -> windows::core::Result<ID3D12DescriptorHeap> {
            // SAFETY: plain heap creation.
            unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            }
        };
        // A view heap ends at the null slot shaders clamp view indices to
        // (`probe_view_limit`), whatever the title's own count: the title's
        // slots, then the dynamic ones, then null up to and with that slot.
        // Sampler heaps always back the full 2,048 hardware limit and reserve
        // slot 2,047 as a permanent null point sampler so `umin(index, 2047)`
        // in `victory-shader` never reads past smaller title sampler heaps.
        const SAMPLERS: u32 = 2048;
        if !sampler {
            probe_view_limit();
        }
        let null = if sampler {
            SAMPLERS - 1
        } else {
            victory_shader::emit::view_heap_limit()
        };
        let raw = if sampler {
            0
        } else {
            victory_shader::emit::record_twins()
        };
        let extra = if sampler {
            0
        } else {
            dynamic_slots(count, null).saturating_sub(crate::records::RESERVED)
        };
        let (heap, count, size) = if sampler {
            let fitted = count.min(SAMPLERS - 1);
            match make(SAMPLERS) {
                Ok(heap) => (heap, fitted, SAMPLERS),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else if null == 0 {
            match make(count + extra) {
                Ok(heap) => (heap, count, count + extra),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else {
            let size = if raw == 0 { null + 1 } else { 2 * raw };
            let fitted = if count + extra <= null {
                count
            } else {
                // shortcut: descriptors past the host's limit are left out; a title that reaches
                // them needs remapping. They read the null slot instead.
                tracing::warn!(
                    count,
                    "host view heap capped at {size}; views past it read a null slot"
                );
                null - extra
            };
            match make(size) {
                Ok(heap) => (heap, fitted, size),
                Err(e) => {
                    tracing::warn!(error = %e, count, size, "no host view heap");
                    return None;
                }
            }
        };
        // SAFETY: a live heap.
        let (cpu, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                host.device.GetDescriptorHandleIncrementSize(kind),
            )
        };
        tracing::debug!(count, sampler, "host descriptor heap");
        // SAFETY: a live shader-visible heap.
        let gpu = unsafe { heap.GetGPUDescriptorHandleForHeapStart().ptr };
        GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner()).push((
            gpu,
            u64::from(size) * u64::from(step),
            u64::from(step),
            sampler,
        ));
        let strides = (!sampler)
            .then(|| {
                // The strides, then the views' title addresses
                // (`victory_shader::emit::VIEW_ADDRESSES`).
                let bytes = u64::from(victory_shader::emit::SLOT_STRIDES_BYTES);
                let (buffer, data) = host.upload_buffer(bytes)?;
                // SAFETY: the buffer's whole mapping; a live buffer.
                let gpu = unsafe {
                    std::ptr::write_bytes(data, 0, bytes as usize);
                    buffer.GetGPUVirtualAddress()
                };
                crate::host::name(&buffer, || "element strides by view heap slot".to_owned());
                Some((buffer, gpu, data as usize))
            })
            .flatten();
        let queued = std::sync::Arc::new(Queued::new(if sampler { 0 } else { count }));
        let h = HostHeap {
            materials: Default::default(),
            buffer_sweep: Mutex::default(),
            heap,
            cpu,
            step,
            count,
            dynamic: extra,
            sampler,
            raw,
            twins: (0..if raw == 0 { 0 } else { count + extra })
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect(),
            #[cfg(feature = "diagnostics")]
            written: (0..if sampler || !crate::book::on() {
                0
            } else {
                size
            })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            made: Made::new(count as usize),
            quick: (0..count)
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
            away: Mutex::default(),
            kept: (0..count + extra).map(|_| Mutex::new(None)).collect(),
            next: Mutex::new((0, vec![false; extra as usize])),
            free: std::sync::atomic::AtomicU32::new(extra),
            too_long: std::sync::atomic::AtomicU32::new(u32::MAX),
            strides,
            buffers: Slots::new(count as usize),
            changed: Slots::new(count as usize),
            textures: Mutex::new(TextureQueue {
                queued: queued.clone(),
                ..Default::default()
            }),
            queued,
            tabled: (0..if sampler { 0 } else { count })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            placed: {
                let spans = std::sync::Arc::new(Mutex::new(Spans {
                    keep_same_start: !sampler && keep_same_start(),
                    on_change: !sampler && stale_on_change(),
                    head_window: !sampler && !stale_overlap_only(),
                    ..Default::default()
                }));
                if !sampler {
                    PLACED_SPANS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(std::sync::Arc::downgrade(&spans));
                }
                spans
            },
            content: {
                let inbox = std::sync::Arc::<ContentWrites>::default();
                if !sampler {
                    let mut sinks = INBOXES.lock().unwrap_or_else(|e| e.into_inner());
                    sinks.retain(|weak| weak.strong_count() != 0);
                    sinks.push(std::sync::Arc::downgrade(&inbox));
                }
                inbox
            },
            spanned: Slots::new((count + extra) as usize),
            null_why: (0..if sampler { 0 } else { count })
                .map(|_| std::sync::atomic::AtomicU8::new(0))
                .collect(),
            on_change: !sampler && stale_on_change(),
            doubts: Mutex::default(),
            doubted: Slots::new(if sampler { 0 } else { count as usize }),
            doubts_frame: std::sync::atomic::AtomicU64::new(u64::MAX),
            heads: Mutex::default(),
            resting: Slots::new(if sampler { 0 } else { count as usize }),
            waits: Slots::new(if sampler { 0 } else { count as usize }),
            waits_since: Mutex::default(),
            waits_first: Mutex::default(),
            unmade_why: (0..if sampler { 0 } else { count })
                .map(|_| std::sync::atomic::AtomicU8::new(0))
                .collect(),
            unmade_since: (0..if sampler { 0 } else { count })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            gone_kept: Mutex::default(),
        };
        // A slot never written is undefined: shaders reading one (a slot
        // the title wrote in a way we do not know, or a table entry no
        // used-resource entry names) read a wild address. Every slot starts
        // null instead.
        let started = crate::clock::Instant::now();
        if let Err(e) = h.fill_null(kind, size) {
            tracing::warn!(error = %e, "host descriptor heap not made null");
        }
        tracing::debug!(
            ms = started.elapsed().as_millis(),
            "host descriptor heap made null"
        );
        Some(h)
    }

    /// Makes the first `total` slots null: one null slot in a CPU-side heap,
    /// doubled by copies to a block, the block copied over the heap.
    fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
        const BLOCK: u32 = 1 << 16;
        let Some(host) = host() else { return Ok(()) };
        // SAFETY: plain heap creation and copies inside live heaps.
        unsafe {
            let block: ID3D12DescriptorHeap =
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: BLOCK,
                        ..Default::default()
                    })?;
            let start = block.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (i * self.step) as usize,
            };
            // (The twins are null buffer views.)
            let ends = if self.raw == 0 {
                [total, total]
            } else {
                [self.raw.min(total), total]
            };
            let mut done = 0;
            for (twin, end) in ends.into_iter().enumerate() {
                if done == end {
                    continue;
                }
                if self.sampler {
                    null_sampler(start);
                } else if twin == 1 {
                    null_buffer_view(start);
                } else {
                    null_view(start);
                }
                let mut filled = 1;
                while filled < BLOCK {
                    let n = filled.min(BLOCK - filled);
                    host.device
                        .CopyDescriptorsSimple(n, at(filled), start, kind);
                    filled += n;
                }
                while done < end {
                    let n = BLOCK.min(end - done);
                    host.device
                        .CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                    done += n;
                }
            }
        }
        Ok(())
    }

    /// A plain point sampler at slot `index`, for sampler slots without a
    /// view.
    fn null_sampler(&self, index: u32) {
        null_sampler(self.at(index));
        self.put(index);
    }
}

/// A plain point sampler at `at`.
fn null_sampler(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        ..Default::default()
    };
    // SAFETY: a slot of a sampler heap of ours.
    unsafe { host.device.CreateSampler(&desc, at) };
}

impl HostHeap {
    /// `n` consecutive free dynamic slots (view heaps only), taken until
    /// [`HostHeap::release`]: the first's index.
    pub(crate) fn dynamic(&self, n: u32) -> Option<u32> {
        if self.sampler || n == 0 || n > self.dynamic {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        let started = crate::clock::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::DynamicAsked, 1);
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let (next, taken) = &mut *guard;
        let enough = self.free.load(std::sync::atomic::Ordering::Relaxed) >= n
            && n < self.too_long.load(std::sync::atomic::Ordering::Relaxed);
        let n = n as usize;
        // Search from `next` on, then from the start (extending past cursor by
        // n - 1 so contiguous runs crossing the cursor are not missed).
        let cursor = *next as usize;
        let end = self.dynamic as usize;
        let second_end = cursor.saturating_add(n.saturating_sub(1)).min(end);
        let starts = (cursor..end).chain(0..second_end);
        let mut run = 0;
        let mut found = None;
        let mut last = usize::MAX;
        for at in starts.take(if enough { usize::MAX } else { 0 }) {
            // A run cannot wrap past the end.
            if at != last.wrapping_add(1) {
                run = 0;
            }
            last = at;
            run = if taken[at] { 0 } else { run + 1 };
            if run == n {
                found = Some(at + 1 - n);
                break;
            }
        }
        let Some(first) = found else {
            if enough {
                self.too_long
                    .fetch_min(n as u32, std::sync::atomic::Ordering::Relaxed);
            }
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(n, "no free dynamic descriptor slots: a table is not made")
            });
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::DynamicRefused, 1);
                add(C::DynamicNs, started.elapsed().as_nanos() as u64);
            }
            return None;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::DynamicNs,
            started.elapsed().as_nanos() as u64,
        );
        taken[first..first + n].fill(true);
        self.free
            .fetch_sub(n as u32, std::sync::atomic::Ordering::Relaxed);
        *next = ((first + n) % end) as u32;
        let first = self.count + first as u32;
        for index in first..first + n as u32 {
            self.table_word(index, 0);
        }
        Some(first)
    }

    fn table_word(&self, index: u32, word: u32) {
        if let Some((_, _, data)) = &self.strides
            && index >= self.count
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            unsafe { (*data as *mut u32).add(index as usize).write_volatile(word) };
        }
    }

    /// The title slots this heap has host slots for; fewer than the title's
    /// when the host caps its size.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// The GPU address of the table of element strides by title slot (view
    /// heaps).
    pub(crate) fn strides_gpu(&self) -> Option<u64> {
        self.strides.as_ref().map(|s| s.1)
    }

    /// The table's buffer, for a list to hold.
    pub(crate) fn strides_buffer(&self) -> Option<&ID3D12Resource> {
        self.strides.as_ref().map(|s| &s.0)
    }

    /// Up to `max` title slots whose texture view is due at `frame`, each
    /// with its write number, in the order to serve them
    /// ([`TextureQueue::due`]), and the queue's counts
    /// ([`TextureQueue::scan`]).
    pub(crate) fn texture_slots_due(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, [u64; 7]) {
        self.texture_slots_wanted(frame, max, &[])
    }

    pub(crate) fn wake_texture_stream(&self, frame: u64, room: bool, wanted: &[(u32, u64)]) {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake(frame, room, wanted);
    }

    pub(crate) fn lease_texture(
        &self,
        frame: u64,
        index: u32,
        write: u64,
    ) -> Option<TextureLease<'_>> {
        let mut q = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if !q
            .slots
            .get(&index)
            .is_some_and(|w| w.write == write && w.due <= frame)
            || !q.active.insert(index)
        {
            return None;
        }
        Some(TextureLease(self, index))
    }

    pub(crate) fn material_stamp(&self) -> u64 {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .writes
    }

    pub(crate) fn texture_slots_wanted(
        &self,
        frame: u64,
        max: usize,
        wanted: &[(u32, u64)],
    ) -> (Vec<(u32, u64)>, [u64; 7]) {
        let (due, census, mut priority) = {
            let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            let priority: Vec<_> = wanted
                .iter()
                .filter_map(|&(slot, stamp)| {
                    let w = textures.slots.get(&slot)?;
                    (w.due <= frame && w.write <= stamp && !textures.held.contains_key(&slot))
                        .then_some((slot, w.write))
                })
                .collect();
            let (due, census) = textures.scan(frame, max != 0);
            (due, census, priority)
        };
        let mut order = TextureQueue::in_order(due, max, frame);
        // `waiting_first`: slots waiting for a texture object's host copy
        // first (held back or not), a frame's worth.
        let first = self.waiting_first_due(frame);
        if !first.is_empty() {
            order.retain(|item| !first.contains(item));
            UNMADE_MORE[5].fetch_add(first.len() as u64, std::sync::atomic::Ordering::Relaxed);
            order.splice(0..0, first);
        }
        if !priority.is_empty() {
            let mut at = (frame % 4) as usize;
            for item in priority.drain(..) {
                if at >= order.len() {
                    break;
                }
                match order.iter().position(|v| *v == item) {
                    Some(pos) if pos <= at => continue,
                    Some(pos) => order[at..=pos].rotate_right(1),
                    None => {
                        order[at..].rotate_right(1);
                        order[at] = item;
                    }
                }
                static PROMOTED: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = PROMOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!(
                        frame,
                        slot = item.0,
                        promoted = n,
                        "material textures prioritized in the upload queue"
                    );
                }
                at += 4;
            }
        }
        (order, census)
    }

    /// [`waiting_first`]: of the slots noted waiting for a texture object's
    /// host copy, up to its count of those still waiting and queued, made
    /// due at `frame` (held back or not), with their write number. The rest
    /// are noted again for the next pass.
    fn waiting_first_due(&self, frame: u64) -> Vec<(u32, u64)> {
        let most = waiting_first() as usize;
        let noted =
            std::mem::take(&mut *self.waits_first.lock().unwrap_or_else(|e| e.into_inner()));
        if noted.is_empty() || most == 0 {
            return Vec::new();
        }
        let mut first = Vec::new();
        let mut later = Vec::new();
        {
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for index in noted {
                if !self.waits.has(index) || first.iter().any(|&(i, _)| i == index) {
                    continue;
                }
                if first.len() >= most {
                    if !later.contains(&index) {
                        later.push(index);
                    }
                    continue;
                }
                let Some(write) = textures.slots.get(&index).map(|w| w.write) else {
                    continue;
                };
                textures.forget_hold(index);
                textures.edit_wait(index, write, |w| w.due = w.due.min(frame));
                first.push((index, write));
            }
        }
        if !later.is_empty() {
            self.waits_first
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(later);
        }
        first
    }

    /// Whether title slot `index` (its record at `handle`) waits for the
    /// host copy of a texture object the title fills ([`waiting_first`]):
    /// the texture pass lets it past the room line.
    pub(crate) fn texture_slot_waits(&self, index: u32, handle: u64) -> bool {
        self.waits.has(index)
            && record_key(handle) != 0
            && matches!(super::view(handle), Some(View::Shader(r, _))
                if crate::resource::host_waits(r as crate::object::This)
                    && crate::resource::title_fills(r as crate::object::This))
    }

    /// A number that changes when a slot is written or made due anew, and
    /// whether memory was noted since a pass last took the notes.
    pub(crate) fn texture_news(&self) -> (u64, bool) {
        let writes = self
            .textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .writes;
        let noted = |ranges: &Mutex<Vec<(u64, u64)>>| {
            !ranges.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
        };
        (
            writes,
            noted(&REMAPPED)
                || !self
                    .content
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty(),
        )
    }

    /// Every title slot of the queue that is due at `frame`, and whether
    /// it was uploaded before (in part, or whole and waiting for another
    /// look): for the card accounting line
    /// (`crate::resource::card_accounting`).
    pub(crate) fn texture_slots_all_due(&self, frame: u64) -> Vec<(u32, bool)> {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures
            .slots
            .iter()
            .filter(|(_, w)| w.due <= frame)
            .map(|(&index, w)| (index, w.mapped > 0 || w.checked.2 != 0))
            .collect()
    }

    /// The texture view of title slot `index` (as handed out with `write`)
    /// was brought up to date: due again from frame `again` (uploaded with
    /// that many bytes of its memory there, not all), or not until the
    /// slot is written again.
    pub(crate) fn texture_slot_since(&self, index: u32) -> Option<(u64, bool, u64)> {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .since(index)
    }

    /// The texture view of title slot `index` (as handed out with `write`)
    /// was brought up to date: see [`HostHeap::texture_slot_done`].
    pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        match again {
            Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
            None => textures.done(index, write),
        }
    }

    /// Title slot `index` was uploaded whole: see [`TextureQueue::recheck`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn texture_slot_recheck(
        &self,
        index: u32,
        write: u64,
        due: u64,
        at: (u64, u64),
        print: u64,
        looks: u8,
        uploaded: u64,
        watch: Option<u64>,
    ) {
        {
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            textures.recheck(index, write, due, at, print, looks, uploaded, watch);
        }
        // Just uploaded (or found held already).
        if looks == 0 {
            self.note_head(index, at.0, at.1);
        }
    }

    /// See [`TextureQueue::checked`].
    pub(crate) fn texture_slot_checked(
        &self,
        index: u32,
    ) -> Option<(u64, u64, u64, u8, u64, Option<u64>)> {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .checked(index)
    }

    /// Nothing to upload at title slot `index` now (its memory is not
    /// mapped, or no more of it than before): looked at again after 1, 2,
    /// 4, ... frames, at most `most`.
    pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures.later(index, write, frame, most);
    }

    /// See [`TextureQueue::hold`].
    pub(crate) fn texture_slot_held(&self, index: u32, write: u64) {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hold(index, write);
    }

    /// See [`TextureQueue::room`].
    pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .room(frame)
    }

    /// Bytes of title slot `index`'s memory that were mapped when it was
    /// last uploaded in part (0: not uploaded, or whole).
    pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mapped(index)
    }

    /// Takes the ranges of title memory the runtime mapped, unmapped or
    /// wrote since the last call ([`remapped`]) and makes the slots whose
    /// placed texture lies there due from the next frame (by when a write
    /// under way has landed): memory that arrived is uploaded, memory that
    /// went makes the slot null ([`HostHeap::texture_slot_gone`]), and a
    /// texture streamed into the place of another of the same description
    /// is uploaded although no descriptor says so. Slots tables read are
    /// left to their draws. Returns how many slots it made due.
    /// shortcut: the ranges are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    pub(crate) fn texture_slots_remapped(&self, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let written = std::mem::take(&mut *self.content.lock().unwrap_or_else(|e| e.into_inner()));
        let mut ready = if written.is_empty() {
            0
        } else {
            self.written_slots(written.into_iter(), frame)
        };
        // Slots of textures moved out of a block being emptied ([`moved`]).
        let moved = std::mem::take(&mut *MOVED.lock().unwrap_or_else(|e| e.into_inner()));
        if !moved.is_empty() {
            let mut slots: Vec<u32> = {
                let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
                moved.iter().flat_map(|&start| placed.slots_at(start)).collect()
            };
            slots.sort_unstable();
            slots.dedup();
            slots.retain(|&slot| !self.tabled_lately(slot, frame));
            self.doubted_out(&mut slots, frame);
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for &slot in &slots {
                textures.changed(slot, frame, frame + 1);
            }
            ready += slots.len();
        }
        let mut ranges = std::mem::take(&mut *REMAPPED.lock().unwrap_or_else(|e| e.into_inner()));
        if ranges.is_empty() {
            return ready;
        }
        join(&mut ranges);
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges
                .iter()
                .flat_map(|&(start, end)| placed.slots_in(start, end))
                .collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        self.doubted_out(&mut slots, frame);
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for &slot in &slots {
            textures.changed(slot, frame, frame + 1);
        }
        STALE[3].fetch_add(slots.len() as u64, Relaxed);
        slots.len() + ready
    }

    /// The slots whose placed texture holds bytes of `ranges` (start, end),
    /// content written under them ([`Spans::slots_holding`]): those
    /// uploaded before the write show the bytes from before and are made
    /// due at `frame`; one still waiting for its first upload is left as it
    /// is (that upload takes the bytes that are there by then). Slots
    /// tables read are left to their draws. Returns how many it made due.
    fn written_slots(&self, ranges: impl Iterator<Item = (u64, u64)>, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges
                .flat_map(|(start, end)| placed.slots_holding(start, end))
                .collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        self.doubted_out(&mut slots, frame);
        let held = slots.len();
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        // Uploaded before: out of the queue, or in it after an upload (in
        // part, or whole and being looked at again).
        slots.retain(|slot| {
            textures
                .slots
                .get(slot)
                .is_none_or(|w| w.mapped > 0 || w.checked.2 != 0)
        });
        CONTENT_SLOTS[0].fetch_add(held as u64, Relaxed);
        CONTENT_SLOTS[1].fetch_add(slots.len() as u64, Relaxed);
        for &slot in &slots {
            textures.changed(slot, frame, frame);
        }
        slots.len()
    }

    /// Whether host slot `index` is made from the very record the title
    /// has at `handle` now. Its host texture then exists (a slot keeps what
    /// it views), so bringing that texture up to date takes no memory of
    /// the card.
    pub(crate) fn texture_slot_made_from(&self, index: u32, handle: u64) -> bool {
        if index >= self.count {
            return false;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let key = u64::from(generation) << 32 | u64::from(i);
        if tag != VIEW_TAG {
            return false;
        }
        // And the slot holds a host resource: a slot is also noted as made
        // from a view the host could not make (`make` gave nothing, the
        // slot is null and keeps nothing). The host copy of such a
        // texture is held by no slot, may have been let go, and would be
        // made anew here, with the card full.
        if key == 0 || self.made.get(index) != Some(key) {
            return false;
        }
        let _made = self.made.lock(index);
        self.made.get(index) == Some(key) && self.kept_in(index).is_some()
    }

    /// Makes again the host slots of the placed textures whose host copy
    /// changed for one with more levels since the last call
    /// ([`levels_changed_after`]), each from the view it was made from
    /// ([`make`]). Only slots that are made; a slot draws read through a
    /// table is made by its draw. Returns how many it made.
    /// shortcut: the starts are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    pub(crate) fn texture_views_remade(&self) -> usize {
        if self.sampler {
            return 0;
        }
        {
            let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
            if !after.is_empty() {
                let finished = crate::host::submissions().1;
                let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
                after.retain(|&(at, start)| {
                    if at <= finished {
                        now.push(start);
                    }
                    at > finished
                });
            }
        }
        let starts = std::mem::take(&mut *RESHOWN.lock().unwrap_or_else(|e| e.into_inner()));
        if starts.is_empty() {
            return 0;
        }
        let slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts
                .iter()
                .flat_map(|&start| placed.slots_at(start))
                .collect()
        };
        let mut remade = 0;
        for slot in slots {
            let _made = self.made.lock(slot);
            let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
                continue;
            };
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                continue;
            };
            if let Some(kept) = make_descriptor(&view, self.at(slot), None, true) {
                self.put(slot);
                self.keep(slot, kept);
                remade += 1;
            }
        }
        remade
    }

    /// The memory of the texture title slot `index` views is not mapped
    /// (any more): a host slot made from it becomes null again, so that
    /// the host copy can be let go (`crate::resource::let_go_idle`; a slot
    /// keeps what it views). True if the slot was made.
    ///
    /// Not at the first look: a title that moves a texture in its streaming
    /// memory unmaps it before it maps it again, and what was shown went black
    /// for the pictures in between (session play-1125-0127: faces, books,
    /// posters and sleeves for 0.3 to 2 s). Only when it is still away
    /// `AWAY_MS` after it was first found away.
    pub(crate) fn texture_slot_gone(&self, index: u32) -> bool {
        const AWAY_MS: u64 = 3000;
        let wait = AWAY_MS;
        let _made = self.made.lock(index);
        let Some(key) = self.made.get(index).filter(|&key| key != 0) else {
            return false;
        };
        let now = crate::host::now_ms();
        {
            let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
            match away.get(&index) {
                Some(&(was, since)) if was == key && now.saturating_sub(since) < wait => {
                    return false;
                }
                Some(&(was, _)) if was == key => {
                    away.remove(&index);
                }
                _ if wait == 0 => {}
                _ => {
                    away.insert(index, (key, now));
                    return false;
                }
            }
        }
        self.unmake(index);
        self.null_because(index, NULL_GONE);
        STALE[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Whether host slot `index` shows the placed texture the title's record
    /// at `handle` views, by an earlier view of it.
    pub(crate) fn texture_slot_shows_other(&self, index: u32, handle: u64) -> bool {
        let key = record_key(handle);
        let Some(shown) = self.made.get(index) else {
            return false;
        };
        if key == 0 || shown == 0 || shown == key {
            return false;
        }
        let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
        matches!((view(shown), view(key)), (Some(a), Some(b)) if same_placed_texture(&a, &b))
    }

    /// Slot `index` is made from the record at `handle` (what it is now)
    /// when `list`, which holds the upload of what that view shows, has run:
    /// until then it shows what it showed. (Made at once, the frames on the
    /// card read the new view before its levels were filled.)
    pub(crate) fn texture_slot_flip(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        self.flip(list, index, handle, None);
    }

    /// The same of a slot that shows nothing of the texture the record at
    /// `handle` views, or something else: until then it shows the neutral
    /// texture.
    pub(crate) fn texture_slot_show_after(
        &self,
        list: &crate::host::HostList,
        index: u32,
        handle: u64,
    ) {
        if self.show_later(index, handle) {
            self.flip(list, index, handle, Some(crate::frame::current()));
        }
    }

    /// [`meanwhile`] of a slot that shows record `shown` (0: nothing) and is
    /// written with `view`, under the switch in force now.
    fn meanwhile(&self, shown: u64, view: &View) -> Meanwhile {
        let old = (shown != 0)
            .then(|| view_at(shown as u32, (shown >> 32) as u32))
            .flatten();
        let keep_old = slot_keep_old();
        meanwhile(
            shown,
            old.map(|old| kin_for(&old, view, kin(&old, view), keep_old)),
            keep_old,
            crate::resource::room_lately,
        )
    }

    /// What slot `index` shows until the texture the record at `handle` views
    /// is shown. False: it shows it, or there is none.
    fn show_later(&self, index: u32, handle: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let key = record_key(handle);
        let view = view_at(key as u32, (key >> 32) as u32);
        let (true, Some(view)) = (key != 0, view) else {
            return false;
        };
        let stale = {
            let _made = self.made.lock(index);
            let Some(shown) = self.made.get(index) else {
                return false;
            };
            if shown == key {
                return false;
            }
            // (As `mirror`.)
            let stale = self.note_buffer(index, Some(&view), true);
            let what = self.meanwhile(shown, &view);
            if let Meanwhile::Stand(_) = what {
                #[cfg(feature = "diagnostics")]
                note_before(index, shown, "neutral");
                self.quick_is(index, 0);
                self.made.set(index, 0);
                let kept = neutral_for(&view, self.at(index));
                self.put(index);
                self.clear_twin(index);
                LATE[3].fetch_add(u64::from(kept.is_some()), Relaxed);
                note_meanwhile(what, Path::Pass, kept.is_none());
                self.keep(index, kept);
            } else {
                note_meanwhile(what, Path::Pass, false);
            }
            stale
        };
        self.unmake_stale(index, stale);
        true
    }

    /// [`HostHeap::texture_slot_show_after`] of a texture whose upload `job`
    /// makes: shown when that has run.
    pub(crate) fn texture_slot_show_ahead(
        &self,
        job: &crate::texture::ahead::Job,
        index: u32,
        handle: u64,
    ) {
        if !self.show_later(index, handle) {
            return;
        }
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let late = Some(crate::frame::current());
        let asked = crate::host::now_ms();
        job.then(move || {
            let flip = Flip {
                after: 0,
                heap,
                index,
                handle,
                key,
                late,
                asked,
            };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, late: Option<u64>) {
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let asked = crate::host::now_ms();
        list.defer_host(move || {
            let after = crate::host::submissions().0;
            let flip = Flip {
                after,
                heap,
                index,
                handle,
                key,
                late,
                asked,
            };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// Makes the slots whose new view's upload has run
    /// ([`HostHeap::texture_slot_flip`]); returns how many.
    pub(crate) fn texture_slots_flip(&self) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        meanwhile_line();
        unmade_line();
        self.gone_sweep();
        let finished = crate::host::submissions().1;
        let ready: Vec<Flip> = {
            let mut flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if flips.is_empty() {
                return 0;
            }
            let own = std::ptr::from_ref(self) as usize;
            let (ready, wait): (Vec<Flip>, Vec<Flip>) = flips
                .drain(..)
                .partition(|f| f.after <= finished && f.heap == own);
            *flips = wait;
            ready
        };
        {
            let mut pending = NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.is_empty() {
                for f in &ready {
                    pending.remove(&(f.heap, f.index, f.key));
                }
            }
        }
        let mut flipped = 0;
        for f in ready {
            let _made = self.made.lock(f.index);
            let Some(shown) = self.made.get(f.index) else {
                continue;
            };
            if shown == f.key {
                continue;
            }
            // Written again since, or made null: that write is in the queue.
            // (A slot shown late is null until now.)
            let view = view_at(f.key as u32, (f.key >> 32) as u32);
            let there = shown != 0 || f.late.is_some();
            let (true, true, Some(view)) =
                (f.key != 0 && record_key(f.handle) == f.key, there, view)
            else {
                FLIPPED[1].fetch_add(1, Relaxed);
                LATE[4].fetch_add(u64::from(f.late.is_some()), Relaxed);
                continue;
            };
            // Its memory went meanwhile: the texture pass finds that.
            if f.late.is_some()
                && let View::Placed(_, resource, desc) = &view
            {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    LATE[4].fetch_add(1, Relaxed);
                    continue;
                }
            }
            if let Some(kept) = make_descriptor(&view, self.at(f.index), None, true) {
                #[cfg(feature = "diagnostics")]
                note_before(
                    f.index,
                    shown,
                    if f.late.is_some() {
                        "shown after its upload"
                    } else {
                        "flip"
                    },
                );
                self.put(f.index);
                #[cfg(feature = "diagnostics")]
                let was = shown;
                self.quick_is(f.index, 0);
                self.made.set(f.index, f.key);
                self.keep(f.index, kept);
                #[cfg(feature = "diagnostics")]
                if f.late.is_some() && was != 0 {
                    same_bytes(was, f.key);
                }
                crate::texlate::note(
                    if f.late.is_some() {
                        crate::texlate::Kind::New
                    } else {
                        crate::texlate::Kind::Sharper
                    },
                    f.asked,
                );
                if let Some(since) = f.late {
                    let frames = crate::frame::current().saturating_sub(since);
                    note_waited(frames);
                    let n = LATE[0].fetch_add(1, Relaxed) + 1;
                    let all = LATE[1].fetch_add(frames, Relaxed) + frames;
                    let most = LATE[2].fetch_max(frames, Relaxed).max(frames);
                    if n == 1 || n.is_multiple_of(5000) {
                        tracing::info!(
                            "slots shown after their texture's upload, since the start: {n}, {:.2} frames after they were asked for, the longest {most}; the neutral texture meanwhile in {}; {} not shown any more by then",
                            all as f64 / n as f64,
                            LATE[3].load(Relaxed),
                            LATE[4].load(Relaxed)
                        );
                    }
                } else {
                    flipped += 1;
                }
            }
        }
        FLIPPED[0].fetch_add(flipped as u64, Relaxed);
        flipped
    }

    /// The memory of the texture title slot `index` views is there (again):
    /// see [`HostHeap::texture_slot_gone`].
    pub(crate) fn texture_slot_here(&self, index: u32) {
        let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
        if !away.is_empty() {
            away.remove(&index);
        }
    }

    /// Makes host slot `index` null again, as it is before its view is
    /// made: a null view of the kind it held. Under its lock ([`Made`]).
    fn unmake(&self, index: u32) {
        self.quick_is(index, 0);
        let Some(key) = self.made.get(index) else {
            return;
        };
        self.made.set(index, 0);
        if key == 0 {
            return;
        }
        match view_at(key as u32, (key >> 32) as u32) {
            Some(view) => null_for(&view, self.at(index)),
            None => null_view(self.at(index)),
        }
        self.put(index);
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// The slots [`HostHeap::note_buffer`] found stale for slot `index`, with
    /// what they were made from then, become null. None of their locks is
    /// held here; one made from another record meanwhile is left as it is.
    fn unmake_stale(&self, index: u32, stale: Vec<(u32, u64)>) {
        for (slot, key) in stale {
            if slot == index || key == 0 {
                continue;
            }
            let _made = self.made.lock(slot);
            if self.made.get(slot) == Some(key) {
                self.unmake(slot);
                stale_sample(slot, key);
            }
        }
    }

    /// Whether host slot `slot` is one of the heap of views by record that a
    /// cell of a title heap still names, under `VICTORY_STALE_KEEP_NAMED`
    /// ([`stale_keep_named`]): not to be made null as stale.
    fn named(&self, slot: u32) -> bool {
        stale_keep_named() && crate::records::named_slot(self, slot)
    }

    /// Whether host slot `index` was made null as stale (or doubted out)
    /// and not made since: [`crate::records`] makes it again if the title
    /// still names it (`VICTORY_STALE_KEEP_NAMED`). Two loads.
    pub(crate) fn stale_null(&self, index: u32) -> bool {
        self.null_why
            .get(index as usize)
            .is_some_and(|why| why.load(std::sync::atomic::Ordering::Relaxed) & NULL_STALE != 0)
            && self.made.get(index) == Some(0)
    }

    /// Made slots a newer view clashed with (`VICTORY_STALE_ON_CHANGE=1`):
    /// each with the record it was made from, whether it starts where the
    /// newer view does, and its texture's memory. They stay shown, out of
    /// the upload queue, until a look finds their memory changed
    /// ([`HostHeap::texture_slots_doubted`]). One doubted already, by the
    /// same record, keeps what was known of it.
    fn doubt(&self, mut slots: Vec<(u32, u64, bool, (u64, u64))>) {
        use std::sync::atomic::Ordering::Relaxed;
        // (Those doubted already are out of the queue: a title that writes
        // the views of two textures there in turn clashes them every time.)
        slots.retain(|&(slot, ..)| !self.doubted.has(slot));
        if slots.is_empty() {
            return;
        }
        let frame = crate::frame::current();
        let heads: Vec<Option<u64>> = {
            let heads = self.heads.lock().unwrap_or_else(|e| e.into_inner());
            slots
                .iter()
                .map(|&(slot, _, _, (at, _))| {
                    heads
                        .get(&slot)
                        .filter(|&&(start, _)| start == at)
                        .map(|&(_, head)| head)
                })
                .collect()
        };
        {
            let mut doubts = self.doubts.lock().unwrap_or_else(|e| e.into_inner());
            for (&(slot, key, same_start, (at, len)), head) in slots.iter().zip(heads) {
                if doubts.get(&slot).is_some_and(|d| d.key == key) {
                    continue;
                }
                doubts.insert(slot, Doubt::new(key, at, len, head, frame));
                self.doubted.put(slot);
                ON_CHANGE[usize::from(!same_start)].fetch_add(1, Relaxed);
            }
        }
        // What is uploaded from their memory from now on may be the newer
        // texture's.
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for &(slot, ..) in &slots {
            textures.remove(slot);
        }
    }

    /// Title slot `index` was uploaded whole from the texture memory at `at`
    /// (`len` bytes): under `VICTORY_STALE_ON_CHANGE=1` the print of its first
    /// block is kept, the first time it is found filled, for a look at it
    /// once doubted ([`Doubt`]): its texture's own bytes, from before any
    /// newer texture may have been written there. Not taken again for the
    /// same start (later uploads may already read a newer texture's).
    fn note_head(&self, index: u32, at: u64, len: u64) {
        if !self.on_change || at == 0 {
            return;
        }
        if self
            .heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
            .is_some_and(|&(start, _)| start == at)
        {
            return;
        }
        if let Some(head) = head_print(at, len) {
            self.heads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(index, (at, head));
        }
    }

    /// Of `slots`, about to be made due because the runtime mapped, unmapped
    /// or wrote their memory, those doubted are taken out and looked at in
    /// the next pass instead (they are not uploaded again: that may read a
    /// newer texture's bytes).
    fn doubted_out(&self, slots: &mut Vec<u32>, frame: u64) {
        if !self.on_change || slots.is_empty() {
            return;
        }
        let mut doubts = self.doubts.lock().unwrap_or_else(|e| e.into_inner());
        if doubts.is_empty() {
            return;
        }
        slots.retain(|slot| match doubts.get_mut(slot) {
            Some(doubt) => {
                doubt.due = doubt.due.min(frame);
                ON_CHANGE[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            }
            None => true,
        });
    }

    /// Looks at the doubted slots due (`VICTORY_STALE_ON_CHANGE=1`, once a
    /// frame, at most [`DOUBT_LOOKS_MOST`]): one still made from the record
    /// it was doubted with whose memory is found changed or let go is made
    /// null, as a stale slot was at once ([`Doubt::judge`]); one made from
    /// another since is doubted no more. Returns how many it made null.
    pub(crate) fn texture_slots_doubted(&self, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.on_change || self.doubts_frame.swap(frame, Relaxed) == frame {
            return 0;
        }
        let due: Vec<(u32, Doubt)> = {
            let doubts = self.doubts.lock().unwrap_or_else(|e| e.into_inner());
            ON_CHANGE[6].store(doubts.len() as u64, Relaxed);
            doubts
                .iter()
                .filter(|(_, d)| d.due <= frame)
                .take(DOUBT_LOOKS_MOST)
                .map(|(&slot, &d)| (slot, d))
                .collect()
        };
        let mut blanked = 0;
        for (slot, mut doubt) in due {
            let was_due = doubt.due;
            let verdict = if self.made.get(slot) != Some(doubt.key) {
                None
            } else {
                let mapped =
                    crate::texture::mapped_bytes(doubt.at as *const u8, doubt.len as usize);
                let head = head_print(doubt.at, doubt.len).unwrap_or(HEAD_BLANK);
                Some(doubt.judge(head, mapped, frame))
            };
            match verdict {
                Some(v @ (Verdict::Kept | Verdict::Filled)) => {
                    ON_CHANGE[4].fetch_add(1, Relaxed);
                    let mut doubts = self.doubts.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(d) = doubts.get_mut(&slot).filter(|d| d.key == doubt.key) {
                        // (A notice that came meanwhile: looked at again in
                        // the next frame.)
                        let told = d.due != was_due;
                        *d = doubt;
                        if told {
                            d.due = d.due.min(frame + 1);
                        }
                        // Filled from blank: its copy is uploaded (the
                        // doubt took it out of the queue).
                        if v == Verdict::Filled {
                            drop(doubts);
                            STALE_SKIPS[3].fetch_add(1, Relaxed);
                            self.textures
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .changed(slot, frame, frame);
                        }
                    }
                }
                Some(why) => {
                    if self.blank_doubted(slot, doubt.key) {
                        ON_CHANGE[2 + usize::from(why == Verdict::Unmapped)].fetch_add(1, Relaxed);
                        blanked += 1;
                    }
                }
                None => {
                    let _made = self.made.lock(slot);
                    let mut doubts = self.doubts.lock().unwrap_or_else(|e| e.into_inner());
                    if doubts.get(&slot).is_some_and(|d| d.key == doubt.key) {
                        doubts.remove(&slot);
                        self.doubted.remove(slot);
                    }
                }
            }
        }
        blanked
    }

    /// Doubted slot `slot`, made from record `key`, becomes null as a stale
    /// one did at once: out of its span, out of the queue, its host copy let
    /// go. False if it was made from another record or written meanwhile.
    fn blank_doubted(&self, slot: u32, key: u64) -> bool {
        {
            let _made = self.made.lock(slot);
            {
                let mut doubts = self.doubts.lock().unwrap_or_else(|e| e.into_inner());
                if !doubts.get(&slot).is_some_and(|d| d.key == key) {
                    return false;
                }
                doubts.remove(&slot);
                self.doubted.remove(slot);
            }
            if self.made.get(slot) != Some(key) {
                return false;
            }
            // Named by a title heap since it was doubted
            // (`VICTORY_STALE_KEEP_NAMED`): doubted no more, and queued
            // again, its memory being the title's word.
            if self.named(slot) {
                STALE_SKIPS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let frame = crate::frame::current();
                self.textures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .changed(slot, frame, frame);
                return false;
            }
            self.placed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget(slot);
            self.textures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(slot);
            self.unmake(slot);
        }
        self.null_because(slot, NULL_STALE);
        stale_sample(slot, key);
        STALE[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// The null-shown census (lod-black D3): of the title slots whose last
    /// write was a texture view a pass may upload, those not read through a
    /// table lately (picked by index), and of them those whose host slot
    /// shows nothing of it now (made from no record: null, or the neutral
    /// texture while it waits), by why: made stale ([`Spans::note_shaped`]),
    /// made null as its memory went ([`HostHeap::texture_slot_gone`]),
    /// waiting in the queue for an upload, or none of these (not made).
    /// On the meter thread, every 5 s: one pass over a byte per slot.
    pub(crate) fn null_census(&self) -> [u64; 5] {
        use std::sync::atomic::Ordering::Relaxed;
        let frame = crate::frame::current();
        let mut picked = 0;
        let mut nulls: Vec<(u32, u8)> = Vec::new();
        for (index, why) in self.null_why.iter().enumerate() {
            let why = why.load(Relaxed);
            if why & NULL_TEXTURE == 0 {
                continue;
            }
            let index = index as u32;
            if self.tabled_lately(index, frame) {
                continue;
            }
            picked += 1;
            if self.made.get(index) == Some(0) {
                nulls.push((index, why));
            }
        }
        let mut counts = [picked, 0, 0, 0, 0];
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for (index, why) in nulls {
            let reason = if why & NULL_STALE != 0 {
                1
            } else if why & NULL_GONE != 0 {
                2
            } else if textures.slots.contains_key(&index) {
                3
            } else {
                4
            };
            counts[reason] += 1;
        }
        counts
    }

    /// Host slot `index` was made null for `why` ([`HostHeap::null_why`]).
    fn null_because(&self, index: u32, why: u8) {
        if let Some(w) = self.null_why.get(index as usize) {
            w.fetch_or(why, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Title slot `index` is a table's ([`HostHeap::tabled`]). `read`: a
    /// draw read it through the table and brought what it views up to
    /// date, so the slot leaves the queue of textures picked by index; the
    /// caller makes the host slot in place ([`HostHeap::mirror`]), as the
    /// pass would have, for a shader that picks it by index all the same.
    pub(crate) fn texture_slot_tabled(&self, index: u32, read: bool) {
        self.tabled_in(index, read, crate::frame::current());
    }

    /// [`HostHeap::texture_slot_tabled`] in frame `frame`.
    fn tabled_in(&self, index: u32, read: bool, frame: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(stamp) = self.tabled.get(index as usize) else {
            return;
        };
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        let old = stamp.load(Relaxed);
        if !read {
            if old & !TABLED_READ != now {
                stamp.store(now, Relaxed);
            }
            return;
        }
        // Once per slot and frame: tables are read by every draw.
        if old != now | TABLED_READ {
            stamp.store(now | TABLED_READ, Relaxed);
            if self.queued.may(index) {
                let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
                if textures.take_out(index) {
                    TABLED_WRITES[1].fetch_add(1, Relaxed);
                }
            }
        }
    }

    /// Whether title slot `index` was a table's within the last
    /// [`TABLED_FRAMES`] frames before `frame` (never, if such slots are
    /// to be queued as any other).
    fn tabled_lately(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        stamp != 0 && u64::from(now.wrapping_sub(stamp)) <= TABLED_FRAMES
    }

    /// What `tabled` holds for title slot `index`; 0: never a table's.
    fn tabled_stamp(&self, index: u32) -> u32 {
        self.tabled
            .get(index as usize)
            .map_or(0, |s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The queue's part of a write of title slot `index` in `frame`:
    /// `texture`, whether it now holds a view of a texture the title may
    /// fill; `seen` as for [`HostHeap::note_buffer`].
    fn queue_texture(&self, index: u32, texture: bool, seen: bool, frame: u64) {
        let stamp = self.tabled_stamp(index);
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        // A table's slot lately: the draw that reads it uploads its
        // texture, so its write waits for that draw.
        let lately =
            stamp != 0 && u64::from(now.wrapping_sub(stamp & !TABLED_READ)) <= TABLED_FRAMES;
        // Made now by a draw of this frame that read it through a table:
        // up to date.
        let read_now = seen && stamp == now | TABLED_READ;
        // (A slot is written by one thread at a time.)
        if !(texture && !read_now) && !self.queued.may(index) {
            return;
        }
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if texture && !read_now {
            let due = if lately && !seen {
                TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                frame + TABLED_GRACE
            } else {
                0
            };
            textures.written(index, frame, due, seen);
        } else {
            textures.remove(index);
        }
    }

    /// Title slot `index` lies in a table a draw reads or had made afresh:
    /// what it holds is the draw's to make ([`HostHeap::copied_tabled`]).
    pub(crate) fn slot_tabled(&self, index: u32) {
        self.tabled_in(index, false, crate::frame::current());
    }

    /// The title slots that hold buffer views.
    pub(crate) fn buffer_slots(&self) -> Vec<u32> {
        self.buffers.all(u64::MAX)
    }

    /// Of [`HostHeap::buffer_slots`], those of one of `PARTS` parts: every
    /// slot is in the same part each time.
    pub(crate) fn buffer_slots_of<const PARTS: u32>(&self, part: u32) -> Vec<u32> {
        self.buffers.part::<PARTS>(part)
    }

    /// The title slots whose buffer view was written, or went, since the
    /// last call.
    pub(crate) fn buffer_changes(&self) -> Vec<u32> {
        self.changed.take()
    }

    /// Records what title slot `index` now holds for shaders that pick
    /// buffers from the heap: its element stride in the table, and whether
    /// it is a buffer view at all.
    /// `seen`: the slot was not written now, a draw or a pass made its
    /// host slot from what it held.
    /// Returns the title slots whose placed texture view the write made
    /// stale ([`Spans`]), each with the record its host slot is made from:
    /// out of the queue of textures already, their host slots are the
    /// caller's to make null when it has let go of its own slot's lock
    /// ([`HostHeap::unmake_stale`]).
    fn note_buffer(&self, index: u32, view: Option<&View>, seen: bool) -> Vec<(u32, u64)> {
        self.note_buffer_with(index, view, seen, skip_addr0_spans())
    }

    /// [`HostHeap::note_buffer`], with [`skip_addr0_spans`] given.
    fn note_buffer_with(
        &self,
        index: u32,
        view: Option<&View>,
        seen: bool,
        skip_addr0: bool,
    ) -> Vec<(u32, u64)> {
        if self.sampler {
            return Vec::new();
        }
        // Measured for the texture side of the same gap (textures a shader
        // picks by a computed index are neither made, if placed, nor
        // uploaded): slots written with a placed texture view, and with a
        // view of a texture object.
        let texture = match view {
            Some(View::Placed(false, resource, _)) if resource[0] != 1 => {
                PLACED_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }
            Some(View::Shader(r, _))
                if crate::resource::buffer_bytes(*r as crate::object::This).is_none() =>
            {
                OBJECT_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }
            _ => false,
        };
        // A doubted slot written (or made from another record) is doubted
        // no more: what it holds now is the title's word.
        if self.on_change && self.doubted.remove(index) {
            self.doubts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&index);
        }
        self.queue_texture(index, texture, seen, crate::frame::current());
        if let Some(why) = self.null_why.get(index as usize) {
            let now = if texture { NULL_TEXTURE } else { 0 };
            if why.load(std::sync::atomic::Ordering::Relaxed) != now {
                why.store(now, std::sync::atomic::Ordering::Relaxed);
            }
        }
        // The memory a placed texture view describes. Not for a slot
        // tables read (thousands of writes a frame, each read by its
        // draw): no pass looks at it, and the same texture's view in a
        // slot shaders pick by index says what it says.
        let mut addr0_noted = false;
        let placed_view = match view {
            Some(View::Placed(false, resource, desc))
                if resource[0] != 1 && !self.tabled_lately(index, crate::frame::current()) =>
            {
                // (And the level the view starts at: word 4 of a texture
                // view's description, after format, dimension, mapping
                // and a pad.)
                let at = placed_address(desc);
                if at == 0 {
                    ADDR0_SPANS[usize::from(skip_addr0)]
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    addr0_noted = !skip_addr0;
                }
                // At address 0 (no memory yet), with `skip_addr0_spans`: out
                // of the spans (forgotten there below if it was in them).
                if at == 0 && skip_addr0 {
                    None
                } else {
                    let held = crate::resource::placed_bytes_from(
                        resource,
                        crate::resource::first_mip(desc),
                    );
                    Some((
                        resource,
                        at,
                        desc[4],
                        held.map_or(u64::MAX, |held| at.saturating_add(held)),
                    ))
                }
            }
            _ => None,
        };
        // (Under the slot's lock, as every write of it: whether it is in
        // `spanned` changes only here.)
        let in_spans = |index: u32| {
            let bit = 1u64 << (index % 64);
            self.spanned
                .0
                .get(index as usize / 64)
                .is_none_or(|w| w.load(std::sync::atomic::Ordering::Acquire) & bit != 0)
        };
        let mut doubted: Vec<(u32, u64, bool, (u64, u64))> = Vec::new();
        let stale = if placed_view.is_none() && !in_spans(index) {
            Vec::new()
        } else {
            use std::sync::atomic::Ordering::Relaxed;
            let mut placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            let span = placed_view.and_then(|(resource, start, first, held)| {
                Some((
                    start,
                    start.saturating_add(placed.bytes(resource)?),
                    first,
                    held,
                    shape_of(resource),
                ))
            });
            match span {
                Some((start, end, first, held, shape)) => {
                    SPANNED[0].fetch_min(start, Relaxed);
                    SPANNED[1].fetch_max(end, Relaxed);
                    self.spanned.put(index);
                    let clashed = placed
                        .note_shaped(index, start, end, !seen, shape, &|slot| self.named(slot));
                    placed.shows(index, first, held);
                    // (Under the lock of `placed`: a later write of one of
                    // them comes by here before it makes the slot.)
                    let mut stale: Vec<(u32, u64)> = clashed
                        .stale
                        .into_iter()
                        .map(|slot| (slot, self.made.get(slot).unwrap_or(0)))
                        .collect();
                    // Doubted (`VICTORY_STALE_ON_CHANGE=1`): a slot made from
                    // a placed texture's view stays shown; one that shows
                    // nothing of its own yet has no copy taken before the
                    // newer texture may have been written, and is stale as
                    // before (an upload from its memory now may read that).
                    for (slot, same_start) in clashed.doubted {
                        let key = self.made.get(slot).unwrap_or(0);
                        match (key != 0).then(|| doubt_span(key)).flatten() {
                            Some(span) => doubted.push((slot, key, same_start, span)),
                            None => {
                                placed.forget(slot);
                                STALE_KINDS[usize::from(!same_start)].fetch_add(1, Relaxed);
                                stale.push((slot, key));
                            }
                        }
                    }
                    if addr0_noted && !stale.is_empty() {
                        ADDR0_SPANS[2].fetch_add(stale.len() as u64, Relaxed);
                    }
                    stale
                }
                None => {
                    placed.forget(index);
                    self.spanned.remove(index);
                    Vec::new()
                }
            }
        };
        // Doubted only if what it shows holds title bytes (review A finding
        // 4): a slot made but whose host copy no upload has filled yet (or
        // filled from memory that read zero) would show that blank copy for
        // good, out of the queue. Such a slot stays shown and queued. (Out
        // of the lock of `placed`: this looks up the host copy.)
        if !doubted.is_empty() {
            let before = doubted.len();
            doubted.retain(|&(_, key, ..)| copy_holds_title_bytes(key));
            let left = before - doubted.len();
            if left != 0 {
                STALE_SKIPS[4].fetch_add(left as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if !doubted.is_empty() {
            self.doubt(doubted);
        }
        if !stale.is_empty() {
            STALE[0].fetch_add(stale.len() as u64, std::sync::atomic::Ordering::Relaxed);
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for &(slot, _) in &stale {
                textures.remove(slot);
                // (Made null by the caller if made; else never shown.)
                self.null_because(slot, NULL_STALE);
            }
        }
        let stride = view.and_then(view_stride);
        let kind = view.map_or(0, view_kind);
        if let Some((_, _, data)) = &self.strides
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            // SAFETY: inside the mapping; shaders read it while we write (a
            // dword, either value is one the slot had).
            unsafe {
                (*data as *mut u32)
                    .add(index as usize)
                    .write_volatile(stride.unwrap_or(0) | kind | view.map_or(0, raw_half_word))
            };
            write_view_address(*data, index, view);
        }
        let was = if stride.is_some() {
            self.buffers.put(index);
            true
        } else {
            self.buffers.remove(index)
        };
        if was {
            self.changed.put(index);
        }
        stale
    }

    /// Gives back `n` dynamic slots from `first` (an index [`dynamic`]
    /// returned).
    ///
    /// [`dynamic`]: HostHeap::dynamic
    pub(crate) fn release(&self, first: u32, n: u32) {
        let Some(at) = first.checked_sub(self.count) else {
            return;
        };
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let end = (at + n).min(self.dynamic) as usize;
        if let Some(slots) = guard.1.get_mut(at as usize..end) {
            let given = slots.iter().filter(|taken| **taken).count() as u32;
            self.free
                .fetch_add(given, std::sync::atomic::Ordering::Relaxed);
            self.too_long
                .store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
            slots.fill(false);
        }
    }

    /// Makes slot `index` read nothing: a null view, or a plain sampler.
    pub(crate) fn make_null(&self, index: u32) {
        if self.sampler {
            self.null_sampler(index);
        } else {
            null_view(self.at(index));
            self.put(index);
        }
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// Where the raw twin of slot `index` is made.
    fn twin(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        (index < self.twins.len() as u32)
            .then(|| staged(self.sampler, 1).unwrap_or_else(|| self.cpu(self.raw + index)))
    }

    /// The raw twin of slot `index` was made by this thread, or is a null view
    /// if it was not.
    fn twin_made(&self, index: u32, made: bool) {
        if !made {
            return self.clear_twin(index);
        }
        if let Some(shown) = self.twins.get(index as usize) {
            self.put_twin(index);
            shown.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The raw twin of slot `index` is a null view again.
    fn clear_twin(&self, index: u32) {
        if let Some(made) = self.twins.get(index as usize)
            && made.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            null_buffer_view(self.at(self.raw + index));
            self.put(self.raw + index);
        }
    }

    /// Slot `index` now views `resource` (or nothing of the host's).
    fn keep(&self, index: u32, resource: Option<ID3D12Resource>) {
        // Made anew: not kept at rest, not waiting (the paths that leave it
        // so mark it after this), and shown from a record if not neutral.
        self.resting.remove(index);
        let made = resource.as_ref().is_some_and(|r| !is_neutral(r));
        if self.waits.remove(index) {
            let since = self
                .waits_since
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&index);
            if made && let Some(since) = since {
                use std::sync::atomic::Ordering::Relaxed;
                UNMADE_MORE[6].fetch_add(1, Relaxed);
                UNMADE_MORE[7].fetch_max(crate::frame::current().saturating_sub(since), Relaxed);
            }
        }
        if made {
            self.unmade_over(index);
        }
        if index < self.count {
            crate::host::image_fence::published(resource.as_ref());
        }
        let Some(slot) = self.kept.get(index as usize) else {
            return;
        };
        let old = {
            use windows::core::Interface;
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            // The same again: nothing to retire.
            if slot.as_ref().map(Interface::as_raw) == resource.as_ref().map(Interface::as_raw) {
                return;
            }
            #[cfg(feature = "diagnostics")]
            if crate::gpuvm::on() {
                crate::gpuvm::publish(std::ptr::from_ref(self) as usize, index, resource.as_ref());
            }
            std::mem::replace(&mut *slot, resource)
        };
        // A running submission may still read the old resource through
        // this slot.
        if let Some(old) = old {
            crate::host::retire_resource(old);
        }
    }

    /// Slot `index` shows nothing of its record now, for `why`: counted,
    /// and noted until it is made from a record again
    /// ([`HostHeap::unmade_over`]).
    fn unmade_mark(&self, index: u32, why: Unmade) {
        use std::sync::atomic::Ordering::Relaxed;
        UNMADE_COUNTS[0][why as usize].fetch_add(1, Relaxed);
        if let (Some(w), Some(since)) = (
            self.unmade_why.get(index as usize),
            self.unmade_since.get(index as usize),
        ) {
            since.store(crate::frame::current() as u32, Relaxed);
            w.store(why as u8, Relaxed);
        }
    }

    /// Slot `index` is made from a record again: if it showed nothing of
    /// one ([`HostHeap::unmade_mark`]), counted by why, with how long.
    fn unmade_over(&self, index: u32) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(w) = self.unmade_why.get(index as usize) else {
            return;
        };
        if w.load(Relaxed) == 0 {
            return;
        }
        let why = usize::from(w.swap(0, Relaxed));
        if why == 0 || why >= UNMADE_KINDS {
            return;
        }
        let since = self
            .unmade_since
            .get(index as usize)
            .map_or(0, |s| s.load(Relaxed));
        let frames = u64::from((crate::frame::current() as u32).wrapping_sub(since));
        UNMADE_COUNTS[1][why].fetch_add(1, Relaxed);
        if frames <= REMADE_SOON {
            UNMADE_COUNTS[2][why].fetch_add(1, Relaxed);
        }
        UNMADE_COUNTS[3][why].fetch_max(frames, Relaxed);
    }

    /// The records put slot `index` to rest: no title heap cell has named it
    /// for the rest age (`hard`: for [`rest_grace`] times that). With
    /// [`rest_keep`] and not `hard`, a slot that shows a texture keeps it
    /// (out of the queue: [`HostHeap::resting`]); `hard`, it shows the
    /// neutral texture of its dimension (cyan with [`slot_debug_colors`])
    /// and lets go of its host copy. Else null (cyan), as before.
    pub(crate) fn rest(&self, index: u32, hard: bool) {
        if index >= self.count || self.sampler {
            return;
        }
        let _made = self.made.lock(index);
        let was = self.made.get(index).unwrap_or(0);
        let view = (was != 0)
            .then(|| view_at(was as u32, (was >> 32) as u32))
            .flatten()
            .filter(is_texture_view);
        let keep = rest_keep();
        if let Some(view) = &view
            && keep
        {
            if !hard {
                if self.resting.has(index) {
                    return;
                }
                self.quick_is(index, 0);
                self.textures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(index);
                self.resting.put(index);
                if let Some(since) = self.unmade_since.get(index as usize) {
                    since.store(
                        crate::frame::current() as u32,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                UNMADE_MORE[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            self.quick_is(index, 0);
            self.made.set(index, 0);
            let neutral = if slot_debug_colors() {
                unmade_for(view, self.at(index))
            } else {
                neutral_shaped(view, self.at(index), true, None)
            };
            self.put(index);
            self.clear_twin(index);
            self.keep(index, neutral);
            self.unmade_mark(index, Unmade::RestedLate);
            let _ = self.note_buffer(index, None, false);
            return;
        }
        self.resting.remove(index);
        self.quick_is(index, 0);
        self.made.set(index, 0);
        self.make_null(index);
        self.unmade_look(index, was);
        if view.is_some() {
            self.unmade_mark(index, Unmade::Rested);
        }
        let _ = self.note_buffer(index, None, false);
    }

    /// With [`slot_debug_colors`]: slot `index`, made null a moment ago,
    /// which showed record `was`, shows the cyan texture of that view's
    /// dimension if it was a texture's. Under its lock ([`Made`]).
    fn unmade_look(&self, index: u32, was: u64) {
        if was == 0 || self.sampler || !slot_debug_colors() {
            return;
        }
        let Some(view) = view_at(was as u32, (was >> 32) as u32) else {
            return;
        };
        if is_texture_view(&view)
            && let Some(cyan) = unmade_for(&view, self.at(index))
        {
            self.put(index);
            self.keep(index, Some(cyan));
        }
    }

    /// Whether slot `index` is at rest: not made and out of the queue, or
    /// kept at rest ([`rest_keep`]) unless the rest for good is `hard` due.
    pub(crate) fn rests(&self, index: u32, hard: bool) -> bool {
        (self.made.get(index).unwrap_or(0) == 0 && !self.queued.may(index))
            || (!hard && self.resting.has(index))
    }

    /// Whether slot `index`, not made from record `key`, waits for that
    /// lawfully: for a texture object's host copy, for the lists sent before
    /// a new texture to run (a Flip), or kept at rest. Else a told cell that
    /// names it has it made again (`crate::records`, review E R4).
    /// Nor is one made null on purpose: stale (a newer view of its memory;
    /// `VICTORY_STALE_KEEP_NAMED` makes named ones again itself), its memory
    /// gone, or kept shown after its view went ([`gone_keep_ms`]).
    #[cfg(test)]
    pub(crate) fn slot_deferred(&self, index: u32, key: u64) -> bool {
        self.slot_wait_why(index, key, 0, false).is_some()
    }

    /// As [`HostHeap::slot_deferred`], and why ([`TOLD_WAIT_NAMES`]). With
    /// `more` ([`told_lawful`], best1204m) also two waits a remaking cannot
    /// end, which used up the retries' budget for nothing: the record's view
    /// is gone (the title released its resource and left the record in its
    /// heap: [`HostHeap::mirror`] finds nothing to make), or it is of a
    /// texture object with no host copy yet whose slot kept its old view
    /// meanwhile (kept, it is not in `waits`, and a remaking from a told
    /// cell, not a draw, keeps it again). The second is noted again in the
    /// map of waiting slots under `handle` (the canon slot's record) if one
    /// is given, so the texture's making makes it.
    #[cfg(test)]
    pub(crate) fn slot_wait_why(
        &self,
        index: u32,
        key: u64,
        handle: u64,
        more: bool,
    ) -> Option<usize> {
        self.slot_wait(index, key, handle, more).ok()
    }

    /// As [`HostHeap::slot_wait_why`]: `Ok` with why it waits lawfully
    /// ([`TOLD_WAIT_NAMES`]), else `Err` with what kind of slot waits for
    /// nothing lawful ([`TOLD_KIND_NAMES`]; [`TOLD_KIND_OTHER`] without
    /// `more`). With [`told_queued_lawful`] (best1204n) three of those kinds
    /// wait lawfully too: a remaking from a told cell defers them by design
    /// ([`HostHeap::mirror`] makes a placed view only for a draw), so a retry
    /// could never make them, only queue them again.
    pub(crate) fn slot_wait(
        &self,
        index: u32,
        key: u64,
        handle: u64,
        more: bool,
    ) -> Result<usize, usize> {
        if self.waits.has(index) {
            return Ok(0);
        }
        if self.resting.has(index) {
            return Ok(1);
        }
        if self.null_why.get(index as usize).is_some_and(|why| {
            why.load(std::sync::atomic::Ordering::Relaxed) & (NULL_STALE | NULL_GONE) != 0
        }) {
            return Ok(2);
        }
        if self
            .gone_kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&index)
        {
            return Ok(3);
        }
        if NEW_PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(std::ptr::from_ref(self) as usize, index, key))
        {
            return Ok(4);
        }
        if !more || self.sampler {
            return Err(TOLD_KIND_OTHER);
        }
        let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
            return Ok(5);
        };
        #[cfg(windows)]
        if is_texture_view(&view)
            && let Some(texture) = view.waiting_texture()
        {
            if handle != 0 {
                super::wait_for(texture, handle);
            }
            return Ok(6);
        }
        let kind = self.told_kind(index, &view);
        if told_queued_lawful() {
            match kind {
                TOLD_KIND_QUEUED => return Ok(7),
                TOLD_KIND_PLACED_UAV => return Ok(8),
                TOLD_KIND_WAITING_UAV => {
                    // (Noted again, as the shader view's wait above: the
                    // texture's making makes the slot.)
                    #[cfg(windows)]
                    if handle != 0
                        && let Some(texture) = view.waiting_texture()
                    {
                        super::wait_for(texture, handle);
                    }
                    return Ok(9);
                }
                _ => {}
            }
        }
        let _ = handle;
        Err(kind)
    }

    /// What kind of view slot `index` is not made from, for a told cell
    /// that waits for nothing lawful ([`TOLD_KIND_NAMES`]). A told cell's
    /// remaking ([`HostHeap::mirror`] not for a draw) never makes a placed
    /// texture view (`later`): a shader view's slot is queued for the
    /// texture pass, which makes it with its upload; an unordered one's is
    /// made by a draw that reads it. A view of a texture object with no host
    /// copy waits for that copy (`super::wait_for`), whatever its kind. A
    /// buffer view whose memory the card does not reach yet is not made
    /// (`crate::records::unmade`).
    fn told_kind(&self, index: u32, view: &View) -> usize {
        match view {
            View::Placed(false, resource, _) if resource[0] != 1 => {
                if self.queued.may(index) {
                    TOLD_KIND_QUEUED
                } else {
                    TOLD_KIND_UNQUEUED
                }
            }
            View::Placed(true, resource, _) if resource[0] != 1 => TOLD_KIND_PLACED_UAV,
            #[cfg(windows)]
            _ if view.waiting_texture().is_some() => TOLD_KIND_WAITING_UAV,
            _ if view_elements(view).is_some() => TOLD_KIND_BUFFER,
            _ => TOLD_KIND_OTHER,
        }
    }

    pub(crate) fn quick_key(&self, index: u32) -> u64 {
        self.quick
            .get(index as usize)
            .map_or(0, |key| key.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(crate) fn stand_in(&self, to: u32, from: u32) -> bool {
        if to >= self.count || from >= self.count || self.sampler {
            return false;
        }
        let shown = self.made.get(from).unwrap_or(0);
        if shown == 0 || self.made.get(to).unwrap_or(0) != 0 {
            return false;
        }
        let Some(key) = self.cell_key(to) else {
            return false;
        };
        let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
        let (Some(old), Some(new)) = (view(shown), view(key)) else {
            return false;
        };
        let keep_old = slot_keep_old();
        let kin = kin_for(&old, &new, kin(&old, &new), keep_old);
        let what = meanwhile(shown, Some(kin), keep_old, crate::resource::room_lately);
        if !is_texture_view(&old) || !matches!(what, Meanwhile::Old(_)) {
            return false;
        }
        let _made = self.made.lock(to);
        if self.made.get(to).unwrap_or(0) != 0 {
            return false;
        }
        let Some(kept) = make_descriptor(&old, self.at(to), None, true) else {
            return false;
        };
        self.put(to);
        self.made.set(to, shown);
        self.keep(to, kept);
        true
    }

    fn cell_key(&self, index: u32) -> Option<u64> {
        let c = crate::records::canon();
        Some(record_key(c.handle(index))).filter(|&key| key != 0)
    }

    /// What slot `index` views.
    pub(crate) fn kept_in(&self, index: u32) -> Option<ID3D12Resource> {
        self.kept
            .get(index as usize)?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn camera_depth_at(
        &self,
        index: u32,
        resource: &ID3D12Resource,
        format: DXGI_FORMAT,
    ) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        };
        unsafe {
            host()
                .unwrap()
                .device
                .CreateShaderResourceView(resource, Some(&desc), self.at(index));
        }
        self.put(index);
        self.clear_twin(index);
        self.keep(index, Some(resource.clone()));
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view of `len` bytes
    /// of `buffer` from byte `offset` (a multiple of 16): a root SRV with a
    /// size, whose reads past it return zeros instead of reaching whatever
    /// the host placed after the buffer.
    pub(crate) fn raw_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        let Some(host) = host() else { return };
        let elements = (len / 4).clamp(1, u64::from(u32::MAX)) as u32;
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: offset / 4,
                    NumElements: elements,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: a slot of our heap and a live buffer covering the range.
        unsafe {
            host.device
                .CreateShaderResourceView(buffer, Some(&desc), self.at(index))
        };
        self.put(index);
        // (Bound by its handle, not read by index.)
        self.clear_twin(index);
        self.keep(index, Some(buffer.clone()));
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view that reads
    /// zeros.
    pub(crate) fn null_raw_at(&self, index: u32) {
        null_buffer_view(self.at(index));
        self.put(index);
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// `len` bytes of `buffer` from byte `offset` (a multiple of 16): a
    /// root UAV with a size, whose accesses past it do nothing instead of
    /// reaching whatever the host placed after the buffer.
    pub(crate) fn raw_uav_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        let Some(host) = host() else { return };
        let elements = (len / 4).clamp(1, u64::from(u32::MAX)) as u32;
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: offset / 4,
                    NumElements: elements,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        // SAFETY: a slot of our heap and a live buffer covering the range.
        unsafe {
            host.device.CreateUnorderedAccessView(
                buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.keep(index, Some(buffer.clone()));
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// nothing: reads give zeros, writes are dropped.
    pub(crate) fn null_raw_uav_at(&self, index: u32) {
        let Some(host) = host() else { return };
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    NumElements: 1,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        // SAFETY: a slot of our heap; a null resource is allowed with a desc.
        unsafe {
            host.device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// The shader-visible handle of slot `index`.
    pub(crate) fn gpu_handle(&self, index: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: a live shader-visible heap.
        let start = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart().ptr };
        D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: start + u64::from(index) * u64::from(self.step),
        }
    }

    /// Where a descriptor for slot `index` is made, then [`HostHeap::put`]:
    /// a slot of this thread's in a heap the card does not see
    /// ([`staged`]), or the slot itself.
    fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
    }

    /// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
    /// `index`.
    fn put(&self, index: u32) {
        self.copy_to(index, 0);
    }

    /// The raw twin this thread made last goes to that of slot `index`.
    fn put_twin(&self, index: u32) {
        if self.twin(index).is_some() {
            self.copy_to(self.raw + index, 1);
        }
    }

    fn copy_to(&self, to: u32, which: u32) {
        #[cfg(feature = "diagnostics")]
        if let Some(written) = self.written.get(to as usize) {
            written.store(
                crate::host::coarse_ms() as u32,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let (Some(from), Some(host)) = (staged(self.sampler, which), host()) else {
            return; // made in place
        };
        let kind = if self.sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        // SAFETY: a slot of our heap, and one of this thread's heap slots.
        unsafe {
            host.device
                .CopyDescriptorsSimple(1, self.cpu(to), from, kind)
        };
    }

    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.cpu + index as usize * self.step as usize,
        }
    }

    /// Whether a draw read title slot `index` through a table within the
    /// last few frames before `frame` ([`HostHeap::tabled`]): what it holds
    /// is such a draw's to make.
    pub(crate) fn copied_tabled(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        stamp != 0 && now.wrapping_sub(stamp) & !TABLED_READ <= COPIED_FRAMES
    }

    /// Makes host slot `index` from the record the title has at `handle`
    /// if it changed since, and returns the view recorded there. Buffer
    /// views are made only for draws (`for_draw`), which also copy their
    /// data: a host copy of a buffer is made on first use.
    pub(crate) fn mirror(&self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
        if index >= self.count {
            // Diagnostic (NVIDIA heap cap): the highest title slot past the
            // host heap seen so far.
            static HIGHEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if HIGHEST.fetch_max(index, std::sync::atomic::Ordering::Relaxed) < index {
                tracing::warn!(
                    index,
                    count = self.count,
                    for_draw,
                    "title slot past the host heap"
                );
            }
            return None;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        // Generations start at 1, so a made slot's key is never 0.
        let key = u64::from(generation) << 32 | u64::from(i);
        // Made from this record, and nothing has changed it: most of the
        // asks, from five recording threads, behind one lock while another
        // held it to make a descriptor (15 % of a recording thread's time in
        // the opening, profile cpu-1).
        if tag == VIEW_TAG
            && self
                .quick
                .get(index as usize)
                .is_some_and(|k| k.load(std::sync::atomic::Ordering::Acquire) == key)
            && let Some(view) = view_at(i, generation)
        {
            return Some(view);
        }
        let held = self.made.lock(index);
        let shown = self.made.get(index).unwrap_or(0);
        let view = (tag == VIEW_TAG).then(|| view_at(i, generation)).flatten();
        let Some(view) = view else {
            // Not a view of ours (never written, or of a resource the
            // title released): nothing to read.
            if shown != 0 {
                let texture = !self.sampler && self.kept_in(index).is_some_and(|r| !is_neutral(&r));
                let released = tag == VIEW_TAG;
                // The title let the texture go: with `gone_keep_ms` the slot
                // goes on showing it for a while (a record copy the GPU still
                // reads sees it, not zeros), out of the queue, still in the
                // spans (a newer view of its memory makes it stale).
                if texture && released && gone_keep_ms() != 0 {
                    let mut kept = self.gone_kept.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.get(&index).is_none_or(|&(key, _)| key != shown) {
                        kept.insert(index, (shown, crate::host::now_ms()));
                        drop(kept);
                        self.quick_is(index, 0);
                        self.textures
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(index);
                        UNMADE_MORE[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    return None;
                }
                self.quick_is(index, 0);
                self.made.set(index, 0);
                self.make_null(index);
                self.unmade_look(index, shown);
                if texture {
                    self.unmade_mark(
                        index,
                        if released {
                            Unmade::Released
                        } else {
                            Unmade::Freed
                        },
                    );
                }
                let _ = self.note_buffer(index, None, false);
            } else if for_draw {
                // Left for later and stale since: out of the sets and the stride table.
                let _ = self.note_buffer(index, None, false);
            }
            return None;
        };
        if shown != key {
            // Views of other textures in the memory this one describes
            // are stale: their host slots read nothing from here on, and
            // let go of the host copies they held.
            // (When this slot's lock is let go: a lock at a time.)
            let stale = self.note_buffer(index, Some(&view), for_draw);
            // A view of a texture object that has no host copy yet waits
            // for it, as buffer views wait for a draw: the slot is made
            // when the texture is first used (`super::make_waiting`), or
            // here when a draw reads the slot through a table.
            let waiting = if for_draw {
                None
            } else {
                view.waiting_texture()
            };
            if let Some(texture) = waiting {
                super::wait_for(texture, handle);
            }
            let later = !for_draw && (view.is_buffer() || waiting.is_some());
            // Another view of the placed texture the slot shows already (a
            // title that streams a texture in writes its view again with
            // more mips each time some arrive): the slot goes on showing
            // the old view until a draw or the texture pass makes the new
            // one and uploads what it shows. Made null here, the texture
            // read as nothing for as long as it waited in the queue, every
            // time it got sharper.
            if later && let Some(old) = view_at(shown as u32, (shown >> 32) as u32) {
                let kin = kin(&old, &view);
                if kin == Kin::Same {
                    KEPT_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                // And of another texture that can stand for it: black, then
                // grey for a frame or two is what popped.
                if is_texture_view(&old) {
                    let keep_old = slot_keep_old();
                    let what = meanwhile(
                        shown,
                        Some(kin_for(&old, &view, kin, keep_old)),
                        keep_old,
                        crate::resource::room_lately,
                    );
                    let kept = matches!(what, Meanwhile::Old(_));
                    rewritten(kin, kept);
                    if kept {
                        note_meanwhile(what, Path::Waiting, false);
                        drop(held);
                        self.unmake_stale(index, stale);
                        return Some(view);
                    }
                }
            }
            // A texture made while lists sent before it may still run: those
            // read this slot by index, and must not find it.
            // The slot shows what it showed (or the neutral texture), and the
            // new view when they have all run.
            if !later
                && !self.sampler
                && is_texture_view(&view)
                && let Some(after) = begun_before(&view)
            {
                // Asked again (each draw that reads the slot, each pass)
                // while it waits: nothing more to do.
                let own = (std::ptr::from_ref(self) as usize, index, key);
                if !NEW_PENDING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(own)
                {
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                let what = self.meanwhile(shown, &view);
                if let Meanwhile::Stand(_) = what {
                    #[cfg(feature = "diagnostics")]
                    note_before(index, shown, "neutral, new texture");
                    self.quick_is(index, 0);
                    self.made.set(index, 0);
                    let kept = neutral_for(&view, self.at(index));
                    self.put(index);
                    self.clear_twin(index);
                    note_meanwhile(what, Path::Draw, kept.is_none());
                    self.keep(index, kept);
                } else {
                    note_meanwhile(what, Path::Draw, false);
                }
                let late = Some(crate::frame::current());
                let flip = Flip {
                    after,
                    heap: std::ptr::from_ref(self) as usize,
                    index,
                    handle,
                    key,
                    late,
                    asked: crate::host::now_ms(),
                };
                FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
                NEW_LATER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                drop(held);
                self.unmake_stale(index, stale);
                return Some(view);
            }
            #[cfg(feature = "diagnostics")]
            if !self.sampler && is_texture_view(&view) {
                note_before(index, shown, if later { "null, waits" } else { "at once" });
            }
            self.quick_is(index, 0);
            self.made.set(index, if later { 0 } else { key });
            // A shader view of a texture object with no host copy yet: until
            // it has one, null (zeros: black), or with `slot_keep_old` the
            // neutral texture of its dimension, as a slot whose upload waits.
            let waits = later && waiting.is_some() && !self.sampler && is_texture_view(&view);
            let waited_since = (waits && self.waits.has(index))
                .then(|| {
                    self.waits_since
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&index)
                        .copied()
                })
                .flatten();
            let kept = if later {
                if waits {
                    let what = self.meanwhile(shown, &view);
                    let neutral = if slot_debug_colors() {
                        unmade_for(&view, self.at(index))
                    } else if slot_keep_old() != 0 {
                        neutral_for(&view, self.at(index))
                    } else {
                        None
                    };
                    note_meanwhile(what, Path::Waiting, neutral.is_none());
                    neutral.map(Some)
                } else {
                    None
                }
            } else {
                make_descriptor(&view, self.at(index), self.twin(index), true)
            };
            if kept.is_none() && !self.sampler {
                null_for(&view, self.at(index));
            }
            if kept.is_some() || !self.sampler {
                self.put(index);
            }
            let unmade = !later
                && kept.is_none()
                && view_elements(&view).is_some()
                && crate::records::unmade(&view);
            if unmade {
                self.made.set(index, 0);
            }
            self.twin_made(index, kept.is_some() && twinned(&view));
            let neutral = kept
                .as_ref()
                .is_some_and(|k| k.as_ref().is_some_and(is_neutral));
            self.keep(index, kept.flatten());
            if waits && let Some(texture) = waiting {
                // Waits for the texture object's host copy
                // (`super::make_waiting`), shown as nothing of it meanwhile.
                let fills = crate::resource::title_fills(texture as crate::object::This);
                self.waits.put(index);
                self.waits_since
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(index, waited_since.unwrap_or_else(crate::frame::current));
                if waited_since.is_none() {
                    self.unmade_mark(
                        index,
                        if fills {
                            Unmade::Waiting
                        } else {
                            Unmade::WaitingOwn
                        },
                    );
                }
                if fills && waiting_first() != 0 {
                    self.waits_first
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(index);
                }
            } else if !later && neutral && placed_at_zero(&view) {
                self.unmade_mark(index, Unmade::Address0);
            }
            self.quick_is(index, if later || unmade { 0 } else { key });
            drop(held);
            self.unmake_stale(index, stale);
        } else {
            // Kept at rest (`rest_keep`) and named again: back in the queue
            // of textures picked by index, as when it was written.
            if self.resting.remove(index) {
                use std::sync::atomic::Ordering::Relaxed;
                UNMADE_MORE[1].fetch_add(1, Relaxed);
                let since = self
                    .unmade_since
                    .get(index as usize)
                    .map_or(0, |s| s.load(Relaxed));
                if u64::from((crate::frame::current() as u32).wrapping_sub(since)) <= REMADE_SOON {
                    UNMADE_MORE[10].fetch_add(1, Relaxed);
                }
                let stale = self.note_buffer(index, Some(&view), true);
                self.quick_is(index, key);
                drop(held);
                self.unmake_stale(index, stale);
                return Some(view);
            }
            self.quick_is(index, key);
        }
        Some(view)
    }

    /// The slots whose record's view went that [`gone_keep_ms`] kept shown
    /// past their time are made null, as without it. On the texture pass.
    fn gone_sweep(&self) {
        let most = gone_keep_ms();
        let now = crate::host::now_ms();
        let due: Vec<(u32, u64)> = {
            let mut kept = self.gone_kept.lock().unwrap_or_else(|e| e.into_inner());
            if kept.is_empty() {
                return;
            }
            let due: Vec<(u32, u64)> = kept
                .iter()
                .filter(|&(_, &(_, since))| most == 0 || now.saturating_sub(since) >= most)
                .map(|(&index, &(key, _))| (index, key))
                .collect();
            for (index, _) in &due {
                kept.remove(index);
            }
            due
        };
        for (index, key) in due {
            let _made = self.made.lock(index);
            if self.made.get(index) != Some(key) {
                continue;
            }
            self.quick_is(index, 0);
            self.made.set(index, 0);
            self.make_null(index);
            self.unmade_look(index, key);
            self.unmade_mark(index, Unmade::Released);
            let _ = self.note_buffer(index, None, false);
            UNMADE_MORE[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Slot `index` is made from record `key` and stays so (0: not). Under
    /// the lock of `made`.
    fn quick_is(&self, index: u32, key: u64) {
        if let Some(quick) = self.quick.get(index as usize) {
            quick.store(key, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether host slot `index` shows `buffer`; `None` if it shows no
    /// resource (diagnostics: a buffer view's slot must show the host copy
    /// that is brought up to date for it).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn shows(&self, index: u32, buffer: &ID3D12Resource) -> Option<bool> {
        let shown = self.kept_in(index)?;
        Some(windows::core::Interface::as_raw(&shown) == windows::core::Interface::as_raw(buffer))
    }

    /// What the queue of textures picked by index knows of title slot
    /// `index` at `frame`, in a few words (diagnostics).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn texture_slot_state(&self, index: u32, frame: u64) -> String {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        match textures.slots.get(&index) {
            None => "not queued".into(),
            Some(w) => format!(
                "queued due={} written@{} looks={} part_mapped={} recheck={}",
                if w.due <= frame {
                    "now".to_string()
                } else {
                    format!("@{}", w.due)
                },
                w.written,
                w.looks,
                w.mapped,
                w.checked.2 != 0
            ),
        }
    }

    /// The view host slot `index` was made from, in a few words, with the
    /// title and host addresses of a buffer view (diagnostics). "null" for
    /// a slot never made or left null.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn describe_slot(&self, index: u32) -> Option<String> {
        let key = self.made.get(index)?;
        if key == 0 {
            return Some("null".into());
        }
        let view = view_at(key as u32, (key >> 32) as u32)?;
        let mut text: String = format!("{view:?}").chars().take(120).collect();
        if let Some((address, len)) = buffer_range(&view) {
            let host = crate::shadow::find(address, len.max(1)).map(|s| s.gpu(address));
            text.push_str(&format!(" title {address:#x}+{len:#x} host {host:#x?}"));
        }
        Some(text)
    }
}

/// Slots of this thread's own in heaps the card does not see, two of views
/// and two of samplers (`which` 0 or 1): descriptors are made there and
/// copied whole into the heaps it does see. Made in place they are seen half
/// written: an RX 7900 XTX saw a texture of no size in 4 % of its reads of
/// slots whose views a thread made over and over (the driver clears the
/// descriptor and fills it step by step), and none in 8,500 million with the
/// same descriptors copied, three times as fast
/// (`indirect::tests::descriptors_written_under_readers`). Title threads and
/// our passes rewrite slots while submissions run whose shaders pick them;
/// three device losses of 2026-11-25 (play-1125-0203, n02, n03) were reads of
/// memory no view names.
fn staged(sampler: bool, which: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    /// Threads at a time that have slots; more make views in place.
    const THREADS: u32 = 4096;
    struct Stage {
        starts: [usize; 2],
        steps: [usize; 2],
        _heaps: [ID3D12DescriptorHeap; 2],
    }
    // SAFETY: descriptor heaps are free-threaded; each thread has slots of
    // its own.
    unsafe impl Send for Stage {}
    // SAFETY: as above.
    unsafe impl Sync for Stage {}
    static STAGE: std::sync::OnceLock<Option<Stage>> = std::sync::OnceLock::new();
    /// Places given back, and how many were ever given out.
    static PLACES: Mutex<(Vec<u32>, u32)> = Mutex::new((Vec::new(), 0));
    struct Place(Option<u32>);
    impl Drop for Place {
        fn drop(&mut self) {
            if let Some(place) = self.0 {
                PLACES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .0
                    .push(place);
            }
        }
    }
    thread_local! {
        static PLACE: Place = {
            let mut places = PLACES.lock().unwrap_or_else(|e| e.into_inner());
            Place(places.0.pop().or_else(|| {
                (places.1 < THREADS).then(|| {
                    places.1 += 1;
                    places.1 - 1
                })
            }))
        };
    }
    let stage = STAGE
        .get_or_init(|| {
            let host = host()?;
            let make = |kind: D3D12_DESCRIPTOR_HEAP_TYPE| -> Option<ID3D12DescriptorHeap> {
                // SAFETY: plain heap creation.
                unsafe {
                    host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: 2 * THREADS,
                        ..Default::default()
                    })
                }
                .inspect_err(|e| tracing::warn!(error = %e, "no heap to make views in: they are made in place"))
                .ok()
            };
            let kinds = [D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER];
            let heaps = [make(kinds[0])?, make(kinds[1])?];
            // SAFETY: live heaps, plain queries.
            let (starts, steps) = unsafe {
                (
                    [0, 1].map(|i: usize| heaps[i].GetCPUDescriptorHandleForHeapStart().ptr),
                    kinds.map(|kind| host.device.GetDescriptorHandleIncrementSize(kind) as usize),
                )
            };
            Some(Stage { starts, steps, _heaps: heaps })
        })
        .as_ref()?;
    // (A thread that is ending has none any more.)
    let place = PLACE.try_with(|p| p.0).ok().flatten()?;
    let kind = usize::from(sampler);
    Some(D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: stage.starts[kind] + (2 * place + which) as usize * stage.steps[kind],
    })
}

/// Logs `what` the first time it happens.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A view description from its words, with the format as the host has it.
fn srv_desc(words: &[u32; 10]) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
            .read_unaligned()
    }
}

pub(crate) fn half_format(format: u32) -> Option<u32> {
    match format {
        10 | 14 => Some(12),
        34 | 38 => Some(36),
        54 | 59 => Some(57),
        _ => None,
    }
}

fn uav_desc(words: &[u32; 10]) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
            .read_unaligned()
    }
}

/// A buffer view of title memory at `address` on its host copy: the first
/// element moves by the copy's offset.
/// Bytes per element of a buffer view.
fn element_size(desc: &D3D12_SHADER_RESOURCE_VIEW_DESC) -> u64 {
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    }
}

/// The title memory a buffer shader or unordered access view reads: its
/// address and length.
pub(crate) fn buffer_range(view: &View) -> Option<(u64, u64)> {
    let (base, words): (u64, &[u32; 10]) = match view {
        View::Shader(r, Some(desc)) => (
            crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64,
            desc,
        ),
        View::Placed(false, resource, desc) if resource[0] == 1 => (
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            desc[..10].try_into().ok()?,
        ),
        View::Unordered(r, _, Some(desc)) => {
            let base = crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64;
            return unordered_range(base, desc);
        }
        View::Placed(true, resource, desc) if resource[0] == 1 => {
            let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            return unordered_range(base, desc[..10].try_into().ok()?);
        }
        _ => return None,
    };
    let desc = srv_desc(words);
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
    ))
}

/// The address a shader finds in a descriptor of title memory: where a
/// buffer view starts, or the ray-tracing structure of a structure's view
/// (no resource: the view's description holds the address, and the shader
/// walks the structure from there itself).
pub(crate) fn view_address(view: &View) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    match view {
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => {
            Some(u64::from(desc[4]) | u64::from(desc[5]) << 32)
        }
        _ => buffer_range(view).map(|range| range.0),
    }
}

/// Enters the title address of `view` (0 for none, or a view that is no
/// buffer's or structure's) at title slot `index` of the view addresses
/// after the strides in the mapping at `data`
/// (`victory_shader::emit::VIEW_ADDRESSES`): shaders that pick a view at a
/// computed index and read its address as a pointer read it there.
fn write_view_address(data: usize, index: u32, view: Option<&View>) {
    use victory_shader::emit::{SLOT_STRIDES_COUNT, VIEW_ADDRESSES};
    if index >= SLOT_STRIDES_COUNT {
        return;
    }
    let address = view.and_then(view_address).unwrap_or(0);
    crate::um::cpu_pointer(address, 1, "descriptor shader pointer");
    let at = (data + VIEW_ADDRESSES as usize) as *mut u32;
    // SAFETY: inside the mapping (`SLOT_STRIDES_BYTES`); shaders read it
    // while we write (each dword is one the slot had or has).
    unsafe {
        at.add(2 * index as usize).write_volatile(address as u32);
        at.add(2 * index as usize + 1)
            .write_volatile((address >> 32) as u32);
    }
}

/// The title memory the host slot of buffer view `view` is made on
/// (address, bytes): the whole buffer the view is of, which is what
/// [`make`] finds the host copy by. [`buffer_range`] is the part of it the
/// view reads.
pub(crate) fn buffer_extent(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Shader(r, Some(_)) | View::Unordered(r, _, Some(_)) => {
            let (data, len) = crate::resource::buffer_bytes(*r as crate::object::This)?;
            Some((data as u64, len))
        }
        View::Placed(_, resource, desc) if resource[0] == 1 => Some((
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            u64::from(resource[4]) | u64::from(resource[5]) << 32,
        )),
        _ => None,
    }
}

/// The host copy buffer view `view` reads, and the title range (address,
/// bytes) it reads there; `None` for other views and empty ranges.
///
/// The copy is the one the view's slot shows: [`make`] finds it by the
/// whole buffer the view is of ([`buffer_extent`]). Looked up by the range
/// the view reads, as it was, the copy is another one wherever the two
/// lookups differ: for memory outside buffer objects, a view of a part of a
/// buffer that crosses a window line (the buffer's window is two cells, the
/// part's one), and for buffer objects, a part that also lies in a smaller
/// buffer object. The slot then showed a copy nothing brought up to date,
/// and what shaders wrote through it was looked for in the other copy.
pub(crate) fn buffer_copy(
    view: &View,
) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    let (address, len) = buffer_range(view)?;
    if len == 0 {
        return None;
    }
    if let Some((base, width)) = buffer_extent(view)
        // (The console is lax: a view may begin past its buffer's end.)
        && address >= base
        && address - base < width.max(1)
        && let Some(shadow) = crate::shadow::find(base, width)
    {
        return Some((
            view_home(shadow, address, view_elements(view)?),
            address,
            len,
        ));
    }
    let shadow = crate::shadow::find(address, len)?;
    Some((
        view_home(shadow, address, view_elements(view)?),
        address,
        len,
    ))
}

/// [`buffer_range`] of an unordered access view of memory at `base`.
fn unordered_range(base: u64, words: &[u32; 10]) -> Option<(u64, u64)> {
    let desc = uav_desc(words);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32)?.0
    };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
    ))
}

/// The host resource a slot made by [`make`] views, if any.
type Kept = Option<ID3D12Resource>;

/// A structured buffer view (`first`, `count` elements of `stride` bytes,
/// `offset` bytes into its host copy) as a raw view of the same bytes:
/// its first dword and its dwords. Translated shaders read untyped buffers
/// as raw bytes at `element * stride + offset` (the stride from the
/// used-resource entry, or from the table by heap slot for a buffer picked
/// by index), and a raw read through a structured view gives zeros on
/// NVIDIA (reported upstream with PR #193; structured reads through raw
/// views were right there). So the host's view is raw whenever it can be:
/// the bytes must start on 16 (the host's raw view alignment) and be whole
/// dwords. A view that cannot stays structured.
fn raw_window(offset: u64, first: u64, count: u32, stride: u32) -> Option<(u64, u32)> {
    if stride == 0 {
        return None;
    }
    let start = first.checked_mul(u64::from(stride))?.checked_add(offset)?;
    let bytes = u64::from(count) * u64::from(stride);
    (start % RAW_ALIGN == 0 && bytes % 4 == 0)
        .then(|| {
            u32::try_from(bytes / 4)
                .ok()
                .map(|dwords| (start / 4, dwords))
        })
        .flatten()
}

/// Whether the host accepts a buffer view with these fields of a buffer of
/// `width` bytes. It removes the device for one it does not (view creation
/// returns nothing), and the console is laxer: the title's heap holds
/// views past their memory's end, of no elements, of typeless formats
/// without the raw flag, with strides the host has no structured buffers
/// for. Since every buffer view of the heap is made for shaders that pick
/// them by index, one such view ended the run (2026-11-24, run 10).
fn buffer_view_ok(
    format: DXGI_FORMAT,
    first: u64,
    count: u32,
    stride: u32,
    raw: bool,
    width: u64,
) -> bool {
    use crate::resource::family;
    let f = format.0 as u32;
    let element = if raw {
        // raw: R32 typeless, counted in dwords, starting on 16 bytes
        if format != DXGI_FORMAT_R32_TYPELESS
            || stride != 0
            || !(first * 4).is_multiple_of(RAW_ALIGN)
        {
            return false;
        }
        4
    } else if stride > 0 {
        // structured: no format, a stride the host takes
        if format != DXGI_FORMAT_UNKNOWN || stride > 2048 || !stride.is_multiple_of(4) {
            return false;
        }
        u64::from(stride)
    } else {
        // typed: a format with a size that is not typeless
        let typeless = family(f) == f && family(f + 1) == f;
        match crate::resource::element(f) {
            Some((bytes, 1)) if f != 0 && !typeless && bytes > 0 => bytes,
            _ => return false,
        }
    };
    count > 0
        && first
            .checked_add(u64::from(count))
            .and_then(|end| end.checked_mul(element))
            .is_some_and(|end| end <= width)
}

/// Raw twins made since the last frame line, and those of them that
/// do not begin on 16 bytes, as a raw view must ([`move_raw`]), and those of
/// these that could not be moved there (null).
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Moves the raw view at `at`, a slot of our heaps the card does not see,
/// which shows `bytes` from `start` on (GPU address), `by` bytes on: for a
/// twin whose view begins between two multiples of 16, where the host makes
/// no raw view. An AMD descriptor of a raw buffer is its address (48 bits),
/// its bytes and flags; only one that says just that is changed, and only
/// where what the handle points at is the descriptor. False: not moved.
pub(crate) fn move_raw(at: D3D12_CPU_DESCRIPTOR_HANDLE, start: u64, bytes: u32, by: u32) -> bool {
    // (Off dwords too, as the typed view it stands for begins there: a view
    // of 16 bit values at an odd one.)
    if by >= bytes {
        return false;
    }
    let mut words = [0u8; 16];
    if !crate::host::read_into(at.ptr as *const u8, &mut words) {
        return false;
    }
    let word = |i: usize| {
        u32::from_le_bytes([
            words[4 * i],
            words[4 * i + 1],
            words[4 * i + 2],
            words[4 * i + 3],
        ])
    };
    let address = u64::from(word(0)) | u64::from(word(1)) << 32;
    if address != start || word(2) != bytes || start >> 48 != 0 {
        return false;
    }
    let moved = start + u64::from(by);
    // SAFETY: this thread's own slot (it has slots of its own: the caller
    // asks only for those), read just now.
    unsafe {
        let words = at.ptr as *mut u32;
        words.write(moved as u32);
        words.add(1).write((moved >> 32) as u32);
        words.add(2).write(bytes - by);
    }
    true
}

/// The bytes a buffer view the host takes ([`buffer_view_ok`]) shows as a raw
/// view (first dword, dwords, and the bytes past that dword it begins: a raw
/// view begins on 16 bytes); of a buffer of `width` bytes.
fn twin_window(
    format: DXGI_FORMAT,
    first: u64,
    count: u32,
    stride: u32,
    raw: bool,
    width: u64,
) -> Option<(u64, u32, u32)> {
    use std::sync::atomic::Ordering::Relaxed;
    TWINS[0].fetch_add(1, Relaxed);
    let element = if raw {
        4
    } else if stride > 0 {
        u64::from(stride)
    } else {
        crate::resource::element(format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let (start, end) = (
        first * element,
        ((first + u64::from(count)) * element).next_multiple_of(4),
    );
    let end = end.min(width & !3);
    let from = start & !(RAW_ALIGN - 1);
    if end <= start {
        return None;
    }
    let dwords = u32::try_from((end - from) / 4).ok()?;
    if from != start {
        TWINS[1].fetch_add(1, Relaxed);
    }
    Some((from / 4, dwords, (start - from) as u32))
}

fn mirrored_srv(
    address: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    // SAFETY: a buffer view's union member.
    let own = unsafe { desc.Anonymous.Buffer };
    if own.StructureByteStride != 0 || own.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        return None;
    }
    let element = crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes);
    if element == 0 || own.NumElements == 0 {
        return None;
    }
    let start = address + own.FirstElement * element;
    if crate::um::cpu_ask(start, u64::from(own.NumElements) * element, "typed SRV") {
        return None;
    }
    let (buffer, offset) = crate::um::mirror_at(start, u64::from(own.NumElements) * element)?;
    if !offset.is_multiple_of(element) {
        return None;
    }
    // SAFETY: a live buffer.
    let width = unsafe { buffer.GetDesc() }.Width;
    if !buffer_view_ok(
        desc.Format,
        offset / element,
        own.NumElements,
        0,
        false,
        width,
    ) {
        return None;
    }
    desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
        FirstElement: offset / element,
        NumElements: own.NumElements,
        StructureByteStride: 0,
        Flags: D3D12_BUFFER_SRV_FLAG_NONE,
    };
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    let host = host()?;
    // SAFETY: a live buffer and slots of our heap.
    unsafe {
        host.device
            .CreateShaderResourceView(&buffer, Some(&desc), at);
        if let Some(twin) = twin {
            if let Some(format) = half_format(desc.Format.0 as u32) {
                desc.Format = DXGI_FORMAT(format as i32);
            }
            host.device
                .CreateShaderResourceView(&buffer, Some(&desc), twin);
        }
    }
    Some(Some(buffer))
}

fn mirrored_uav(
    address: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    // SAFETY: a buffer view's union member.
    let own = unsafe { desc.Anonymous.Buffer };
    if own.StructureByteStride != 0 || own.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        return None;
    }
    let element = crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes);
    if element == 0 || own.NumElements == 0 {
        return None;
    }
    let start = address + own.FirstElement * element;
    if crate::um::cpu_ask(start, u64::from(own.NumElements) * element, "typed UAV") {
        return None;
    }
    let (buffer, offset) = crate::um::mirror_at(start, u64::from(own.NumElements) * element)?;
    if !offset.is_multiple_of(element) {
        return None;
    }
    // SAFETY: a live buffer.
    let made = unsafe { buffer.GetDesc() };
    if made.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0
        || !buffer_view_ok(
            desc.Format,
            offset / element,
            own.NumElements,
            0,
            false,
            made.Width,
        )
    {
        return None;
    }
    desc.Anonymous.Buffer = D3D12_BUFFER_UAV {
        FirstElement: offset / element,
        NumElements: own.NumElements,
        StructureByteStride: 0,
        CounterOffsetInBytes: 0,
        Flags: D3D12_BUFFER_UAV_FLAG_NONE,
    };
    let host = host()?;
    // SAFETY: a live buffer and slots of our heap.
    unsafe {
        host.device
            .CreateUnorderedAccessView(&buffer, None::<&ID3D12Resource>, Some(&desc), at);
        if let Some(twin) = twin {
            if let Some(format) = half_format(desc.Format.0 as u32) {
                desc.Format = DXGI_FORMAT(format as i32);
            }
            host.device.CreateUnorderedAccessView(
                &buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                twin,
            );
        }
    }
    Some(Some(buffer))
}

fn buffer_srv(
    address: u64,
    len: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    if let Some(kept) = mirrored_srv(address, desc, at, twin) {
        return Some(kept);
    }
    let mut shadow = crate::shadow::find(address, len)?;
    let mut offset = shadow.offset(address);
    let unit = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let kind = (
        own.StructureByteStride,
        own.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0,
        desc.Format.0 as u32,
    );
    let home = view_home(shadow.clone(), start, kind);
    if !std::sync::Arc::ptr_eq(&home, &shadow) {
        // Its own bytes: it begins where they do.
        offset = if home.in_place() {
            home.offset(start)
        } else {
            0
        };
        shadow = home;
        own.FirstElement = 0;
    }
    // A structured view as a raw view of the same bytes (see `raw_window`).
    // SAFETY: a buffer view's union member.
    let structured = unsafe { desc.Anonymous.Buffer };
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| {
            raw_window(
                offset,
                structured.FirstElement,
                structured.NumElements,
                structured.StructureByteStride,
            )
        })
        .flatten();
    if let Some((first, count)) = window {
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
        desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
            FirstElement: first,
            NumElements: count,
            StructureByteStride: 0,
            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
        };
    }
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    if window.is_none() {
        if element == 0 || offset % element != 0 {
            once!(
                offset,
                element,
                "buffer view not on an element of its host copy"
            );
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    let (first, count, stride) = (
        buffer.FirstElement,
        buffer.NumElements,
        buffer.StructureByteStride,
    );
    let raw = buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0;
    let width = shadow.width();
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "buffer view the host would refuse left null"
        );
        return None;
    }
    // The console has no component mapping; one the host does not know is the default's.
    if desc.Shader4ComponentMapping != D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING {
        desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    }
    let host = host()?;
    if !shadow.in_place() {
        crate::records::apart(address, len, desc.Format.0 as u32, false);
    }
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateShaderResourceView(&shadow.buffer, Some(&desc), at)
    };
    if let Some(twin) = twin {
        if let Some(format) = half_format(desc.Format.0 as u32) {
            desc.Format = DXGI_FORMAT(format as i32);
        }
        // SAFETY: a live buffer and a slot of our heap.
        unsafe {
            host.device
                .CreateShaderResourceView(&shadow.buffer, Some(&desc), twin)
        };
    } else if let Some(twin) = twin {
        let window = twin_window(desc.Format, first, count, stride, raw, width);
        if let Some((first, count, by)) = window {
            desc.Format = DXGI_FORMAT_R32_TYPELESS;
            desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
                FirstElement: first,
                NumElements: count,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            };
            // SAFETY: a live buffer and a slot of our heap.
            let start = unsafe {
                host.device
                    .CreateShaderResourceView(&shadow.buffer, Some(&desc), twin);
                shadow.buffer.GetGPUVirtualAddress() + first * 4
            };
            if by > 0
                && !(staged(false, 1).is_some_and(|s| s.ptr == twin.ptr)
                    && move_raw(twin, start, count.saturating_mul(4), by))
            {
                TWINS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                null_buffer_view(twin);
            }
        } else {
            null_buffer_view(twin);
        }
    }
    Some(Some(shadow.buffer.clone()))
}

/// An unordered access view of title buffer memory at `address` (`len`
/// bytes) on its host copy, as [`buffer_srv`]; false if the copy cannot be
/// written by shaders (upload memory).
/// shortcut: what shaders write stays in the host copy; title memory (and
/// so the CPU, and copies run on the CPU) does not see it.
fn buffer_uav(
    address: u64,
    len: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    if let Some(kept) = mirrored_uav(address, desc, at, twin) {
        return Some(kept);
    }
    let mut shadow = crate::shadow::find(address, len)?;
    let unit = {
        // SAFETY: a buffer view's union member.
        let b = unsafe { desc.Anonymous.Buffer };
        if b.StructureByteStride > 0 {
            u64::from(b.StructureByteStride)
        } else if b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
            4
        } else {
            crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
        }
    };
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let kind = (
        own.StructureByteStride,
        own.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0,
        desc.Format.0 as u32,
    );
    let home = view_home(shadow.clone(), start, kind);
    let mut address = address;
    if !std::sync::Arc::ptr_eq(&home, &shadow) {
        // Its own bytes: it begins where they do.
        (shadow, address) = (home, start);
        own.FirstElement = 0;
    }
    // SAFETY: a live buffer.
    let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
    if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
        once!("unordered access to a buffer whose host copy shaders cannot write");
        return None;
    }
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let offset = shadow.offset(address);
    // A structured view as a raw view of the same bytes (see `raw_window`).
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| {
            raw_window(
                offset,
                buffer.FirstElement,
                buffer.NumElements,
                buffer.StructureByteStride,
            )
        })
        .flatten();
    if let Some((first, count)) = window {
        buffer.FirstElement = first;
        buffer.NumElements = count;
        buffer.StructureByteStride = 0;
        buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    } else {
        if element == 0 || offset % element != 0 {
            once!(
                offset,
                element,
                "unordered buffer view not on an element of its host copy"
            );
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    buffer.CounterOffsetInBytes = 0;
    let (first, count, stride) = (
        buffer.FirstElement,
        buffer.NumElements,
        buffer.StructureByteStride,
    );
    let raw = buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0;
    if window.is_some() {
        // (Left out at first: every structured unordered access view was then
        // refused by `buffer_view_ok` and left null, runs 15 and 16.)
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
    }
    // SAFETY: a live buffer.
    let width = unsafe { shadow.buffer.GetDesc() }.Width;
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "unordered buffer view the host would refuse left null"
        );
        return None;
    }
    let host = host()?;
    if !shadow.in_place() {
        crate::records::apart(address, len, desc.Format.0 as u32, true);
    }
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device.CreateUnorderedAccessView(
            &shadow.buffer,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
    if let Some(twin) = twin {
        if let Some(format) = half_format(desc.Format.0 as u32) {
            desc.Format = DXGI_FORMAT(format as i32);
        }
        // SAFETY: a live buffer and a slot of our heap.
        unsafe {
            host.device.CreateUnorderedAccessView(
                &shadow.buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                twin,
            )
        };
    } else if let Some(twin) = twin {
        let window = twin_window(desc.Format, first, count, stride, raw, width);
        if let Some((first, count, by)) = window {
            desc.Format = DXGI_FORMAT_R32_TYPELESS;
            desc.Anonymous.Buffer = D3D12_BUFFER_UAV {
                FirstElement: first,
                NumElements: count,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            };
            // SAFETY: a live buffer and a slot of our heap.
            let start = unsafe {
                host.device.CreateUnorderedAccessView(
                    &shadow.buffer,
                    None::<&ID3D12Resource>,
                    Some(&desc),
                    twin,
                );
                shadow.buffer.GetGPUVirtualAddress() + first * 4
            };
            if by > 0
                && !(staged(false, 1).is_some_and(|s| s.ptr == twin.ptr)
                    && move_raw(twin, start, count.saturating_mul(4), by))
            {
                TWINS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                null_buffer_view(twin);
            }
        } else {
            null_buffer_view(twin);
        }
    }
    Some(Some(shadow.buffer.clone()))
}

/// Whether the host can make a shader (or unordered access) view of
/// `texture` in `format` (none: the texture's own). The console allows any
/// view; the host refuses (and removes the device for) views without the
/// resource's permission, of typed depth, and in another format than a
/// typed resource's. A view of a typed texture in another format of its
/// family takes the texture's format.
/// shortcut: such a view (sRGB of UNORM, say) reads without its
/// conversion; cast with castable formats if colors come out wrong.
fn fits(texture: &ID3D12Resource, mut format: Option<&mut DXGI_FORMAT>, unordered: bool) -> bool {
    use crate::resource::{DEPTH_FORMATS, family};
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let allowed = if unordered {
        d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0
    } else {
        d.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
    };
    let own = d.Format.0 as u32;
    if !allowed || DEPTH_FORMATS.iter().any(|&(typed, _)| typed == own) {
        if unordered {
            crate::resource::DEPTH_UNORDERED[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        once!(
            unordered,
            format = own,
            flags = d.Flags.0,
            "view the host does not allow"
        );
        return false;
    }
    // Every family has more than one format, its typeless one first.
    let typeless = family(own) == own && family(own + 1) == own;
    if let Some(format) = format.as_deref_mut()
        && unordered
        && let Some(&(_, linear)) = crate::resource::SRGB
            .iter()
            .find(|&&(s, _)| s == format.0 as u32)
    {
        format.0 = linear as i32;
    }
    let view = format.as_ref().map_or(0, |f| f.0 as u32);
    if view == 0 {
        return !typeless;
    }
    // A view of a target whose format the host refuses, in the title's
    // format: in the stand-in the host copy has.
    if view != own && crate::resource::target_format(view) == own {
        if let Some(format) = format {
            *format = d.Format;
        }
        return true;
    }
    if family(view) != family(own) {
        once!(view, own, "view format of another family");
        return false;
    }
    if let Some(format) = format
        && !typeless
    {
        *format = d.Format;
    }
    true
}

/// The title's unordered access view of a depth texture, as a view of the
/// texture's colour twin `twin` ([`crate::resource::Twin`]): the same mip
/// and slices, in the colour format of the twin's family for a depth or
/// typeless format (R16_UNORM for 16-bit depth, R32_FLOAT for 32-bit; the
/// bits are the same). Without a description: mip 0 of every slice.
/// The twin of a stencil plane (R8) stands for the views of that plane
/// only, which become R8_UINT views of its one plane; `None` for a view of
/// the depth plane, which the twin does not stand for. The depth plane has
/// a twin of its own, viewed as a depth texture's without stencil: a view
/// in the format of the depth plane of a depth-stencil format (21, 46)
/// takes the twin's colour format too.
fn twin_uav(
    twin: &ID3D12Resource,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
) -> Option<D3D12_UNORDERED_ACCESS_VIEW_DESC> {
    // SAFETY: a live resource.
    let d = unsafe { twin.GetDesc() };
    let mut desc = desc.cloned().unwrap_or_else(|| {
        let mut all = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        if d.DepthOrArraySize > 1 {
            all.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            all.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: u32::from(d.DepthOrArraySize),
                ..Default::default()
            };
        }
        all
    });
    // A stencil plane's twin (R8 typeless, 60): the title's view is of the
    // stencil plane if it names plane 1 or a stencil view format (22, 47).
    if d.Format.0 == 60 {
        let mut plane = 0;
        match desc.ViewDimension {
            D3D12_UAV_DIMENSION_TEXTURE2D => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2D };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2D = view;
            }
            D3D12_UAV_DIMENSION_TEXTURE2DARRAY => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2DArray };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2DArray = view;
            }
            _ => {}
        }
        if plane != 1 && !matches!(desc.Format.0, 22 | 47) {
            return None;
        }
        desc.Format.0 = 62;
        return Some(desc);
    }
    // None, typeless and depth formats (R16: 0, 53, 55; R32: 0, 39, 40),
    // and those of a depth-stencil format's depth plane (19 to 21, 44 to
    // 46), for the twin of such a plane.
    desc.Format.0 = match (desc.Format.0, d.Format.0) {
        (0 | 53 | 55 | 19..=21 | 44..=46, 53) => 56,
        (0 | 39 | 40 | 19..=21 | 44..=46, 39) => 41,
        (other, _) => other,
    };
    Some(desc)
}

/// The bytes of the host's constant buffer view for a title's of `size`:
/// whole 256s, and at most the 64 KiB a shader can index. The host removes
/// the device for a larger view, and the title's heap holds such sizes in
/// slots it does not use.
fn constant_bytes(size: u32) -> u32 {
    const LARGEST: u32 = 64 << 10;
    size.min(LARGEST).next_multiple_of(256)
}

/// Renderer port 5 ([`crate::port_cbv`]): the constant buffer of `size` bytes
/// at `gpu` of `buffer` as a constant buffer view at `at` where it can be (on
/// 256 bytes; else a null one) and a raw view of its bytes at `twin`, which
/// translated shaders read. `false` (nothing made): not on 16 bytes.
fn constant_twinned(
    buffer: &ID3D12Resource,
    gpu: u64,
    size: u32,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> bool {
    let Some(host) = host() else { return false };
    // SAFETY: a live buffer.
    let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
    let Some(offset) = gpu
        .checked_sub(base)
        .filter(|&o| o < width && crate::port_cbv::raw_ok(o))
    else {
        return false;
    };
    let room = width - offset;
    let cbv = if gpu.is_multiple_of(256) && room >= 256 {
        D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: constant_bytes(size).min((room & !255) as u32),
        }
    } else {
        D3D12_CONSTANT_BUFFER_VIEW_DESC::default()
    };
    let bytes = u64::from(constant_bytes(size)).min(room) & !3;
    // SAFETY: slots of our heaps; the ranges lie in the live buffer.
    unsafe {
        host.device.CreateConstantBufferView(Some(&cbv), at);
        if let Some(twin) = twin {
            let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: offset / 4,
                        NumElements: (bytes / 4) as u32,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            if bytes == 0 {
                null_buffer_view(twin);
            } else {
                host.device
                    .CreateShaderResourceView(buffer, Some(&raw), twin);
            }
            crate::port_cbv::twinned();
        }
    }
    true
}

fn make_descriptor(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    shared: bool,
) -> Option<Kept> {
    let host = host()?;
    let device = &host.device;
    match view {
        &View::Constant(address, size) => {
            let shadow = crate::shadow::find(address, u64::from(size))?;
            let gpu = shadow.gpu(address);
            // Renderer port 5: shaders read constant buffers as raw bytes
            // through the twin; a constant buffer view there would be read
            // raw, with no end on AMD.
            return constant_twinned(&shadow.buffer, gpu, size, at, twin)
                .then(|| Some(shadow.buffer.clone()));
            // SAFETY: slots of our heap; the range lies in the host copy.
        }
        View::Shader(resource, desc) => {
            let resource = *resource as crate::object::This;
            if let Some(copy) = crate::resource::host_copy(resource) {
                let texture = &copy.texture;
                if shared {
                    crate::host::image_fence::before(texture);
                }
                // The title's views of textures with a stencil plane, as it
                // describes them (format, dimension, component mapping, a
                // pad, then first level, levels, plane): each distinct one
                // once. They say how its shaders read the stencil plane
                // (the lighting takes each pixel's material class and its
                // "inside a room" bit from it).
                #[cfg(feature = "diagnostics")]
                {
                    // SAFETY: a live resource.
                    let own = unsafe { texture.GetDesc() }.Format.0;
                    if matches!(own, 19..=22 | 44..=47) {
                        static SEEN: Mutex<Vec<(i32, Option<[u32; 10]>)>> = Mutex::new(Vec::new());
                        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.len() < 64 && !seen.contains(&(own, *desc)) {
                            seen.push((own, *desc));
                            tracing::info!(
                                ?resource,
                                texture_format = own,
                                view = ?desc,
                                "shader view of a depth-stencil texture"
                            );
                        }
                    }
                }
                let mut desc = desc.as_ref().map(srv_desc);
                if !fits(texture, desc.as_mut().map(|d| &mut d.Format), false) {
                    return None;
                }
                // A host copy that begins at a later level than the title's
                // texture is shown from there.
                if copy.base > 0
                    && let Some(desc) = &mut desc
                {
                    // SAFETY: a live resource.
                    let own_mips = u32::from(unsafe { texture.GetDesc() }.MipLevels);
                    from_base(desc, copy.base, own_mips);
                }
                // SAFETY: a live texture and a slot of our heap.
                unsafe {
                    device.CreateShaderResourceView(
                        texture,
                        desc.as_ref().map(std::ptr::from_ref),
                        at,
                    )
                };
                Some(Some(texture.clone()))
            } else if let (Some((data, len)), Some(desc)) =
                (crate::resource::buffer_bytes(resource), desc)
            {
                buffer_srv(data as u64, len, srv_desc(desc), at, twin)
            } else {
                None
            }
        }
        View::Unordered(resource, _counter, desc) => {
            let resource = *resource as crate::object::This;
            let Some(texture) = crate::resource::host_resource(resource) else {
                return match (crate::resource::buffer_bytes(resource), desc) {
                    (Some((data, len)), Some(desc)) => {
                        buffer_uav(data as u64, len, uav_desc(desc), at, twin)
                    }
                    _ => None,
                };
            };
            // The first such views of depth textures are logged as the
            // title describes them (format, dimension, then mip, slices and
            // plane): they say which planes shaders write, and as what.
            if crate::resource::depth_and_unordered(resource) {
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 512 {
                    tracing::info!(
                        ?resource,
                        view = ?desc,
                        "unordered access view of a depth texture"
                    );
                }
            }
            let mut desc = desc.as_ref().map(uav_desc);
            // A depth texture's unordered access is its colour twin's: the
            // host gives a depth texture none.
            let twin = crate::resource::twin_resource(resource)
                .and_then(|twin| Some((twin, twin_uav(twin, desc.as_ref())?)))
                // A view of the depth plane of a texture with a stencil
                // plane: of that plane's own twin.
                .or_else(|| {
                    let twin = crate::resource::twin_plane_resource(resource)?;
                    Some((twin, twin_uav(twin, desc.as_ref())?))
                });
            let texture = match twin {
                Some((twin, view)) => {
                    desc = Some(view);
                    twin
                }
                None => texture,
            };
            let texture = texture.clone();
            if shared {
                crate::host::image_fence::before(&texture);
            }
            if !fits(&texture, desc.as_mut().map(|d| &mut d.Format), true) {
                return None;
            }
            // SAFETY: a live texture and a slot of our heap.
            unsafe {
                device.CreateUnorderedAccessView(
                    &texture,
                    None::<&ID3D12Resource>,
                    desc.as_ref().map(std::ptr::from_ref),
                    at,
                )
            };
            Some(Some(texture))
        }
        View::Sampler(words) => {
            // SAFETY: 13 words in the host's layout.
            let desc = unsafe {
                std::ptr::from_ref(words)
                    .cast::<D3D12_SAMPLER_DESC>()
                    .read_unaligned()
            };
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(None)
        }
        View::ConsoleSampler(words) => {
            let desc = crate::sampler::console(words);
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(None)
        }
        View::Placed(unordered, resource, desc) => {
            if let Some(view) = placed_texture(view) {
                return make_descriptor(&view, at, None, shared);
            }
            const BUFFER: u32 = 1;
            let memory = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            if resource[0] != BUFFER && !*unordered {
                return unmade_shader_texture(view, resource, desc, memory, at);
            }
            if resource[0] != BUFFER {
                // shortcut: unordered access to a texture the title placed
                // itself is not mirrored; give it a resource as shader
                // views of such textures get when a dispatch writes one.
                // Each texture is said once (the first 64), with how many times
                // such a view was asked for so far: what shaders write through
                // them is lost.
                static SAID: Mutex<std::collections::BTreeSet<u64>> =
                    Mutex::new(std::collections::BTreeSet::new());
                static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let times = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                if (said.len() < 64 && said.insert(memory)) || times.is_power_of_two() {
                    tracing::warn!(
                        address = format_args!("{memory:#x}"),
                        times,
                        "placed unordered texture view not mirrored (null: writes through it are lost): resource {resource:?}, view {:?}",
                        &desc[..10]
                    );
                }
                return None;
            }
            // The resource description's width, after the alignment.
            let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let words: &[u32; 10] = desc[..10].try_into().unwrap_or(&[0; 10]);
            // An empty title buffer: nothing to view, and no host copy to
            // look for (#70: such views were in flight at device removals).
            if len == 0 {
                return None;
            }
            if *unordered {
                buffer_uav(address, len, uav_desc(words), at, twin)
            } else {
                buffer_srv(address, len, srv_desc(words), at, twin)
            }
        }
    }
}

/// Shader views of placed textures [`placed_texture`] made nothing for,
/// since the start: at address 0 (no memory given yet), and elsewhere.
pub(crate) static UNMADE_SHADER_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A shader view of a texture the title placed whose host resource could
/// not be made. Shader views write nothing, so nothing is lost: the slot
/// reads as the neutral texture (address 0) or as zeros.
///
/// The title writes thousands of these at address 0 (BC1/BC5/BC7 2D
/// textures with full mip chains, 2026-11-26): views written before the
/// streamer gives the texture memory. A slot a draw reads before the view is
/// written again read as black; it now reads as grey, as a texture still
/// uploading does. The log gives all sixteen view words, should the address
/// turn out to be somewhere else in them.
fn unmade_shader_texture(
    view: &View,
    resource: &[u32; 14],
    desc: &[u32; 16],
    memory: u64,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> Option<Kept> {
    use std::sync::atomic::Ordering::Relaxed;
    let unplaced = memory == 0;
    let times = UNMADE_SHADER_TEXTURES[usize::from(!unplaced)].fetch_add(1, Relaxed) + 1;
    if unplaced {
        if times.is_power_of_two() {
            tracing::info!(
                times,
                neutral = true,
                "placed shader texture view at address 0 (no memory yet): resource {resource:?}, view {desc:?}"
            );
        }
        return if slot_debug_colors() {
            unmade_for(view, at).map(Some)
        } else {
            neutral_for(view, at).map(Some)
        };
    }
    static SAID: Mutex<std::collections::BTreeSet<u64>> =
        Mutex::new(std::collections::BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if (said.len() < 64 && said.insert(memory)) || times.is_power_of_two() {
        tracing::warn!(
            address = format_args!("{memory:#x}"),
            times,
            "placed shader texture view the host could not make (null, reads as zeros): resource {resource:?}, view {desc:?}"
        );
    }
    None
}

/// The view `desc` of a texture, of a host copy of its levels from `base`
/// on (`crate::resource::held_only`). What it shows of larger ones, if any,
/// is left out.
fn from_base(desc: &mut D3D12_SHADER_RESOURCE_VIEW_DESC, base: u32, own_mips: u32) {
    let clamp_mips = |most: &mut u32, levels: &mut u32, lod: &mut f32| {
        let lost = base.saturating_sub(*most);
        *most = most.saturating_sub(base);
        if own_mips > 0 {
            *most = (*most).min(own_mips - 1);
        }
        if *levels != u32::MAX {
            *levels = levels.saturating_sub(lost).max(1);
            if own_mips > 0 {
                *levels = (*levels).min(own_mips.saturating_sub(*most)).max(1);
            }
        }
        *lod = (*lod - base as f32).max(0.0);
    };
    match desc.ViewDimension {
        D3D12_SRV_DIMENSION_TEXTURE2D => {
            // SAFETY: the member its dimension says.
            let t = unsafe { &mut desc.Anonymous.Texture2D };
            clamp_mips(
                &mut t.MostDetailedMip,
                &mut t.MipLevels,
                &mut t.ResourceMinLODClamp,
            );
        }
        D3D12_SRV_DIMENSION_TEXTURE2DARRAY => {
            // SAFETY: the member its dimension says.
            let t = unsafe { &mut desc.Anonymous.Texture2DArray };
            clamp_mips(
                &mut t.MostDetailedMip,
                &mut t.MipLevels,
                &mut t.ResourceMinLODClamp,
            );
        }
        _ => {}
    }
}

/// Writes of a slot with another view of the placed texture it showed,
/// since the start: the slot kept showing the old view.
pub(crate) static KEPT_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the texture view a slot is written with has to do with the one it
/// shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kin {
    /// A view of the same placed texture ([`same_placed_texture`]).
    Same,
    /// A texture of the same description placed elsewhere (moved, or one of
    /// its kind).
    Moved,
    /// One of the same format and shape in another size: the same texture
    /// with more or fewer levels, as a title streams it.
    Sized,
    /// A view of the same dimension, of another texture.
    Other,
    /// A view no shader that reads the one can read.
    None,
}

impl Kin {
    /// Whether the slot goes on showing what it shows: `keep` 1 where the
    /// new view is of the same texture, 2 of another that can stand for it.
    fn kept(self, keep: u8) -> bool {
        match self {
            Kin::Same => true,
            Kin::Moved | Kin::Sized => keep >= 1,
            Kin::Other => keep >= 2,
            Kin::None => false,
        }
    }
}

/// [`Kin`] of the view `old`, which a slot shows, and `new`.
fn kin(old: &View, new: &View) -> Kin {
    if same_placed_texture(old, new) {
        return Kin::Same;
    }
    if let (View::Placed(false, a, from), View::Placed(false, b, to)) = (old, new) {
        if a[0] == 1 || b[0] == 1 || from[1] != to[1] {
            return Kin::None;
        }
        // (Width, 64 bits, height, depth and levels, format: words 4 to 8.)
        if a[0] == b[0] && a[2..13] == b[2..13] {
            return Kin::Moved;
        }
        let (wide, high) = ([a[4], b[4]].map(u64::from), [a[6], b[6]].map(u64::from));
        return if from[0] == to[0] && a[0] == b[0] && wide[0] * high[1] == wide[1] * high[0] {
            Kin::Sized
        } else {
            Kin::Other
        };
    }
    let dimension = |view: &View| match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        View::Shader(r, Some(desc))
            if crate::resource::buffer_bytes(*r as crate::object::This).is_none() =>
        {
            desc[1]
        }
        _ => 0,
    };
    match (dimension(old), dimension(new)) {
        (0, _) | (_, 0) => Kin::None,
        (a, b) if a == b => Kin::Other,
        _ => Kin::None,
    }
}

/// The kind of number a shader reads through a view of the title's format
/// `format`: 0 floats (normalized ones too), 1 unsigned integers, 2 signed.
fn read_as(format: u32) -> u8 {
    match crate::resource::pc_format(format) {
        3 | 7 | 12 | 17 | 20 | 22 | 25 | 30 | 36 | 42 | 45 | 47 | 50 | 57 | 62 => 1,
        4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => 2,
        _ => 0,
    }
}

/// Whether shaders read the texture views `old` and `new` as the same kind
/// of number ([`read_as`]); not known: alike.
fn reads_alike(old: &View, new: &View) -> bool {
    let format = |view: &View| match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => Some(desc[0]),
        View::Shader(_, Some(desc)) => Some(desc[0]),
        _ => None,
    };
    match (format(old), format(new)) {
        (Some(a), Some(b)) => read_as(a) == read_as(b),
        _ => true,
    }
}

/// [`kin`] `kin` of `old` and `new` as [`meanwhile`] goes by under
/// [`slot_keep_old`] `keep_old`: with it on, a view read as another kind of
/// number than the new one ([`reads_alike`]) stands for nothing (an
/// unsigned texture read as floats can give NaNs, which the title's history
/// passes keep).
fn kin_for(old: &View, new: &View, kin: Kin, keep_old: u8) -> Kin {
    if keep_old != 0 && kin != Kin::Same && !reads_alike(old, new) {
        Kin::None
    } else {
        kin
    }
}

/// Which texture a slot that is written with a view of another goes on
/// showing until the new one is made and its upload has run: 1: one of the
/// same kind in another place or size (2 would be any of the same dimension;
/// with 0 it reads as zeros, then as the neutral texture).
const KEEP_SHOWN: u8 = 1;

/// What a slot that shows a texture goes on showing while the upload of a
/// new one it was written with waits (`VICTORY_SLOT_KEEP_OLD`, the live
/// control `slot_keep_old` while set):
///
/// - 0: as before: its old view if the new one is of the same texture, or,
///   while the card has room (`crate::resource::room_lately`), of one of its
///   kind (moved, or another size); else the neutral texture (2D textures
///   and arrays) or a null view (zeros, black: other dimensions). At 94 % of
///   the budget no slot kept its old view: 76,532 of 135,000 slots shown
///   after their upload read grey or black meanwhile (trace3c), and whole
///   objects went dark for a frame as the camera turned (n98).
/// - 1 (the default): its old view whatever the card's room, of any texture
///   of the same dimension (its host copy stays the slot's until the new
///   one's upload has run: two copies for a frame or two); a stand-in only
///   for a slot that showed nothing, whose old view is not known any more, or
///   of another dimension. A stand-in is the neutral grey of every
///   dimension but multisampled ones.
/// - 2: as 1, but not of another texture that is not of its kind (a frame
///   or two of a stand-in rather than of another material).
pub(crate) fn slot_keep_old() -> u8 {
    static LAUNCHED: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    let launched = || {
        *LAUNCHED.get_or_init(|| {
            keep_old_from(
                std::env::var("VICTORY_SLOT_KEEP_OLD")
                    .ok()
                    .and_then(|v| v.trim().parse::<i64>().ok()),
            )
        })
    };
    crate::live::SLOT_KEEP_OLD
        .get()
        .map_or_else(launched, |v| keep_old_from(Some(v)))
}

/// `VICTORY_SLOT_DEBUG_COLORS=1` (the live control `slot_debug_colors`
/// while set; off by default): stand-ins while an upload waits are magenta,
/// slots not made yet (put to rest, their record gone, waiting for a texture
/// object's host copy, placed at address 0) cyan, of every dimension but
/// multisampled ones. In a capture, black left is a stale null (a slot made
/// null as its memory went or a newer view clashed) or an upload of zeros.
pub(crate) fn slot_debug_colors() -> bool {
    static LAUNCHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::live::SLOT_DEBUG_COLORS.on(|| {
        *LAUNCHED.get_or_init(|| {
            std::env::var("VICTORY_SLOT_DEBUG_COLORS").is_ok_and(|v| v.trim() == "1")
        })
    })
}

/// A whole-number switch: the live control `knob` while set, else the
/// launch's `VICTORY_<env>` (read once), else `default`.
fn switch_value(
    knob: &crate::live::Knob,
    launched: &'static std::sync::OnceLock<i64>,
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

/// `VICTORY_REST_KEEP` (live `rest_keep`; default 1): a records slot put to
/// rest (no title heap cell has named it for the rest age) that shows a
/// texture keeps its view and host copy, and only leaves the queue of
/// textures picked by index. The GPU resolves a key through the places
/// table from any copy of the record (cells the audit has not reached,
/// title-side copies, constant data), which the CPU never counts: nulled,
/// such a slot read as zeros (cyan with `slot_debug_colors`) while sampled,
/// and nothing made it again (review E, P1). Named again, it is back in the
/// queue at once. Put to rest for good only after [`rest_grace`] times the
/// rest age, then as the neutral texture, never zeros. Memory that went or
/// was given to another texture still makes it null (the stale rule and
/// `texture_slot_gone` go on seeing it). 0: the old rule (null at once).
pub(crate) fn rest_keep() -> bool {
    static LAUNCHED: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    switch_value(&crate::live::REST_KEEP, &LAUNCHED, "VICTORY_REST_KEEP", 1) != 0
}

/// `VICTORY_REST_GRACE` (live `rest_grace`; default 16): with [`rest_keep`],
/// a slot kept at rest is put to rest for good (its host copy let go, the
/// neutral texture shown) once unnamed for this many times the rest age
/// (the rest age is about 100 frames with a heap of 1.2M cells). 0: never
/// while its record has a place (until the slot is freed and taken again).
pub(crate) fn rest_grace() -> u32 {
    static LAUNCHED: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    switch_value(
        &crate::live::REST_GRACE,
        &LAUNCHED,
        "VICTORY_REST_GRACE",
        16,
    )
    .clamp(0, 1 << 16) as u32
}

/// `VICTORY_WAITING_FIRST` (live `waiting_first`; default 64): slots written
/// with a view of a texture object the title fills that has no host copy
/// yet (shown as the neutral texture, cyan with `slot_debug_colors`, until
/// its host copy is made) go first in the texture pass, and up to this many
/// a frame are let past the card's room line, which held them back for
/// seconds at ~94 % VRAM. 0: the old order and rule.
pub(crate) fn waiting_first() -> u32 {
    static LAUNCHED: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    switch_value(
        &crate::live::WAITING_FIRST,
        &LAUNCHED,
        "VICTORY_WAITING_FIRST",
        64,
    )
    .clamp(0, 1 << 16) as u32
}

/// `VICTORY_GONE_KEEP_MS` (live `gone_keep_ms`; default 2000): a slot whose
/// record's view went (the title released its resource) while it showed a
/// texture keeps showing it (its host copy held) for this long, or until the
/// slot is made from another record or a newer view of its memory makes it
/// stale; then null as before. A record copy the GPU still reads sees the
/// last texture, not zeros (cyan with `slot_debug_colors`). 0: null at once.
pub(crate) fn gone_keep_ms() -> u64 {
    static LAUNCHED: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    switch_value(
        &crate::live::GONE_KEEP_MS,
        &LAUNCHED,
        "VICTORY_GONE_KEEP_MS",
        2000,
    )
    .clamp(0, 600_000) as u64
}

/// Why a slot of a texture view shows nothing of it ([`HostHeap::unmade_mark`]):
/// cyan with [`slot_debug_colors`]. Index 0 is "none".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Unmade {
    /// Put to rest by the records, null (cyan) at once: [`rest_keep`] 0.
    Rested = 1,
    /// Put to rest for good after the grace ([`rest_grace`]): neutral.
    RestedLate = 2,
    /// Its record gone as the records freed its slot (record zeroed).
    Freed = 3,
    /// Its record gone as the title released the resource.
    Released = 4,
    /// A texture object the title fills, no host copy yet.
    Waiting = 5,
    /// A texture object the host renders to or writes, no host copy yet.
    WaitingOwn = 6,
    /// A placed texture view at address 0 (no memory yet).
    Address0 = 7,
}

const UNMADE_KINDS: usize = 8;
const UNMADE_NAMES: [&str; UNMADE_KINDS] = [
    "",
    "rested (null)",
    "rested for good (neutral)",
    "record freed",
    "resource released",
    "waiting texture object",
    "waiting host-own texture object",
    "placed at address 0",
];

/// Frames within which a slot made again after it showed nothing counts as
/// one still in use when it was unmade (review E: "remade within N").
const REMADE_SOON: u64 = 300;

/// Since the last five-second line ([`unmade_line`]), by [`Unmade`]: slots
/// given that look (0), made again from a record (1), of them within
/// [`REMADE_SOON`] frames (2), the most frames one waited (3).
static UNMADE_COUNTS: [[std::sync::atomic::AtomicU64; UNMADE_KINDS]; 4] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; UNMADE_KINDS] }; 4];

/// Since the last five-second line: slots kept at rest ([`rest_keep`]) (0),
/// of them named again and back in the queue (1); slots whose view went kept
/// shown ([`gone_keep_ms`]) (2), of them made null when their time was up
/// (3); waiting slots let past the room line ([`waiting_first`]) (4), put
/// first in the pass (5); waiting slots made (6) and the longest wait in
/// frames (7); `told_at` early returns of a cell whose slot was not made
/// from its record (8), of them made again ([`crate::records`] retry) (9).
/// (10): slots named again within [`REMADE_SOON`] frames of their rest.
pub(crate) static UNMADE_MORE: [std::sync::atomic::AtomicU64; 11] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 11];
pub(crate) const MORE_TOLD_STUCK: usize = 8;

/// Why told cells whose slot was not made from their record wait lawfully
/// ([`HostHeap::slot_wait`]); (5) and (6) only with [`told_lawful`], the last
/// three only with [`told_queued_lawful`] as well.
pub(crate) const TOLD_WAIT_NAMES: [&str; 10] = [
    "waiting texture object",
    "kept at rest",
    "stale or memory gone",
    "gone but kept shown",
    "Flip pending",
    "view gone (released, record left)",
    "waiting texture object, old view kept",
    "placed texture in the texture queue",
    "placed unordered texture (a draw makes it)",
    "unordered view of a waiting texture object",
];

/// Since the last five-second line: told cells whose slot was not made from
/// their record, by [`TOLD_WAIT_NAMES`], then (10) those that wait for
/// nothing lawful (retried or over the budget), (11) retries after which the
/// slot was still not made from the record, (12) nanoseconds the retries
/// took, (13) the longest retry in nanoseconds.
pub(crate) static TOLD_WAITS: [std::sync::atomic::AtomicU64; 14] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 14];
pub(crate) const TOLD_UNLAWFUL: usize = 10;
pub(crate) const TOLD_RETRY_UNMADE: usize = 11;
pub(crate) const TOLD_RETRY_NS: usize = 12;
pub(crate) const TOLD_RETRY_LONGEST: usize = 13;

/// What kind of slot a told cell that waits for nothing lawful names
/// ([`HostHeap::told_kind`]).
pub(crate) const TOLD_KIND_NAMES: [&str; 6] = [
    "placed texture in the texture queue",
    "placed texture out of the queue",
    "placed unordered texture",
    "unordered view of a waiting texture object",
    "buffer view not made (memory not reached)",
    "other",
];
pub(crate) const TOLD_KIND_QUEUED: usize = 0;
pub(crate) const TOLD_KIND_UNQUEUED: usize = 1;
pub(crate) const TOLD_KIND_PLACED_UAV: usize = 2;
pub(crate) const TOLD_KIND_WAITING_UAV: usize = 3;
pub(crate) const TOLD_KIND_BUFFER: usize = 4;
pub(crate) const TOLD_KIND_OTHER: usize = 5;

/// Since the last five-second line, by [`TOLD_KIND_NAMES`]: told cells that
/// wait for nothing lawful (0), and retries after which the slot was still
/// not made from its record (1).
pub(crate) static TOLD_KINDS: [[std::sync::atomic::AtomicU64; 6]; 2] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 6] }; 2];

/// `VICTORY_TOLD_QUEUED_LAWFUL` (live `told_queued_lawful`; default 1,
/// best1204n): a told cell whose slot is not made from its record because it
/// is a placed texture view still in the texture queue, a placed unordered
/// texture view, or an unordered view of a texture object with no host copy
/// yet, waits lawfully and is not retried ([`HostHeap::slot_wait`]). A retry
/// is a remaking not for a draw, which defers all three by design: it could
/// not make them (in n100 ~97 % of retries were still not made after, the
/// "waiting for nothing lawful" class, ~9.7k a 5 s), and for a queued slot it
/// wrote the slot's queue entry anew each time (a new write number: the
/// pass's lease and progress on it lost, a slot held back for room let out
/// again). The pass makes the first; a draw that reads it the second; the
/// texture's making the third. A placed texture out of the queue is still
/// retried (that queues it). 0: retried, as in best1204m.
pub(crate) fn told_queued_lawful() -> bool {
    static LAUNCHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::live::TOLD_QUEUED_LAWFUL.on(|| {
        *LAUNCHED.get_or_init(|| {
            std::env::var("VICTORY_TOLD_QUEUED_LAWFUL").map_or(true, |v| v.trim() != "0")
        })
    })
}

/// `VICTORY_TOLD_LAWFUL` (live `told_lawful`; default 1): a told cell whose
/// record's view is gone, or whose slot kept its old view while it waits
/// for a texture object's host copy, waits lawfully and is not made again
/// ([`HostHeap::slot_wait_why`]): remaking it changes nothing, and in
/// best1204l's play those used up the retries' budget (~18k a 5 s, ~13k over
/// the budget, the same every 5 s). 0: retried, as in best1204l.
pub(crate) fn told_lawful() -> bool {
    static LAUNCHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::live::TOLD_LAWFUL.on(|| {
        *LAUNCHED
            .get_or_init(|| std::env::var("VICTORY_TOLD_LAWFUL").map_or(true, |v| v.trim() != "0"))
    })
}
pub(crate) const MORE_TOLD_RETRIED: usize = 9;
pub(crate) const MORE_ADMITTED: usize = 4;

/// The five-second line of [`UNMADE_COUNTS`] and [`UNMADE_MORE`], with the
/// records' own part ([`crate::records::unmade_part`]) and the size of the
/// map of slots waiting for a texture object's host copy.
fn unmade_line() {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 5000
        || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err()
    {
        return;
    }
    let c: [[u64; UNMADE_KINDS]; 4] =
        std::array::from_fn(|k| std::array::from_fn(|i| UNMADE_COUNTS[k][i].swap(0, Relaxed)));
    let m: [u64; 11] = std::array::from_fn(|i| UNMADE_MORE[i].swap(0, Relaxed));
    let by = (1..UNMADE_KINDS)
        .map(|i| {
            format!(
                "{} {} (made again {}, {} within {REMADE_SOON} frames, longest {})",
                UNMADE_NAMES[i], c[0][i], c[1][i], c[2][i], c[3][i]
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let (textures, handles) = super::waiting_size();
    let w: [u64; 14] = std::array::from_fn(|i| TOLD_WAITS[i].swap(0, Relaxed));
    let kinds: [[u64; 6]; 2] =
        std::array::from_fn(|k| std::array::from_fn(|i| TOLD_KINDS[k][i].swap(0, Relaxed)));
    let by_kind = |k: usize| {
        TOLD_KIND_NAMES
            .iter()
            .zip(kinds[k])
            .map(|(name, n)| format!("{name} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let retried = m[MORE_TOLD_RETRIED];
    let told = format!(
        "told_lawful={} told_queued_lawful={}: lawful waits {}; waiting for nothing lawful {} ({}); retries still not made after {} ({}); retries took {:.1} ms, {:.2} us each, longest {:.1} us",
        u8::from(told_lawful()),
        u8::from(told_queued_lawful()),
        TOLD_WAIT_NAMES
            .iter()
            .zip(w)
            .map(|(name, n)| format!("{name} {n}"))
            .collect::<Vec<_>>()
            .join(", "),
        w[TOLD_UNLAWFUL],
        by_kind(0),
        w[TOLD_RETRY_UNMADE],
        by_kind(1),
        w[TOLD_RETRY_NS] as f64 / 1e6,
        if retried == 0 {
            0.0
        } else {
            w[TOLD_RETRY_NS] as f64 / 1e3 / retried as f64
        },
        w[TOLD_RETRY_LONGEST] as f64 / 1e3
    );
    let a0: [u64; 3] = std::array::from_fn(|i| ADDR0_SPANS[i].swap(0, Relaxed));
    let low = SPANNED[0].load(Relaxed);
    let addr0 = format!(
        "address-0 placed texture views (skip_addr0_spans={}): noted in the spans {}, kept out of them {}, slots their spans made stale {}; spans' lowest start {}",
        u8::from(skip_addr0_spans()),
        a0[0],
        a0[1],
        a0[2],
        if low == u64::MAX {
            "none yet".to_string()
        } else {
            format!("{low:#x}")
        }
    );
    tracing::info!(
        "unmade slots (5 s, cyan with slot_debug_colors; rest_keep={} rest_grace={} waiting_first={} gone_keep_ms={}): {by}; {addr0}. Kept at rest {}, named again {} ({} within {REMADE_SOON} frames of their rest); gone but kept shown {}, made null when their time was up {}; waiting texture objects put first {}, let past the room line {}, made {} (longest wait {} frames), the map {textures} textures / {handles} slots; told cells whose slot was not made from their record {}, made again {} ({told}); {}",
        u8::from(rest_keep()),
        rest_grace(),
        waiting_first(),
        gone_keep_ms(),
        m[0],
        m[1],
        m[10],
        m[2],
        m[3],
        m[5],
        m[4],
        m[6],
        m[7],
        m[MORE_TOLD_STUCK],
        m[MORE_TOLD_RETRIED],
        crate::records::unmade_part()
    );
}

/// [`slot_keep_old`] of a value given: 1 when none, else 0 to 2.
fn keep_old_from(given: Option<i64>) -> u8 {
    given.map_or(1, |v| v.clamp(0, 2) as u8)
}

/// What a slot written with a view of another texture shows until the new
/// one's upload has run ([`meanwhile`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Meanwhile {
    /// What it shows (its host copy): true where the rule before
    /// [`slot_keep_old`] would have given it a stand-in.
    Old(bool),
    /// A stand-in, and why.
    Stand(Why),
}

/// Why a slot shows a stand-in until its texture's upload has run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// It showed nothing.
    New = 0,
    /// What it showed is not known any more (the title let its resource
    /// go).
    Gone = 1,
    /// What it showed is of another dimension ([`Kin::None`]).
    Shape = 2,
    /// The rule in force keeps it not: [`slot_keep_old`] 0 with the card out
    /// of room, or another texture not of its kind.
    Rule = 3,
}

/// What a slot that shows `shown` (0: nothing), whose view is of [`Kin`]
/// `kin` to the new one (`None`: not known), shows meanwhile under
/// [`slot_keep_old`] `keep_old`; `room` is asked only for the rule of 0, and
/// to tell what that would have done.
fn meanwhile(shown: u64, kin: Option<Kin>, keep_old: u8, room: impl FnOnce() -> bool) -> Meanwhile {
    if shown == 0 {
        return Meanwhile::Stand(Why::New);
    }
    let Some(kin) = kin else {
        return Meanwhile::Stand(Why::Gone);
    };
    let before = kin == Kin::Same || kin.kept(KEEP_SHOWN) && room();
    let kept = match keep_old {
        0 => before,
        1 => kin != Kin::None,
        _ => kin.kept(KEEP_SHOWN),
    };
    match (kept, kin) {
        (true, _) => Meanwhile::Old(!before),
        (false, Kin::None) => Meanwhile::Stand(Why::Shape),
        (false, _) => Meanwhile::Stand(Why::Rule),
    }
}

/// Where a slot was given a stand-in or kept its old view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    /// The texture pass, the upload asked for ([`HostHeap::texture_slot_show_after`]).
    Pass = 0,
    /// A draw or a pass made a texture new to lists that may still run.
    Draw = 1,
    /// Written with a view of a texture object with no host copy yet.
    Waiting = 2,
}

/// For the five-second line ([`meanwhile_line`]), since the last one:
/// stand-ins by [`Why`] (0-3), those of them that were null (4), by
/// [`Path`] (5-7); slots that kept their old view (8), of them those the
/// rule before [`slot_keep_old`] would have given a stand-in (9); slots
/// shown after their upload (10), the most frames one waited (11).
static MEANWHILE: [std::sync::atomic::AtomicU64; 12] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 12];

/// Counts what [`meanwhile`] gave a slot by `path`; `null`: its stand-in was
/// a null view.
fn note_meanwhile(what: Meanwhile, path: Path, null: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    match what {
        Meanwhile::Old(beyond) => {
            MEANWHILE[8].fetch_add(1, Relaxed);
            MEANWHILE[9].fetch_add(u64::from(beyond), Relaxed);
        }
        Meanwhile::Stand(why) => {
            MEANWHILE[why as usize].fetch_add(1, Relaxed);
            MEANWHILE[4].fetch_add(u64::from(null), Relaxed);
            MEANWHILE[5 + path as usize].fetch_add(1, Relaxed);
        }
    }
}

/// A slot was shown `frames` after its upload was asked for.
fn note_waited(frames: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    MEANWHILE[10].fetch_add(1, Relaxed);
    MEANWHILE[11].fetch_max(frames, Relaxed);
}

/// Every five seconds, if anything was counted: the stand-ins slots showed
/// by why and where, the slots that kept their old view, and the longest
/// wait ([`MEANWHILE`]). Cheap: one clock look a call.
fn meanwhile_line() {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 5000
        || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err()
    {
        return;
    }
    let n: [u64; 12] = std::array::from_fn(|i| MEANWHILE[i].swap(0, Relaxed));
    if n.iter().all(|&n| n == 0) {
        return;
    }
    tracing::info!("{}", meanwhile_text(&n, slot_keep_old()));
}

/// The words of [`meanwhile_line`].
fn meanwhile_text(n: &[u64; 12], keep_old: u8) -> String {
    let room = format!(
        "; room lines {}% / cap {}%",
        crate::resource::room_percent(),
        crate::resource::room_cap_percent()
    );
    format!(
        "slot stand-ins (5 s, slot_keep_old={keep_old}): {} shown ({} new slots, {} whose old view is gone, {} of another dimension, {} refused by the rule), {} of them null; {} by the texture pass, {} by draws, {} waiting for a texture; {} slots kept their old copy ({} the old rule would not have kept); {} shown after their upload, the longest wait {} frames{room}",
        n[0] + n[1] + n[2] + n[3],
        n[0],
        n[1],
        n[2],
        n[3],
        n[4],
        n[5],
        n[6],
        n[7],
        n[8],
        n[9],
        n[10],
        n[11]
    )
}

/// Slots that showed a texture and were written with a view of another,
/// since the start, by [`Kin`] (moved, sized, other, none), and those of
/// them that kept what they showed.
static REWRITTEN: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

fn rewritten(kin: Kin, kept: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let class = match kin {
        Kin::Moved | Kin::Same => 0,
        Kin::Sized => 1,
        Kin::Other => 2,
        Kin::None => 3,
    };
    REWRITTEN[class].fetch_add(1, Relaxed);
    REWRITTEN[4].fetch_add(u64::from(kept), Relaxed);
    let n: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(5000) {
        tracing::info!(
            "slots that showed a texture and were written with another, since the start: {} of the same kind elsewhere, {} of another size, {} others, {} of another dimension; {} of them kept what they showed meanwhile",
            REWRITTEN[0].load(Relaxed),
            REWRITTEN[1].load(Relaxed),
            REWRITTEN[2].load(Relaxed),
            REWRITTEN[3].load(Relaxed),
            REWRITTEN[4].load(Relaxed)
        );
    }
}

/// Diagnostics: whether a texture that a slot showed until its new one came
/// holds the new one's bytes (the title moved it), by the bytes their host
/// copies were filled from: equal, different, not known.
#[cfg(feature = "diagnostics")]
fn same_bytes(old: u64, new: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static SEEN: [std::sync::atomic::AtomicU64; 6] =
        [const { std::sync::atomic::AtomicU64::new(0) }; 6];
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    let (Some(old), Some(new)) = (view(old), view(new)) else {
        return;
    };
    let held = |view: &View| {
        let View::Placed(false, resource, desc) = view else {
            return None;
        };
        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
        crate::resource::texture_held(crate::resource::texture_at_made(address, resource)?.this())
    };
    let class = match kin(&old, &new) {
        Kin::Moved => 0,
        Kin::Same | Kin::None => return,
        _ => 3,
    };
    let which = match (held(&old), held(&new)) {
        (Some(a), Some(b)) if a == b => 0,
        (Some(a), Some(b)) if a.0 == b.0 => 1,
        _ => 2,
    };
    SEEN[class + which].fetch_add(1, Relaxed);
    let n: u64 = SEEN.iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(1000) {
        let seen: Vec<u64> = SEEN.iter().map(|n| n.load(Relaxed)).collect();
        tracing::info!(
            "slots that went on showing another texture until the new one came, since the start: of one of the same kind elsewhere {} had the new one's bytes, {} others, {} not known; of others {}, {}, {}",
            seen[0],
            seen[1],
            seen[2],
            seen[3],
            seen[4],
            seen[5]
        );
    }
}

/// For `crate::popwatch`, since the start: slots made null as they were
/// written with another texture, such that kept the old one, slots given the
/// neutral texture, slots made null as their memory was another's.
#[cfg(feature = "diagnostics")]
pub(crate) fn pop_causes() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    let all: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    let kept = REWRITTEN[4].load(Relaxed);
    [
        all.saturating_sub(kept),
        kept,
        LATE[3].load(Relaxed),
        STALE[0].load(Relaxed),
    ]
}

// SAFETY: the bytes are reached through `changes` alone, whose callers take
// parts apart from one another; the guard stays with the thread that has it.

#[cfg(test)]
mod changed_records_tests {}

/// Whether both are shader views of one texture the title placed in
/// memory: the same address and the same resource description, whatever
/// part of it each shows.
fn same_placed_texture(a: &View, b: &View) -> bool {
    match (a, b) {
        (View::Placed(false, resource, desc), View::Placed(false, other, other_desc)) => {
            // (Words 1 and 13 are the filler of the description's layout, not
            // part of what a texture is: `crate::resource::texture_at`.)
            let same = |from: usize, to: usize| resource[from..to] == other[from..to];
            resource[0] != 1
                && resource[0] == other[0]
                && same(2, 13)
                && desc[10..12] == other_desc[10..12]
        }
        _ => false,
    }
}

/// A shader view of a texture the title placed in memory itself, as a view
/// of the resource made for that memory (on first use).
pub(crate) struct PlacedView {
    view: View,
    _lease: crate::resource::Placed,
}

impl std::ops::Deref for PlacedView {
    type Target = View;
    fn deref(&self) -> &Self::Target {
        &self.view
    }
}

/// The host copy of the title texture `view` shows, if both have been
/// made: nothing is made here (a look at an uploaded texture is no use of
/// it).
pub(crate) fn shown_copy(view: &View) -> Option<std::sync::Arc<crate::resource::HostTexture>> {
    const BUFFER: u32 = 1;
    match view {
        View::Placed(false, resource, desc) if resource[0] != BUFFER => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let texture = crate::resource::texture_at_made(address, resource)?;
            crate::resource::made_copy(texture.this())
        }
        View::Shader(resource, _) => crate::resource::made_copy(*resource as crate::object::This),
        _ => None,
    }
}

pub(crate) fn placed_texture(view: &View) -> Option<PlacedView> {
    const BUFFER: u32 = 1;
    let View::Placed(false, resource, desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let texture = crate::resource::texture_at(address, resource)?;
    let first = if crate::texture::has_copy_origin(address, resource) {
        0
    } else {
        crate::resource::first_mip(desc)
    };
    crate::resource::want_level(texture.this(), first);
    Some(PlacedView {
        view: View::Shader(texture.this() as usize, desc[..10].try_into().ok()),
        _lease: texture,
    })
}

/// A null view of the kind `view` is, for a slot whose view the host
/// cannot make: unordered access (to a buffer or a 2D texture) or a shader
/// view. Writes to it are dropped, reads give zeros.
fn null_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    // Unordered views: whether a buffer, and the title's view dimension.
    let (buffer, dimension) = match view {
        View::Unordered(r, _, desc) => (
            is_buffer(r) || desc.is_some_and(|d| d[1] == 1),
            desc.map(|d| d[1]),
        ),
        View::Placed(true, resource, desc) => (resource[0] == 1, Some(desc[1])),
        // Shader views of buffers read nothing through a null buffer view:
        // a null 2D view where the shader expects a buffer is a mismatch
        // the hardware does not survive in general (GPU-based validation
        // reports it).
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => {
            return null_buffer_view(at);
        }
        View::Placed(false, resource, _) if resource[0] == 1 => return null_buffer_view(at),
        // Textures: a null view of the title's dimension (1D, arrays, 3D,
        // cubes), not always 2D.
        View::Shader(_, Some(desc)) => return null_like(desc, at),
        View::Placed(false, _, desc) => {
            return null_like(desc[..10].try_into().unwrap_or(&[0; 10]), at);
        }
        View::Constant(..) => {
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC::default();
            // SAFETY: a slot of our heap; a zero location makes a null view.
            return unsafe { host.device.CreateConstantBufferView(Some(&desc), at) };
        }
        _ => return null_view(at),
    };
    let desc = if buffer {
        D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            ..Default::default()
        }
    } else {
        null_uav_desc(dimension)
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
}

/// A null texture UAV of the title's view dimension (1D, 1D or 2D arrays,
/// 3D), 2D if it names none: a 2D null view where the shader writes a 3D
/// texture is a mismatch GPU-based validation reports (the world's wind
/// field, CS_CopyWindFieldBeforeUpdateWithSmooth, 2026-11-24).
fn null_uav_desc(dimension: Option<u32>) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    match dimension.map(|d| D3D12_UAV_DIMENSION(d as i32)) {
        Some(D3D12_UAV_DIMENSION_TEXTURE1D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D;
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
            desc.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            desc.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE3D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
            desc.Anonymous.Texture3D = D3D12_TEX3D_UAV {
                WSize: u32::MAX,
                ..Default::default()
            };
        }
        _ => {}
    }
    desc
}

/// A buffer view that reads zeros (raw, as translated shaders mostly read
/// buffers).
fn null_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                NumElements: 1,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A texture view that reads zeros with the dimension (and mip and array
/// counts) of the title's description `words`; 2D if it names none.
fn null_like(words: &[u32; 10], at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    const TEXTURES: std::ops::RangeInclusive<u32> = 2..=10;
    if !TEXTURES.contains(&words[1]) {
        return null_view(at);
    }
    let Some(host) = host() else { return };
    // One mip, one slice or cube, plane 0: fields a null view still checks.
    let mut w = [0u32; 10];
    w[1] = words[1];
    match words[1] {
        6 => {}
        7 => w[5] = 1,
        3 | 5 | 10 => (w[5], w[7]) = (1, 1),
        _ => w[5] = 1,
    }
    let mut desc = srv_desc(&w);
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A view that reads zeros, for slots whose view the host cannot make.
/// shortcut: slots with no view at all (kind unknown) get this null 2D
/// view; null buffer views there did not stop the world's low-address
/// page faults (2026-11-24, run w10), so they are not the cause.
fn null_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every host sampler heap backs all 2,048 hardware descriptors and
    /// reserves slot 2,047 as a null sentinel so `umin(index, 2047)` in
    /// `victory-shader` never reads past smaller title sampler heaps.
    #[test]
    fn sampler_heaps_back_2048_slots_and_reserve_null_sentinel() {
        let Some(small) = HostHeap::new(true, 16) else {
            return;
        };
        // SAFETY: live heap query.
        assert_eq!(unsafe { small.heap.GetDesc().NumDescriptors }, 2048);
        assert_eq!(small.count, 16);
        let Some(full) = HostHeap::new(true, 2048) else {
            return;
        };
        // SAFETY: live heap query.
        assert_eq!(unsafe { full.heap.GetDesc().NumDescriptors }, 2048);
        assert_eq!(full.count, 2047);
    }

    /// A view of a host copy that begins at a later level shows the same
    /// levels of it.
    #[test]
    fn views_count_from_the_first_level_of_the_host_copy() {
        let view = |first, levels, clamp| {
            let mut desc = srv_desc(&[98, 4, 5768, 0, first, levels, 0, 0, 0, 0]);
            desc.Anonymous.Texture2D.ResourceMinLODClamp = clamp;
            from_base(&mut desc, 3, 10);
            // SAFETY: the member its dimension says.
            let t = unsafe { desc.Anonymous.Texture2D };
            (t.MostDetailedMip, t.MipLevels, t.ResourceMinLODClamp)
        };
        assert_eq!(view(3, 4, 0.0), (0, 4, 0.0));
        assert_eq!(view(5, u32::MAX, 5.5), (2, u32::MAX, 2.5));
        // (Two levels the copy has not.)
        assert_eq!(view(1, 4, 0.0), (0, 2, 0.0));
    }

    /// Before `VICTORY_SLOT_KEEP_OLD`, 2D textures and arrays have a neutral
    /// stand-in, others a null view; with it, every dimension but
    /// multisampled ones has one.
    #[test]
    fn a_texture_not_there_yet_has_a_neutral_stand_in() {
        let Some(host) = host() else { return };
        // SAFETY: plain heap creation and queries.
        unsafe {
            let heap: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let at = heap.GetCPUDescriptorHandleForHeapStart();
            let view =
                |dimension| View::Shader(0, Some([98, dimension, 5768, 0, 0, 1, 0, 1, 0, 0]));
            assert!(neutral_shaped(&view(4), at, false, None).is_some());
            assert!(neutral_shaped(&view(5), at, false, None).is_some());
            assert!(neutral_shaped(&view(9), at, false, None).is_none());
            assert!(neutral_shaped(&view(8), at, false, None).is_none());
            for dimension in [2, 3, 4, 5, 8, 9, 10] {
                for colour in [None, Some(MAGENTA), Some(CYAN)] {
                    assert!(
                        neutral_shaped(&view(dimension), at, true, colour).is_some(),
                        "dimension {dimension} {colour:?}"
                    );
                }
            }
            for dimension in [0, 1, 6, 7, 11] {
                assert!(
                    neutral_shaped(&view(dimension), at, true, Some(CYAN)).is_none(),
                    "dimension {dimension}"
                );
            }
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    /// The neutral views: 2D and arrays always, the other dimensions only
    /// with every shape, each on a resource of its own shape.
    #[test]
    fn neutral_views_match_their_resources() {
        let shape = |dimension, every| {
            neutral_view(dimension, every).map(|(shape, d)| (shape, d.ViewDimension))
        };
        assert_eq!(shape(4, false), Some((0, D3D12_SRV_DIMENSION_TEXTURE2D)));
        assert_eq!(
            shape(5, false),
            Some((0, D3D12_SRV_DIMENSION_TEXTURE2DARRAY))
        );
        for dimension in [2, 3, 8, 9, 10] {
            assert_eq!(shape(dimension, false), None, "{dimension}");
        }
        assert_eq!(shape(2, true), Some((2, D3D12_SRV_DIMENSION_TEXTURE1D)));
        assert_eq!(
            shape(3, true),
            Some((2, D3D12_SRV_DIMENSION_TEXTURE1DARRAY))
        );
        assert_eq!(shape(8, true), Some((3, D3D12_SRV_DIMENSION_TEXTURE3D)));
        assert_eq!(shape(9, true), Some((1, D3D12_SRV_DIMENSION_TEXTURECUBE)));
        assert_eq!(
            shape(10, true),
            Some((1, D3D12_SRV_DIMENSION_TEXTURECUBEARRAY))
        );
        // Multisampled, buffers, structures and none: null.
        for dimension in [0, 1, 6, 7, 11] {
            assert_eq!(shape(dimension, true), None, "{dimension}");
        }
        // Cubes read six slices; the others one.
        for (shape, (dimension, slices)) in NEUTRAL_SHAPES.iter().enumerate() {
            let want = if shape == 1 { 6 } else { 1 };
            assert_eq!(*slices, want);
            assert_eq!(*dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D, shape < 2);
        }
        // SAFETY: the member its dimension says.
        let cubes = unsafe { neutral_view(10, true).unwrap().1.Anonymous.TextureCubeArray };
        assert_eq!((cubes.NumCubes, cubes.MipLevels), (1, 1));
    }

    /// Neutral colours: grey for 2D textures and arrays as before, white
    /// (a tint of 1.0, not 0) for the other dimensions; the debug colours
    /// are opaque magenta and cyan.
    #[test]
    fn neutral_colours_by_dimension() {
        assert_eq!((neutral_colour(4), neutral_colour(5)), (GREY, GREY));
        for dimension in [2, 3, 8, 9, 10] {
            assert_eq!(neutral_colour(dimension), WHITE, "{dimension}");
        }
        assert_eq!(NEUTRAL_COLOURS[GREY], [0x80; 4]);
        assert_eq!(NEUTRAL_COLOURS[WHITE], [0xff; 4]);
        assert_eq!(NEUTRAL_COLOURS[MAGENTA], [0xff, 0, 0xff, 0xff]);
        assert_eq!(NEUTRAL_COLOURS[CYAN], [0, 0xff, 0xff, 0xff]);
    }

    /// `VICTORY_SLOT_KEEP_OLD` 0 is the rule before it: a slot keeps its
    /// old view of the same texture, and of one of its kind only while the
    /// card has room.
    #[test]
    fn without_keep_old_slots_keep_their_view_only_with_room() {
        let m = |shown, kin, room| meanwhile(shown, kin, 0, || room);
        assert_eq!(m(7, Some(Kin::Same), false), Meanwhile::Old(false));
        assert_eq!(m(7, Some(Kin::Moved), true), Meanwhile::Old(false));
        assert_eq!(m(7, Some(Kin::Sized), true), Meanwhile::Old(false));
        // Out of room (trace3c, 94 % of the budget): the stand-in.
        assert_eq!(m(7, Some(Kin::Moved), false), Meanwhile::Stand(Why::Rule));
        assert_eq!(m(7, Some(Kin::Sized), false), Meanwhile::Stand(Why::Rule));
        assert_eq!(m(7, Some(Kin::Other), true), Meanwhile::Stand(Why::Rule));
        assert_eq!(m(7, Some(Kin::None), true), Meanwhile::Stand(Why::Shape));
        assert_eq!(m(7, None, true), Meanwhile::Stand(Why::Gone));
        assert_eq!(m(0, Some(Kin::Same), true), Meanwhile::Stand(Why::New));
    }

    /// With `VICTORY_SLOT_KEEP_OLD` (1, the default) a slot that shows a
    /// texture never shows a stand-in for one of the same dimension, room
    /// or not; and says where the old rule would have.
    #[test]
    fn with_keep_old_a_slot_that_shows_a_texture_keeps_it() {
        for room in [false, true] {
            let m = |kin| meanwhile(7, Some(kin), 1, || room);
            assert_eq!(m(Kin::Same), Meanwhile::Old(false));
            assert_eq!(m(Kin::Moved), Meanwhile::Old(!room));
            assert_eq!(m(Kin::Sized), Meanwhile::Old(!room));
            assert_eq!(m(Kin::Other), Meanwhile::Old(true));
            // A view of another dimension cannot stand for it.
            assert_eq!(m(Kin::None), Meanwhile::Stand(Why::Shape));
        }
        // Brand-new slots and ones whose old view is gone: the stand-in.
        assert_eq!(
            meanwhile(0, Some(Kin::Same), 1, || false),
            Meanwhile::Stand(Why::New)
        );
        assert_eq!(meanwhile(7, None, 1, || false), Meanwhile::Stand(Why::Gone));
        // 2: not another material.
        for room in [false, true] {
            let m = |kin| meanwhile(7, Some(kin), 2, || room);
            assert_eq!(m(Kin::Same), Meanwhile::Old(false));
            assert_eq!(m(Kin::Moved), Meanwhile::Old(!room));
            assert_eq!(m(Kin::Sized), Meanwhile::Old(!room));
            assert_eq!(m(Kin::Other), Meanwhile::Stand(Why::Rule));
            assert_eq!(m(Kin::None), Meanwhile::Stand(Why::Shape));
        }
    }

    /// With the switch on, a view read as another kind of number (floats,
    /// unsigned or signed integers) stands for nothing; off, as before.
    #[test]
    fn views_read_as_other_numbers_stand_for_nothing() {
        let view = |format: u32, address: u32| {
            let resource = [3, 0, 0, 0, 512, 0, 512, 0x8_0001, format, 1, 0, 0x105, 0, 0];
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[5], desc[10], desc[11]) = (format, 4, 1, address, 0xb);
            View::Placed(false, resource, desc)
        };
        // BC7 against BC1 (floats both), R32_UINT, R16_SINT.
        let (bc7, bc1, uint, sint) = (
            view(98, 0x1000),
            view(71, 0x2000),
            view(42, 0x3000),
            view(59, 0x4000),
        );
        assert!(reads_alike(&bc7, &bc1));
        assert!(!reads_alike(&bc7, &uint) && !reads_alike(&uint, &sint));
        assert!(reads_alike(&uint, &view(62, 0x5000)), "unsigned both");
        assert_eq!(kin(&bc7, &bc1), Kin::Other);
        assert_eq!(kin_for(&bc7, &bc1, kin(&bc7, &bc1), 1), Kin::Other);
        assert_eq!(kin_for(&bc7, &uint, kin(&bc7, &uint), 1), Kin::None);
        assert_eq!(kin_for(&bc7, &uint, kin(&bc7, &uint), 0), kin(&bc7, &uint));
        // The same texture is the same whatever its view says.
        assert_eq!(kin_for(&bc7, &bc7, Kin::Same, 1), Kin::Same);
        // Depth-stencil's stencil plane (X24_TYPELESS_G8_UINT, the console's 120) is read unsigned.
        assert_eq!((read_as(47), read_as(120), read_as(41)), (1, 1, 0));
    }

    /// The card's room is asked only where the rule before the switch
    /// needs it.
    #[test]
    fn the_room_is_asked_only_where_it_matters() {
        let asked = std::cell::Cell::new(0);
        let room = || {
            asked.set(asked.get() + 1);
            false
        };
        let _ = meanwhile(0, Some(Kin::Moved), 1, room);
        let _ = meanwhile(7, None, 1, room);
        let _ = meanwhile(7, Some(Kin::Same), 1, room);
        let _ = meanwhile(7, Some(Kin::None), 0, room);
        assert_eq!(asked.get(), 0);
        let _ = meanwhile(7, Some(Kin::Moved), 0, room);
        assert_eq!(asked.get(), 1);
    }

    /// The switch: on unless set, held to 0 to 2.
    #[test]
    fn keep_old_is_on_unless_set() {
        assert_eq!(keep_old_from(None), 1);
        assert_eq!(keep_old_from(Some(0)), 0);
        assert_eq!(keep_old_from(Some(2)), 2);
        assert_eq!(keep_old_from(Some(-3)), 0);
        assert_eq!(keep_old_from(Some(9)), 2);
    }

    /// The counters land where the five-second line reads them, by why and
    /// where; kept slots are no stand-ins.
    #[test]
    fn stand_ins_are_counted_by_why_and_where() {
        // (Counters of the process: by how much they grew.)
        use std::sync::atomic::Ordering::Relaxed;
        let at = |i: usize| MEANWHILE[i].load(Relaxed);
        let before: [u64; 12] = std::array::from_fn(at);
        note_meanwhile(Meanwhile::Stand(Why::Shape), Path::Waiting, true);
        note_meanwhile(Meanwhile::Stand(Why::New), Path::Pass, false);
        note_meanwhile(Meanwhile::Old(true), Path::Draw, false);
        note_waited(1_000_000);
        let grew: [u64; 12] = std::array::from_fn(|i| at(i).saturating_sub(before[i]));
        assert!(grew[Why::Shape as usize] >= 1 && grew[Why::New as usize] >= 1);
        assert!(grew[4] >= 1, "null");
        assert!(grew[5 + Path::Waiting as usize] >= 1 && grew[5 + Path::Pass as usize] >= 1);
        assert!(grew[8] >= 1 && grew[9] >= 1, "kept, beyond the old rule");
        assert!(grew[10] >= 1 && at(11) >= 1_000_000);
        let text = meanwhile_text(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12], 1);
        assert!(text.contains("slot_keep_old=1"), "{text}");
        assert!(text.contains("10 shown (1 new slots"), "{text}");
        assert!(text.contains("9 slots kept their old copy (10 "), "{text}");
        assert!(text.contains("the longest wait 12 frames"), "{text}");
    }

    /// Memory past the levels a slot's view shows is not its texture's.
    #[test]
    fn a_view_of_smaller_levels_is_not_told_of_memory_past_them() {
        let mut spans = Spans::default();
        spans.note(1, 0x10000, 0x50000, true);
        spans.shows(1, 3, 0x12000);
        spans.note(2, 0x10000, 0x50000, true);
        spans.shows(2, 0, 0x50000);
        assert_eq!(spans.slots_holding(0x11000, 0x11800), vec![1, 2]);
        assert_eq!(spans.slots_holding(0x20000, 0x21000), vec![2]);
        assert_eq!(spans.slots_in(0x20000, 0x21000), vec![2]);
        spans.forget(2);
        assert!(spans.slots_in(0x20000, 0x21000).is_empty());
        assert_eq!(spans.slots_in(0x0, 0x10001), vec![1]);
    }

    /// A null texture UAV keeps the title's dimension (3D for the world's
    /// wind field), and is 2D when the title names none.
    #[test]
    fn null_uavs_keep_the_titles_dimension() {
        let d = null_uav_desc(Some(8));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE3D);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture3D.WSize }, u32::MAX);
        let d = null_uav_desc(Some(5));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE2DARRAY);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture2DArray.ArraySize }, 1);
        let dimension = |d| null_uav_desc(d).ViewDimension;
        assert_eq!(dimension(Some(2)), D3D12_UAV_DIMENSION_TEXTURE1D);
        assert_eq!(dimension(Some(4)), D3D12_UAV_DIMENSION_TEXTURE2D);
        assert_eq!(dimension(None), D3D12_UAV_DIMENSION_TEXTURE2D);
        // Multisampled UAVs need a cap; they stay 2D.
        assert_eq!(dimension(Some(6)), D3D12_UAV_DIMENSION_TEXTURE2D);
    }

    /// Views of one placed texture are told from views of others by the
    /// address and the resource description, not by what they show.
    #[test]
    fn views_of_one_placed_texture_are_told_by_address_and_description() {
        let texture = [3, 0, 0, 0, 512, 0, 512, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let view = |resource: [u32; 14], first_mip: u32, address: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[4], desc[5], desc[10], desc[11]) =
                (98, 4, first_mip, 8 - first_mip, address, 0xb);
            View::Placed(false, resource, desc)
        };
        let low = view(texture, 3, 0x1000_0000);
        // more mips of the same texture
        assert!(same_placed_texture(&low, &view(texture, 0, 0x1000_0000)));
        // another address, another description, a buffer, an unordered view
        assert!(!same_placed_texture(&low, &view(texture, 3, 0x2000_0000)));
        let mut wider = texture;
        wider[4] = 1024;
        assert!(!same_placed_texture(&low, &view(wider, 3, 0x1000_0000)));
        let mut buffer = texture;
        buffer[0] = 1;
        assert!(!same_placed_texture(
            &view(buffer, 3, 0x1000_0000),
            &view(buffer, 3, 0x1000_0000)
        ));
        let View::Placed(_, resource, desc) = low.clone() else {
            unreachable!()
        };
        assert!(!same_placed_texture(
            &low,
            &View::Placed(true, resource, desc)
        ));
        assert!(!same_placed_texture(&low, &View::Shader(0, None)));
    }

    #[test]
    fn ranges_that_touch_are_one() {
        let mut ranges = vec![
            (40, 50),
            (30, 40),
            (35, 40),
            (10, 20),
            (45, 60),
            (60, 61),
            (1, 1),
        ];
        join(&mut ranges);
        assert_eq!(ranges, [(1, 1), (10, 20), (30, 61)]);
        join(&mut ranges);
        assert_eq!(ranges.len(), 3);
    }

    /// A view's title address goes after the strides, at two dwords per
    /// slot; a view that is no buffer's, and none, enter 0.
    #[test]
    fn view_addresses_follow_the_strides() {
        use victory_shader::emit::{SLOT_STRIDES_BYTES, SLOT_STRIDES_COUNT, VIEW_ADDRESSES};
        let mut table = vec![0xdead_beefu32; SLOT_STRIDES_BYTES as usize / 4];
        let data = table.as_mut_ptr() as usize;
        // A ray-tracing structure's view: its address in words 4 and 5.
        const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
        let mut desc = [0u32; 10];
        (desc[1], desc[4], desc[5]) = (STRUCTURE, 0x1234_5600, 0x42);
        let view = View::Shader(0, Some(desc));
        assert_eq!(view_address(&view), Some(0x42_1234_5600));
        write_view_address(data, 7, Some(&view));
        write_view_address(data, 8, None);
        write_view_address(data, SLOT_STRIDES_COUNT - 1, Some(&view));
        // Past the table: nothing written.
        write_view_address(data, SLOT_STRIDES_COUNT, Some(&view));
        let at = VIEW_ADDRESSES as usize / 4;
        assert_eq!(table[at + 14..at + 18], [0x1234_5600, 0x42, 0, 0]);
        assert_eq!(
            table[at + 12..at + 14],
            [0xdead_beef; 2],
            "slot 6 untouched"
        );
        let last = at + 2 * (SLOT_STRIDES_COUNT as usize - 1);
        assert_eq!(table[last..], [0x1234_5600, 0x42]);
        assert_eq!(
            table[..at].iter().filter(|&&w| w != 0xdead_beef).count(),
            0,
            "the strides untouched"
        );
    }

    /// Typed buffer views of integer formats are marked in the table of
    /// strides; float, normalized, raw and structured ones are not.
    #[test]
    fn integer_typed_buffer_views_are_marked_in_the_table_of_strides() {
        use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
        // Format, dimension (buffer), first element, count, stride, counter, flags.
        let uav = |format, stride, flags| {
            View::Unordered(0, 0, Some([format, 1, 0, 0, 64, stride, 0, 0, flags, 0]))
        };
        assert_eq!(view_kind(&uav(12, 0, 0)), VIEW_INTEGER, "R16G16B16A16_UINT");
        assert_eq!(
            view_kind(&uav(59, 0, 0)),
            VIEW_INTEGER | VIEW_SIGNED,
            "R16_SINT"
        );
        assert_eq!(view_kind(&uav(10, 0, 0)), 0, "R16G16B16A16_FLOAT");
        assert_eq!(view_kind(&uav(58, 0, 0)), 0, "R16_SNORM");
        assert_eq!(view_kind(&uav(39, 0, 1)), 0, "raw");
        assert_eq!(view_kind(&uav(0, 16, 0)), 0, "structured");
        assert_eq!(view_stride(&uav(12, 0, 0)), Some(8));
    }

    /// What may stand for a texture that is not there yet: one of its kind in
    /// another place or size; another one only if asked; nothing a shader
    /// cannot read in its place.
    #[test]
    fn a_slot_shows_on_what_can_stand_for_its_new_texture() {
        let texture = [3, 0, 0, 0, 512, 0, 256, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let view = |resource: [u32; 14], format: u32, dimension: u32, address: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[10], desc[11]) = (format, dimension, address, 0xb);
            View::Placed(false, resource, desc)
        };
        let old = view(texture, 98, 4, 0x1000_0000);
        let mut twice = texture;
        (twice[4], twice[6], twice[7]) = (1024, 512, 0x9_0001);
        let mut square = texture;
        square[6] = 512;
        let mut buffer = texture;
        buffer[0] = 1;
        assert_eq!(kin(&old, &view(texture, 98, 4, 0x1000_0000)), Kin::Same);
        assert_eq!(kin(&old, &view(texture, 98, 4, 0x2000_0000)), Kin::Moved);
        assert_eq!(kin(&old, &view(twice, 98, 4, 0x2000_0000)), Kin::Sized);
        assert_eq!(kin(&old, &view(square, 98, 4, 0x2000_0000)), Kin::Other);
        assert_eq!(kin(&old, &view(twice, 83, 4, 0x2000_0000)), Kin::Other);
        assert_eq!(kin(&old, &view(texture, 98, 9, 0x2000_0000)), Kin::None);
        assert_eq!(kin(&old, &view(buffer, 98, 1, 0x2000_0000)), Kin::None);
        for (kin, kept) in [
            (Kin::Same, [true; 3]),
            (Kin::Moved, [false, true, true]),
            (Kin::Sized, [false, true, true]),
            (Kin::Other, [false, false, true]),
            (Kin::None, [false; 3]),
        ] {
            assert_eq!([0, 1, 2].map(|keep| kin.kept(keep)), kept, "{kin:?}");
        }
    }

    /// A null 3D UAV made on the real device leaves it alive.
    #[test]
    fn null_3d_uav_is_accepted_by_the_device() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let view = View::Unordered(0, 0, Some([28, 8, 0, 0, 0, 0, 0, 0, 0, 0]));
        null_for(&view, heap.cpu(0));
        // SAFETY: a plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// Dynamic slots stay taken until given back, and runs do not wrap.
    #[test]
    fn a_structured_view_made_raw_passes_the_host_check() {
        // 100 elements of 20 bytes from element 8, in a copy that starts 32
        // bytes before the view's memory: bytes 192..2192.
        let (first, count) = raw_window(32, 8, 100, 20).unwrap();
        assert_eq!((first, count), (48, 500));
        assert!(buffer_view_ok(
            DXGI_FORMAT_R32_TYPELESS,
            first,
            count,
            0,
            true,
            4096
        ));
        // the format a raw view must name; the structured one's is refused
        assert!(!buffer_view_ok(
            DXGI_FORMAT_UNKNOWN,
            first,
            count,
            0,
            true,
            4096
        ));
        // past the buffer, off a dword boundary, no elements
        assert!(!buffer_view_ok(
            DXGI_FORMAT_R32_TYPELESS,
            first,
            count,
            0,
            true,
            2000
        ));
        assert_eq!(raw_window(4, 0, 100, 20), Some((1, 500)));
        assert!(raw_window(2, 0, 100, 20).is_none());
        assert!(!buffer_view_ok(
            DXGI_FORMAT_R32_TYPELESS,
            0,
            0,
            0,
            true,
            4096
        ));
        // a structured view the host takes as it is
        assert!(buffer_view_ok(DXGI_FORMAT_UNKNOWN, 1, 10, 12, false, 4096));
    }

    /// The raw twin of a view shows the same bytes: typed and structured ones
    /// beginning on or between dwords, with no dword past the buffer.
    #[test]
    fn raw_twins_show_the_views_bytes() {
        let (u16s, u32s, none) = (DXGI_FORMAT(57), DXGI_FORMAT(42), DXGI_FORMAT_UNKNOWN);
        assert_eq!(twin_window(u32s, 4, 10, 0, false, 4096), Some((4, 10, 0)));
        assert_eq!(twin_window(u16s, 8, 7, 0, false, 4096), Some((4, 4, 0)));
        // the last dword would reach past the buffer
        assert_eq!(twin_window(u16s, 8, 7, 0, false, 30), Some((4, 3, 0)));
        assert_eq!(twin_window(none, 2, 3, 24, false, 4096), Some((12, 18, 0)));
        assert_eq!(
            twin_window(DXGI_FORMAT_R32_TYPELESS, 8, 5, 0, true, 4096),
            Some((8, 5, 0))
        );
        // A dword-aligned start needs no adjustment. The second u16
        // starts two bytes into the first dword.
        assert_eq!(twin_window(none, 1, 3, 24, false, 4096), Some((6, 18, 0)));
        assert_eq!(twin_window(u32s, 1, 10, 0, false, 4096), Some((1, 10, 0)));
        assert_eq!(twin_window(u16s, 1, 3, 0, false, 4096), Some((0, 2, 2)));
        assert_eq!(twin_window(u32s, 1, 10, 0, false, 4), None);
    }

    /// What a slot is made as is made beside the heap and copied in whole: the
    /// slot's descriptor is the one the view has, and each thread makes its
    /// own.
    #[test]
    fn views_are_made_beside_the_heap_and_copied_in() {
        let Some(host) = host() else {
            return; // no host GPU here
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let (Some(a), Some(b)) = (staged(false, 0), staged(false, 1)) else {
            return;
        };
        assert_ne!(a.ptr, b.ptr);
        assert_ne!(
            Some(a.ptr),
            std::thread::spawn(|| staged(false, 0).map(|h| h.ptr))
                .join()
                .unwrap()
        );
        let (buffer, _) = host.shared_buffer(1 << 16).unwrap();
        let index = heap.dynamic(1).unwrap();
        let bytes = |at: D3D12_CPU_DESCRIPTOR_HANDLE| {
            let mut bytes = [0u8; 32];
            crate::host::read_into(at.ptr as *const u8, &mut bytes).then_some(bytes)
        };
        heap.raw_at(index, &buffer, 64, 1024);
        let slot = bytes(heap.cpu(index)).expect("readable shader-visible descriptor");
        // vkd3d-proton can tag non-shader-visible handles with metadata.
        // Compare the staged copy with the same SRV created directly at
        // the destination, without treating the staging handle as bytes.
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 64 / 4,
                    NumElements: 1024 / 4,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: the buffer covers the view and no list uses this slot.
        unsafe {
            host.device
                .CreateShaderResourceView(&buffer, Some(&desc), heap.cpu(index))
        };
        assert_eq!(bytes(heap.cpu(index)), Some(slot), "copied as it was made");
        heap.null_raw_at(index);
        assert_ne!(bytes(heap.cpu(index)).unwrap(), slot, "another view since");
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// A raw view moved on by some dwords says so in its descriptor, on a
    /// card whose descriptors are what we take them for; on another nothing
    /// is changed.
    #[test]
    fn a_raw_view_is_moved_only_where_its_descriptor_says_where_it_is() {
        let (Some(host), Some(at)) = (host(), staged(false, 1)) else {
            return; // no host GPU here
        };
        let (buffer, _) = host.shared_buffer(1 << 16).unwrap();
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 8,
                    NumElements: 100,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: this thread's slot, a live buffer.
        let start = unsafe {
            host.device
                .CreateShaderResourceView(&buffer, Some(&desc), at);
            buffer.GetGPUVirtualAddress() + 32
        };
        let words = || {
            let mut bytes = [0u8; 32];
            assert!(crate::host::read_into(at.ptr as *const u8, &mut bytes));
            bytes
        };
        let before = words();
        assert!(!move_raw(at, start + 16, 400, 8), "another address");
        assert!(!move_raw(at, start, 404, 8), "another size");
        assert!(!move_raw(at, start, 400, 400), "nothing left");
        assert_eq!(words(), before);
        if move_raw(at, start, 400, 8) {
            let moved = words();
            assert_eq!(moved[..8], (start + 8).to_le_bytes());
            assert_eq!(moved[8..12], 392u32.to_le_bytes());
            assert_eq!(moved[12..], before[12..]);
        } else {
            assert_eq!(words(), before);
        }
    }

    /// Views that begin where no host view can: raw ones off dwords,
    /// structured ones off their elements (and off dwords, where they are
    /// made raw), typed ones off theirs.
    #[test]
    fn views_off_their_elements_are_told() {
        // the colour table bakes' parameter block: raw, 8 bytes into its window
        assert!(!off_elements(8, 0, true, 4, true));
        assert!(off_elements(6, 0, true, 4, true));
        assert!(!off_elements(0, 0, true, 4, true));
        assert!(!off_elements(48, 0, true, 4, true));
        // 456-byte elements: at one of them, on a dword, at neither
        assert!(!off_elements(456, 456, false, 0, true));
        assert!(!off_elements(32, 456, false, 0, true));
        assert!(!off_elements(100, 456, false, 0, true));
        assert!(off_elements(102, 456, false, 0, true));
        // A typed view of 12-byte elements on 16 bytes and not on an element.
        assert!(off_elements(23_702_896, 0, false, 12, true));
        assert!(!off_elements(48, 0, false, 12, true));
        assert!(!off_elements(12, 0, false, 4, true));
        assert!(off_elements(12, 0, false, 8, true));
        // With no raw twin, a structured view is read as raw at its own slot.
        assert!(!off_elements(56, 56, false, 0, false));
        assert!(off_elements(58, 56, false, 0, false));
        assert!(!off_elements(56, 56, false, 0, true));
        assert!(!off_elements(112, 56, false, 0, false));
    }

    /// [`TextureQueue::scan`] as a walk of every slot.
    fn scan_by_walking(q: &TextureQueue, frame: u64) -> (Due, [u64; 7]) {
        let mut due = Due::default();
        let (mut count, mut away, mut partly, mut rechecks) = (0, 0, 0, 0);
        let (mut oldest, mut overdue) = (0, 0);
        for (&index, w) in &q.slots {
            match w.kind() {
                1 => partly += 1,
                2 => rechecks += 1,
                3 => away += 1,
                _ => {}
            }
            if w.due <= frame {
                count += 1;
                oldest = oldest.max(frame.saturating_sub(w.written));
                overdue = overdue.max(frame.saturating_sub(w.due.max(w.written)));
                let fresh = usize::from(w.looks == 0 && w.mapped == 0);
                due[fresh].push((w.written, index, w.write));
            }
        }
        let slots = q.slots.len() as u64;
        (due, [slots, count, away, partly, oldest, rechecks, overdue])
    }

    #[test]
    fn the_due_index_matches_a_walk_of_every_slot() {
        let mut q = TextureQueue::default();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for frame in 1..4000u64 {
            for _ in 0..4 {
                let index = next(300) as u32;
                let write = q.slots.get(&index).map_or(0, |w| w.write);
                match next(12) {
                    0 | 1 => q.written(index, frame, frame + next(3), next(4) == 0),
                    2 => q.later(index, write, frame, 1 + next(64)),
                    3 => q.hold(index, write),
                    4 if next(20) == 0 => _ = q.room(frame),
                    5 => q.wake(frame, next(2) == 0, &[(index, write + next(2))]),
                    6 => q.partly(index, write, frame + next(8), 1 + next(4096)),
                    7 => q.recheck(index, write, frame + next(40), (4096, 4096), next(3), next(3) as u8, frame, None),
                    8 => q.changed(index, frame, frame + next(5)),
                    9 => q.done(index, write),
                    10 => q.remove(index),
                    _ => {}
                }
            }
            let at = frame + next(3);
            assert_eq!(q.scan(at, true), scan_by_walking(&q, at), "frame {frame}");
            assert_eq!(q.by_due.len(), q.slots.len());
            assert_eq!(q.kinds.iter().sum::<u64>(), q.slots.len() as u64);
        }
        assert_eq!(q.scan(u64::MAX, true), scan_by_walking(&q, u64::MAX));
    }

    #[test]
    fn texture_rechecks_are_distinct_from_missing_memory_and_overdue_work() {
        let mut q = TextureQueue::default();
        for slot in 1..=5 {
            q.written(slot, 1, 1, false);
        }
        q.recheck(1, 1, 400, (4096, 4096), 17, 2, 1, None);
        q.later(2, 2, 398, 8);
        q.partly(3, 3, 401, 4096);
        q.hold(4, 4);
        q.done(5, 5);
        let (due, counts) = q.scan(400, true);
        assert_eq!(counts, [4, 2, 1, 1, 399, 1, 1]);
        assert_eq!(due[0], [(1, 1, 1), (1, 2, 2)]);
        assert!(due[1].is_empty());
        assert_eq!(q.scan(400, false), (Due::default(), counts));

        // A lost mapping leaves the old fingerprint in place.
        q.later(1, 1, 400, 8);
        assert_eq!(q.census(400), [4, 1, 2, 1, 399, 0, 1]);
        q.changed(1, 401, 401);
        assert_eq!(q.scan(401, true).0[1], [(401, 1, 6)]);
    }

    #[test]
    fn the_texture_queue_serves_the_newest_writes_first() {
        let mut q = TextureQueue::default();
        // Slots 10..18 written in frames 1..9, slot 5 last.
        for i in 0..8u32 {
            q.written(10 + i, u64::from(i) + 1, 0, false);
        }
        q.written(5, 9, 0, false);
        let order: Vec<u32> = q.due(9, 100).into_iter().map(|d| d.0).collect();
        // newest, oldest, newest, oldest, and so on
        assert_eq!(order, [5, 10, 17, 11, 16, 12, 15, 13, 14]);
        assert_eq!(q.due(9, 2).len(), 2);
        assert_eq!(q.census(9), [9, 9, 0, 0, 8, 0, 8]);
        // Slot 17's memory is not mapped: again next frame, then in 2, 4, 4.
        let write = |q: &TextureQueue, index: u32| {
            q.due(u64::MAX, 100)
                .iter()
                .find(|d| d.0 == index)
                .unwrap()
                .1
        };
        let w17 = write(&q, 17);
        let mut frame = 9;
        for wait in [1, 2, 4, 4] {
            q.later(17, w17, frame, 4);
            assert!(!q.due(frame + wait - 1, 100).iter().any(|d| d.0 == 17));
            frame += wait;
            assert_eq!(q.due(frame, 2)[(frame & 1) as usize].0, 17);
        }
        assert_eq!(q.census(9)[2], 1);
        q.done(17, w17);
        assert!(!q.due(u64::MAX, 100).iter().any(|d| d.0 == 17));
        // Uploaded with part of its memory there: kept, with what was there.
        let w16 = write(&q, 16);
        q.partly(16, w16, 12, 4096);
        assert_eq!(q.mapped(16), 4096);
        assert_eq!(q.due(12, 100)[0].0, 16);
        // The title writes slot 16 again while the pass works on it: what
        // the pass then says about the old write changes nothing.
        q.written(16, 13, 0, false);
        q.done(16, w16);
        q.later(16, w16, 13, 4);
        assert_eq!(q.mapped(16), 0);
        assert_eq!(q.due(13, 100)[0].0, 16);
        // A draw that makes the host slot (`seen`) keeps what the queue knows,
        let w15 = write(&q, 15);
        q.partly(15, w15, 20, 8192);
        q.written(15, 14, 0, true);
        assert_eq!(q.mapped(15), 8192);
        // and queues a slot the queue did not hold.
        q.written(99, 14, 0, true);
        assert!(q.due(14, 100).iter().any(|d| d.0 == 99));
        // A write due later (a table's slot) is not handed out before.
        q.written(98, 14, 16, false);
        assert!(!q.due(15, 100).iter().any(|d| d.0 == 98));
        assert!(q.due(16, 100).iter().any(|d| d.0 == 98));
    }

    /// Slots held back for lack of room on the card are not handed out
    /// until their frame, keep their place, are not counted as waiting
    /// for their memory, and all come back at once when the card has room;
    /// a slot written again meanwhile is the title's new write.
    #[test]
    fn slots_held_for_lack_of_room_come_back_when_there_is_room() {
        let mut q = TextureQueue::default();
        for i in 0..4u32 {
            q.written(20 + i, 1, 0, false);
        }
        let due = q.due(1, 100);
        assert_eq!(due.len(), 4);
        // The card is full: slots 20 and 21 wait for a wake or room.
        for &(index, write) in due.iter().filter(|d| d.0 < 22) {
            q.hold(index, write);
        }
        let now: Vec<u32> = q.due(2, 100).into_iter().map(|d| d.0).collect();
        assert!(!now.contains(&20) && !now.contains(&21));
        assert!(now.contains(&22) && now.contains(&23));
        assert_eq!(q.census(2)[2], 0, "held slots do not wait for their memory");
        // Time alone does not release held slots.
        assert_eq!(q.due(101, 100), q.due(2, 100));
        // Slot 21 is written again while held: due as written.
        q.written(21, 3, 0, false);
        assert!(q.due(3, 100).iter().any(|d| d.0 == 21));
        // Room again at frame 5: slot 20 is due at once, and only it was
        // still held as it was.
        assert_eq!(q.room(5), 1);
        assert!(q.due(5, 100).iter().any(|d| d.0 == 20));
        assert_eq!(q.room(6), 0);
    }

    #[test]
    fn held_texture_slots_wake_once_per_frame_and_on_material_demand() {
        let mut q = TextureQueue::default();
        for i in 0..240 {
            q.written(i, 1, 0, false);
            q.hold(i, q.writes);
        }
        q.wake(2, false, &[]);
        assert_eq!(q.held.len(), 240 - 32);
        q.wake(2, true, &[(239, 239)]);
        assert_eq!(q.held.len(), 240 - 32, "stale request and same frame");
        q.wake(2, false, &[(239, 240)]);
        assert!(!q.held.contains_key(&239));
        q.wake(3, true, &[]);
        assert_eq!(q.held.len(), 240 - 33 - 192);
        q.wake(4, false, &[]);
        assert!(q.held.is_empty());
        assert!(q.sleepers.is_empty());
        assert_eq!(q.due(4, 240).len(), 240);
    }

    /// Textures of which only the smallest levels are held, packed into
    /// one another's address range (the three of run 188: 0x2c000 bytes
    /// each at full size, their starts 0x2000 and 0x4000 apart): writing
    /// any of them, in any order and again, leaves the others.
    #[test]
    fn packed_neighbours_stay() {
        let mut spans = Spans::default();
        let at = 0xb_86bf_8000u64;
        let (a, b, c) = (at, at + 0x2000, at + 0x6000);
        assert!(spans.note(105_998, a, a + 0x2c000, true).is_empty());
        assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
        assert!(spans.note(108_521, c, c + 0x2c000, true).is_empty());
        // The first written again (as a title does when levels arrive),
        // from another slot too: its span reaches over the other two.
        assert!(spans.note(7, a, a + 0x2c000, true).is_empty());
        assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [7, 105_998, 106_004, 108_521]);
        // A draw makes a slot of the second texture: it is one of them.
        assert!(spans.note(9, b, b + 0x2c000, false).is_empty());
        assert_eq!(spans.by_slot.get(&9), Some(&b));
    }

    /// A texture written where another starts replaces it: at the same
    /// address with another length, or inside the block of its smallest
    /// levels. The packed neighbours of the one replaced stay.
    #[test]
    fn a_texture_written_at_the_start_of_another_replaces_it() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        // Another length from the same start: slot 1 is stale, slot 2 not.
        assert_eq!(spans.note(3, at, at + 0xb000, true), [1]);
        // A start inside the first 4 KiB of slot 3's texture: stale too.
        assert_eq!(spans.note(4, at + 0x800, at + 0x1800, true), [3]);
        // And the other way: a texture that starts just before one.
        assert_eq!(spans.note(5, at + 0x1800, at + 0x4800, true), [2]);
        let mut left = spans.slots_in(0, u64::MAX);
        left.sort_unstable();
        assert_eq!(left, [4, 5]);
        // Exactly 4 KiB apart: both there.
        assert!(spans.note(6, at + 0x2800, at + 0x3800, true).is_empty());
        // A draw's view that clashes is left out, and nothing is stale.
        assert!(spans.note(8, at + 0x900, at + 0x2900, false).is_empty());
        assert_eq!(spans.by_slot.get(&8), None);
        assert_eq!(spans.by_slot.len(), 3);
    }

    /// Tiny textures a title packs end to end (16x10 RGBA16F palettes of
    /// 0xb00 bytes, 133x1 sRGB ramps) start within 4 KiB of each other but
    /// share no byte: none makes another stale (review A finding 1). Under
    /// `VICTORY_STALE_OVERLAP_ONLY=0` (the old rule) each made the one
    /// before it stale.
    #[test]
    fn packed_tiny_textures_end_to_end_do_not_clash() {
        let x = 0xb_a5c9_7200u64;
        let tiny = 0xb00;
        let mut spans = Spans::default();
        for (slot, at) in [(1, x), (2, x + tiny), (3, x + 2 * tiny)] {
            assert!(spans.note(slot, at, at + tiny, true).is_empty());
        }
        // A 133x1 ramp right after them, and one after that.
        let ramp = x + 3 * tiny;
        assert!(spans.note(4, ramp, ramp + 0x300, true).is_empty());
        assert!(spans.note(5, ramp + 0x300, ramp + 0x600, true).is_empty());
        // Written again, from other slots too: still nothing stale.
        assert!(spans.note(1, x, x + tiny, true).is_empty());
        assert!(spans.note(6, x + tiny, x + 2 * tiny, true).is_empty());
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [1, 2, 3, 4, 5, 6]);
        // A draw's view of one of them is not left out.
        assert!(spans.note(7, x + 2 * tiny, x + 3 * tiny, false).is_empty());
        assert_eq!(spans.by_slot.get(&7), Some(&(x + 2 * tiny)));
        // The old rule: each newer one makes the one before it stale.
        let mut spans = Spans {
            head_window: true,
            ..Default::default()
        };
        assert!(spans.note(1, x, x + tiny, true).is_empty());
        assert_eq!(spans.note(2, x + tiny, x + 2 * tiny, true), [1]);
        assert_eq!(spans.note(3, x + 2 * tiny, x + 3 * tiny, true), [2]);
    }

    /// What the stale rule is for stays: a newer texture whose first block
    /// overlaps an older one's first block makes it stale, tiny or not, and
    /// for textures of 4 KiB or more the rule is the 4 KiB window as before.
    #[test]
    fn an_overlap_within_the_first_block_still_clashes() {
        let x = 0x7_0000_0000u64;
        let tiny = 0xb00;
        let mut spans = Spans::default();
        // A tiny texture written over the middle of another.
        assert!(spans.note(1, x, x + tiny, true).is_empty());
        assert_eq!(spans.note(2, x + 0x400, x + 0x400 + tiny, true), [1]);
        // A large texture over the end of a tiny one's bytes.
        assert_eq!(spans.note(3, x + 0x800, x + 0x2_c800, true), [2]);
        // A tiny one inside the large one's first block, and a large one
        // just before a tiny one whose first bytes it covers.
        assert_eq!(spans.note(4, x + 0x1000, x + 0x1000 + tiny, true), [3]);
        assert_eq!(spans.note(5, x + 0x200, x + 0x2_c200, true), [4]);
        // The same start with another length.
        assert_eq!(spans.note(6, x + 0x200, x + 0x200 + tiny, true), [5]);
        // A tiny one right past a large one's first block: apart, as under
        // the old rule (exactly 4 KiB).
        assert!(spans.note(7, x + 0x1_0000, x + 0x3_c000, true).is_empty());
        assert!(
            spans
                .note(8, x + 0x1_1000, x + 0x1_1000 + tiny, true)
                .is_empty()
        );
        // A large one that starts where a tiny one ends: apart (under the
        // old rule it clashed, 0xb00 bytes on).
        assert!(
            spans
                .note(9, x + 0x2_0000, x + 0x2_0000 + tiny, true)
                .is_empty()
        );
        assert!(spans.note(10, x + 0x2_0b00, x + 0x4_cb00, true).is_empty());
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [6, 7, 8, 9, 10]);
    }

    /// `VICTORY_STALE_KEEP_NAMED`: a slot a title heap still names is not
    /// made stale by a newer view that clashes with it; it stays in its
    /// span, and the others there go as before. Under
    /// `VICTORY_STALE_ON_CHANGE=1` it is not doubted either.
    #[test]
    fn a_named_slot_is_not_made_stale() {
        let named = |slot: u32| slot == 1;
        let x = 0x7_0000_0000u64;
        let mut spans = Spans::default();
        assert!(
            spans
                .note_shaped(1, x, x + 0x2c000, true, [0; 4], &named)
                .stale
                .is_empty()
        );
        assert!(
            spans
                .note_shaped(2, x, x + 0x2c000, true, [0; 4], &named)
                .stale
                .is_empty()
        );
        // Inside the first block: slot 2 stale, slot 1 kept in its span.
        let clashed = spans.note_shaped(3, x + 0x800, x + 0x1800, true, [0; 4], &named);
        assert_eq!(clashed.stale, [2]);
        assert_eq!(spans.slots_at(x), [1]);
        assert_eq!(spans.slots_at(x + 0x800), [3]);
        // The same start with another length: slot 1 kept again, and the
        // newer view joins its span.
        let clashed = spans.note_shaped(4, x, x + 0xb000, true, [0; 4], &named);
        assert_eq!(clashed.stale, [3]);
        assert_eq!(spans.slots_at(x), [1, 4]);
        assert_eq!(spans.by_start.get(&x).map(|s| s.0), Some(x + 0x2c000));
        // Only named slots there: nothing stale, nothing forgotten.
        let mut spans = Spans::default();
        let all = |_| true;
        assert!(
            spans
                .note_shaped(1, x, x + 0x2c000, true, [0; 4], &all)
                .stale
                .is_empty()
        );
        assert!(
            spans
                .note_shaped(2, x + 0x800, x + 0x1800, true, [0; 4], &all)
                .stale
                .is_empty()
        );
        let mut left = spans.slots_in(0, u64::MAX);
        left.sort_unstable();
        assert_eq!(left, [1, 2]);
        // Under VICTORY_STALE_ON_CHANGE=1: the named slot is not doubted.
        let mut spans = Spans {
            on_change: true,
            ..Default::default()
        };
        assert!(
            spans
                .note_shaped(1, x, x + 0x2c000, true, [0; 4], &named)
                .doubted
                .is_empty()
        );
        assert!(
            spans
                .note_shaped(2, x, x + 0x2c000, true, [0; 4], &named)
                .doubted
                .is_empty()
        );
        let clashed = spans.note_shaped(3, x + 0x800, x + 0x1800, true, [0; 4], &named);
        assert!(clashed.stale.is_empty());
        assert_eq!(clashed.doubted, [(2, false)]);
    }

    /// `VICTORY_STALE_SAME_START=keep`: a view at the start of another with
    /// another length leaves the other's slots, and their span ends where
    /// the longer view does; a view at another start within 4 KiB makes
    /// all of them stale as before.
    #[test]
    fn keep_same_start_leaves_the_other_length() {
        let mut spans = Spans {
            keep_same_start: true,
            ..Default::default()
        };
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        // Another length from the same start: slot 1 stays.
        assert!(spans.note(3, at, at + 0xb000, true).is_empty());
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [1, 2, 3]);
        assert_eq!(spans.by_start.get(&at).map(|s| s.0), Some(at + 0x2c000));
        // Either written again: nothing is stale.
        assert!(spans.note(3, at, at + 0xb000, true).is_empty());
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert_eq!(spans.slots_at(at), [1, 3]);
        // A start inside the first 4 KiB: both stale, slot 2 not.
        assert_eq!(spans.note(4, at + 0x800, at + 0x1800, true), [1, 3]);
        // A draw's view of another length at the same start joins it.
        assert!(spans.note(5, at + 0x800, at + 0x2000, false).is_empty());
        assert_eq!(spans.by_slot.get(&5), Some(&(at + 0x800)));
        assert_eq!(spans.slots_at(at + 0x800), [4, 5]);
        let mut left = spans.slots_in(0, u64::MAX);
        left.sort_unstable();
        assert_eq!(left, [2, 4, 5]);
    }

    /// `VICTORY_STALE_ON_CHANGE=1`: no clash makes a slot stale here. The
    /// older views' slots stay in their spans and come back as doubted: at
    /// the same start those of the other length (the span ends where the
    /// longer view does, as with `VICTORY_STALE_SAME_START=keep`), at
    /// another start within 4 KiB all of them. A draw's view that clashes
    /// with another start is left out as before.
    #[test]
    fn on_change_doubts_clashing_slots_and_keeps_their_spans() {
        let mut spans = Spans {
            on_change: true,
            ..Default::default()
        };
        let note = |spans: &mut Spans, index, start, end, newer| {
            spans.note_shaped(index, start, end, newer, [0; 4], &|_| false)
        };
        let at = 0x7_0000_0000u64;
        assert_eq!(note(&mut spans, 1, at, at + 0x2c000, true), Clashed::default());
        assert_eq!(note(&mut spans, 2, at + 0x2000, at + 0x2e000, true), Clashed::default());
        // Another length from the same start: slot 1 doubted, not stale.
        let clashed = note(&mut spans, 3, at, at + 0xb000, true);
        assert!(clashed.stale.is_empty());
        assert_eq!(clashed.doubted, [(1, true)]);
        assert_eq!(spans.by_start.get(&at).map(|s| s.0), Some(at + 0x2c000));
        assert_eq!(spans.slots_at(at), [1, 3]);
        // The same view written again: nothing.
        assert_eq!(note(&mut spans, 3, at, at + 0xb000, true), Clashed::default());
        // The longer one written again into its slot: nothing either (a
        // slot written again with its view is passed over).
        assert_eq!(note(&mut spans, 1, at, at + 0x2c000, true), Clashed::default());
        // Another slot with the view of slot 1: slot 3 doubted, slot 1 not.
        assert_eq!(note(&mut spans, 9, at, at + 0x2c000, true).doubted, [(3, true)]);
        // A start inside the first 4 KiB: all three doubted, slot 2 not;
        // every span stays.
        let clashed = note(&mut spans, 4, at + 0x800, at + 0x1800, true);
        assert!(clashed.stale.is_empty());
        assert_eq!(clashed.doubted, [(1, false), (3, false), (9, false)]);
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [1, 2, 3, 4, 9]);
        // A draw's view at another start within 4 KiB is left out.
        assert_eq!(note(&mut spans, 5, at + 0x900, at + 0x2900, false), Clashed::default());
        assert_eq!(spans.by_slot.get(&5), None);
        // A slot forgotten (made null after its memory changed) leaves its
        // span; the others stay.
        spans.forget(1);
        assert_eq!(spans.slots_at(at), [3, 9]);
        assert_eq!(spans.ends.get(&1), None);
    }

    /// With both switches, `VICTORY_STALE_ON_CHANGE=1` is what holds: the
    /// same start is joined as under `keep`, and the other length doubted.
    #[test]
    fn on_change_subsumes_keep_same_start() {
        let mut spans = Spans {
            keep_same_start: true,
            on_change: true,
            ..Default::default()
        };
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        let clashed = spans.note_shaped(3, at, at + 0xb000, true, [0; 4], &|_| false);
        assert!(clashed.stale.is_empty());
        assert_eq!(clashed.doubted, [(1, true)]);
        let clashed = spans.note_shaped(4, at + 0x800, at + 0x1800, true, [0; 4], &|_| false);
        assert!(clashed.stale.is_empty());
        assert_eq!(clashed.doubted, [(1, false), (3, false)]);
    }

    /// A doubted slot stays while a look finds its first block as at its
    /// upload (or the first look) and no less of it mapped, looked at less
    /// and less often; a changed block, less mapped, or nothing mapped makes
    /// it null.
    #[test]
    fn a_doubted_slot_goes_only_when_its_memory_changes() {
        fn look(mut doubt: Doubt, head: u64, mapped: u64, frame: u64) -> Verdict {
            doubt.judge(head, mapped, frame)
        }
        let (key, at, len) = (7u64 << 32 | 3, 0x7_0000_0000u64, 0x2c000u64);
        // Nothing known: the first look is what later ones compare with.
        let mut doubt = Doubt::new(key, at, len, None, 10);
        assert_eq!(doubt.due, 10);
        assert_eq!(doubt.judge(0x51, 0x2c000, 10), Verdict::Kept);
        assert_eq!((doubt.head, doubt.mapped, doubt.due), (0x51, 0x2c000, 14));
        assert_eq!(doubt.judge(0x51, 0x2c000, 14), Verdict::Kept);
        assert_eq!(doubt.due, 22);
        // More of it mapped (levels arriving): still kept, and that is what
        // counts from now on.
        assert_eq!(doubt.judge(0x51, 0x2c000 + 0x10000, 22), Verdict::Kept);
        assert_eq!(doubt.mapped, 0x3c000);
        // Looked at less often, at most every 128 frames.
        let mut frame = 22;
        for _ in 0..20 {
            frame = doubt.due;
            assert_eq!(doubt.judge(0x51, 0x3c000, frame), Verdict::Kept);
            assert!(doubt.due - frame <= DOUBT_FRAMES_MOST);
        }
        assert_eq!(doubt.due - frame, DOUBT_FRAMES_MOST);
        // Its first block written: null.
        assert_eq!(look(doubt, 0x53, 0x3c000, frame), Verdict::Written);
        // Less of it mapped, or none: null.
        assert_eq!(look(doubt, 0x51, 0x2c000, frame), Verdict::Unmapped);
        assert_eq!(look(doubt, 0x51, 0, frame), Verdict::Unmapped);
        // A print from its upload: the first look compares with that (the
        // newer texture may have been written before the clash).
        let mut doubt = Doubt::new(key, at, len, Some(0x51), 30);
        assert_eq!(look(doubt, 0x53, 0x2c000, 30), Verdict::Written);
        assert_eq!(doubt.judge(0x51, 0x2c000, 30), Verdict::Kept);
        // A block that reads zero at the first look, written later: a
        // fill, kept (and queued again by the heap); a change after that is
        // a write.
        let mut doubt = Doubt::new(key, at, len, None, 40);
        assert_eq!(doubt.judge(HEAD_BLANK, 0x2c000, 40), Verdict::Kept);
        assert_eq!(doubt.judge(0x51, 0x2c000, 44), Verdict::Filled);
        assert_eq!(doubt.head, 0x51);
        assert_eq!(doubt.judge(0x51, 0x2c000, 48), Verdict::Kept);
        assert_eq!(look(doubt, 0x53, 0x2c000, 52), Verdict::Written);
        // Filled, then blank again: written (or let go).
        assert_eq!(look(doubt, HEAD_BLANK, 0x2c000, 52), Verdict::Written);
    }

    /// An upload put off for pending pages (`VICTORY_UPLOAD_WAIT_PENDING=1`)
    /// is looked at again after 1, 2, 4 frames, then every 4.
    #[test]
    fn a_short_retry_waits_at_most_its_frames() {
        let mut queue = TextureQueue::default();
        queue.written(1, 0, 0, false);
        let write = queue.slots[&1].write;
        let mut frame = 10;
        for wait in [1, 2, 4, 4, 4] {
            queue.later(1, write, frame, 4);
            assert_eq!(queue.slots[&1].due, frame + wait);
            frame += wait;
        }
    }

    /// A slot written with another texture leaves its old span; the same
    /// view written again changes nothing.
    #[test]
    fn a_slot_rewritten_moves_to_its_new_span() {
        let mut spans = Spans::default();
        assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
        assert!(spans.note(2, 0x12000, 0x3e000, true).is_empty());
        assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
        assert_eq!(spans.slots_in(0x10000, 0x10001), [1]);
        // Slot 1 now views a texture far away.
        assert!(spans.note(1, 0x90000, 0x91000, true).is_empty());
        assert_eq!(spans.slots_in(0x10000, 0x10001), [] as [u32; 0]);
        assert_eq!(spans.slots_in(0x12000, 0x12001), [2]);
        assert_eq!(spans.slots_in(0x90000, 0x90001), [1]);
        spans.forget(1);
        spans.forget(2);
        assert!(spans.by_start.is_empty() && spans.by_slot.is_empty());
    }

    /// Memory the runtime maps, unmaps or writes names the textures that
    /// are there: among packed neighbours the one whose held levels the
    /// range lies in (it ends where the next one starts), and the ones
    /// that start inside the range.
    #[test]
    fn memory_changed_under_packed_neighbours_names_the_ones_there() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
        // Inside the first one's held levels.
        assert_eq!(spans.slots_in(at + 0x1000, at + 0x2000), [1]);
        // Inside the second's: not the first, which ends where it starts.
        assert_eq!(spans.slots_in(at + 0x3000, at + 0x4000), [2]);
        // Past the last start: the last one.
        assert_eq!(spans.slots_in(at + 0x20000, at + 0x21000), [3]);
        // A range over all of them.
        assert_eq!(spans.slots_in(at, at + 0x8000), [1, 2, 3]);
        // Past the end of all: none.
        assert_eq!(spans.slots_in(at + 0x32000, at + 0x33000), [] as [u32; 0]);
    }

    /// A write names the textures that hold its bytes: the one that
    /// starts where the write starts, not the neighbour before it, whose
    /// held levels end there.
    #[test]
    fn a_write_at_the_start_of_a_packed_texture_names_it_alone() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
        // A request that fills the second texture's held levels.
        assert_eq!(spans.slots_in(at + 0x2000, at + 0x6000), [1, 2]);
        assert_eq!(spans.slots_holding(at + 0x2000, at + 0x6000), [2]);
        // From inside the first one's held levels on: both.
        assert_eq!(spans.slots_holding(at + 0x1000, at + 0x3000), [1, 2]);
        // A whole 64 KiB page: every texture that starts in it.
        assert_eq!(spans.slots_holding(at, at + 0x10000), [1, 2, 3]);
        // Past the last start, the last one; past all, or no bytes, none.
        assert_eq!(spans.slots_holding(at + 0x20000, at + 0x21000), [3]);
        assert_eq!(
            spans.slots_holding(at + 0x32000, at + 0x33000),
            [] as [u32; 0]
        );
        assert_eq!(
            spans.slots_holding(at + 0x2000, at + 0x2000),
            [] as [u32; 0]
        );
    }

    /// Content written under a placed texture: a slot waiting for its first
    /// upload is left alone, one uploaded before is due again.
    #[test]
    fn content_written_under_an_uploaded_texture_slot_makes_it_due() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let slots = |at: u64| -> Vec<u32> {
            heap.texture_slots_due(at, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        // 64x64 BC7, one mip, at an address no test and no title uses.
        let at = 0x7fed_0000_0000u64;
        let mut desc = [0u32; 16];
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        let view = View::Placed(
            false,
            [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
            desc,
        );
        assert!(heap.note_buffer(1, Some(&view), false).is_empty());
        let written = [(at, at + 0x1000)];
        // Waiting for its first upload: nothing done.
        assert_eq!(heap.written_slots(written.into_iter(), 50), 0);
        let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
        assert_eq!(queued, 1);
        heap.texture_slot_done(1, write, None);
        assert_eq!(slots(u64::MAX), []);
        // Uploaded and out of the queue. Memory elsewhere: nothing.
        assert_eq!(
            heap.written_slots([(at + 0x10_0000, at + 0x10_1000)].into_iter(), 60),
            0
        );
        // Under it: due again.
        assert_eq!(heap.written_slots(written.into_iter(), 60), 1);
        assert_eq!(slots(u64::MAX), [1]);
    }

    /// Memory the runtime maps under a slot's texture makes the slot due
    /// again from the next frame; a stale slot leaves the queue.
    #[test]
    fn remapped_memory_makes_its_texture_slots_due() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let slots = |at: u64| -> Vec<u32> {
            heap.texture_slots_due(at, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        // 64x64 BC7, one mip, at an address no test and no title uses.
        let at = 0x7fee_0000_0000u64;
        let view = |address: u64, width: u32| {
            let mut desc = [0u32; 16];
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(
                false,
                [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
                desc,
            )
        };
        let len = crate::resource::placed_bytes(&[
            3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0,
        ])
        .unwrap();
        assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
        let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
        assert_eq!(queued, 1);
        heap.texture_slot_done(1, write, None);
        assert_eq!(slots(u64::MAX), []);
        // Memory elsewhere: nothing. Under the texture: due from the next frame.
        remapped((at + 2 * len) as usize, 0x1000);
        remapped(at as usize, 0x1000);
        assert_eq!(heap.texture_slots_remapped(50), 1);
        assert_eq!(slots(50), []);
        assert_eq!(slots(51), [1]);
        // A wider texture written at the same address: slot 1 is stale.
        assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
        assert_eq!(slots(u64::MAX), [2]);
    }

    /// A write of no placed texture view forgets the slot in the spans
    /// whether it goes by their lock or not (`spans_quick`): slots that are
    /// in them stay marked, also one another's view made stale.
    #[test]
    fn writes_of_other_views_leave_the_spans_as_under_their_lock() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let marked = |slot: u32| heap.spanned.all(u64::MAX).contains(&slot);
        let at = 0x7fed_0000_0000u64;
        let view = |address: u64, width: u32| {
            let mut desc = [0u32; 16];
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(
                false,
                [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
                desc,
            )
        };
        assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
        assert!(marked(1) && !marked(2));
        // Slot 1 made stale by slot 2: out of `by_slot`, still in `first`.
        assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
        assert!(marked(1) && marked(2));
        assert!(heap.placed.lock().unwrap().first.contains_key(&1));
        // Written with no view: forgotten, under the lock, and unmarked.
        assert!(heap.note_buffer(1, None, false).is_empty());
        assert!(!marked(1) && !heap.placed.lock().unwrap().first.contains_key(&1));
        // A slot never in the spans: nothing there to change.
        assert!(heap.note_buffer(3, None, false).is_empty());
        assert!(heap.note_buffer(2, None, false).is_empty());
        let spans = heap.placed.lock().unwrap();
        assert!(spans.by_slot.is_empty() && spans.by_start.is_empty() && spans.first.is_empty());
        assert!(heap.spanned.all(u64::MAX).is_empty());
    }

    #[test]
    fn a_set_of_slots_holds_what_was_put_in() {
        let set = Slots::new(200);
        for slot in [199, 0, 64, 63, 130, 64] {
            set.put(slot);
        }
        assert_eq!(set.all(u64::MAX), [0, 63, 64, 130, 199]);
        assert_eq!(set.part::<2>(0), [0, 64, 130]);
        assert!(set.remove(64) && !set.remove(64) && !set.remove(5));
        assert_eq!(set.take(), [0, 63, 130, 199]);
        assert!(set.take().is_empty());
    }

    #[test]
    fn spread_scan_visits_each_live_slot_in_its_original_part() {
        let set = Slots::new(201);
        let live: Vec<u32> = (0..201).filter(|slot| slot % 5 != 2).collect();
        for &slot in &live {
            set.put(slot);
        }
        for part in 0..16 {
            let expected: Vec<_> = live
                .iter()
                .copied()
                .filter(|slot| slot % 16 == part)
                .collect();
            assert_eq!(set.part::<16>(part), expected);
        }
        assert!(set.part::<16>(16).is_empty());
        assert_eq!(set.take(), live);
    }

    /// A slot a draw read through a table leaves the queue; the title's
    /// next write of it waits for its draw, and is due after the grace
    /// frames if none reads it.
    #[test]
    fn slots_read_through_tables_leave_the_texture_queue() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let frame = 100;
        let slots = |at: u64| -> Vec<u32> {
            heap.texture_slots_due(at, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        let texture = View::Placed(
            false,
            [3, 0, 0, 0, 4, 0, 4, 0x1_0001, 28, 1, 0, 0x105, 0, 0],
            [0; 16],
        );
        assert!(is_texture_view(&texture));
        heap.queue_texture(2, true, false, frame);
        heap.queue_texture(3, true, false, frame);
        assert_eq!(slots(frame), [3, 2]);
        heap.tabled_in(3, true, frame);
        assert_eq!(slots(frame), [2]);
        // Made in place by the draw that read it: still out.
        heap.queue_texture(3, true, true, frame);
        assert_eq!(slots(frame), [2]);
        // Written again in the next frame: due once the grace frames have
        // passed without a draw that reads it.
        heap.queue_texture(3, true, false, frame + 1);
        assert_eq!(slots(frame + TABLED_GRACE), [2]);
        assert_eq!(slots(frame + 1 + TABLED_GRACE), [3, 2]);
        // The draw comes after all: out again.
        heap.tabled_in(3, true, frame + 1);
        assert_eq!(slots(u64::MAX), [2]);
        // A slot of a table no draw read stays queued; its next write waits.
        heap.tabled_in(2, false, frame + 1);
        assert_eq!(slots(frame + 1), [2]);
        heap.queue_texture(2, true, false, frame + 2);
        assert_eq!(slots(frame + 2), []);
        // Long after the last table, a write is due at once.
        heap.queue_texture(2, true, false, frame + 3 + TABLED_FRAMES);
        assert_eq!(slots(frame + 3 + TABLED_FRAMES), [2]);
    }

    /// Slots waiting for a texture object's host copy go first in the
    /// texture pass, held back or not, while they wait; one made is not.
    #[test]
    fn waiting_slots_go_first_in_the_texture_pass() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        if std::env::var_os("VICTORY_WAITING_FIRST").is_some() {
            return;
        }
        let frame = 100;
        for index in [2, 3, 5] {
            heap.queue_texture(index, true, false, frame);
        }
        let order = |at: u64| -> Vec<u32> {
            heap.texture_slots_wanted(at, 8, &[])
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        let sorted = |mut v: Vec<u32>| {
            v.sort_unstable();
            v
        };
        assert_eq!(sorted(order(frame)), [2, 3, 5]);
        // 2 waits, and was held back for lack of room.
        let write = heap.textures.lock().unwrap().slots[&2].write;
        heap.texture_slot_held(2, write);
        assert_eq!(sorted(order(frame)), [3, 5]);
        heap.waits.put(2);
        heap.waits_first.lock().unwrap().push(2);
        let first = order(frame);
        assert_eq!(first[0], 2);
        assert_eq!(sorted(first), [2, 3, 5]);
        // Noted once: the next pass serves it in the queue's own order, as
        // due as before it was held.
        assert_eq!(sorted(order(frame)), [2, 3, 5]);
        // A slot no longer waiting is not put first.
        heap.waits.remove(3);
        heap.waits_first.lock().unwrap().push(3);
        let ordinary = order(frame + 1);
        heap.waits_first.lock().unwrap().push(3);
        assert_eq!(order(frame + 1), ordinary);
    }

    /// A slot kept at rest counts as at rest until its rest for good is
    /// due; a making of the slot takes it out of rest and of the wait.
    #[test]
    fn a_slot_kept_at_rest_rests_until_its_grace_is_over() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let frame = 100;
        heap.queue_texture(4, true, false, frame);
        heap.made.set(4, 7 << 32 | 1);
        assert!(!heap.rests(4, false));
        heap.textures.lock().unwrap().remove(4);
        heap.resting.put(4);
        assert!(heap.rests(4, false));
        assert!(!heap.rests(4, true));
        assert!(heap.slot_deferred(4, 9 << 32 | 1));
        heap.keep(4, None);
        assert!(!heap.resting.has(4));
        assert!(!heap.slot_deferred(4, 9 << 32 | 1));
        heap.waits.put(4);
        heap.waits_since.lock().unwrap().insert(4, frame);
        assert!(heap.slot_deferred(4, 9 << 32 | 1));
        heap.keep(4, None);
        assert!(!heap.waits.has(4));
        assert!(heap.waits_since.lock().unwrap().is_empty());
        // Waiting for the lists sent before a new texture (a Flip).
        let own = (std::ptr::from_ref(&heap) as usize, 4, 9 << 32 | 1);
        NEW_PENDING.lock().unwrap().insert(own);
        assert!(heap.slot_deferred(4, 9 << 32 | 1));
        assert_eq!(heap.slot_wait_why(4, 9 << 32 | 1, 0, true), Some(4));
        NEW_PENDING.lock().unwrap().remove(&own);
        // A record whose view is gone: nothing a remaking could make
        // (best1204m, `told_lawful`); without it, retried as before.
        assert_eq!(heap.slot_wait_why(4, 9 << 32 | 1, 0, false), None);
        assert_eq!(heap.slot_wait_why(4, 9 << 32 | 1, 0, true), Some(5));
    }

    /// A slot that showed nothing of its record is counted made again only
    /// when it views something that is not a neutral texture.
    #[test]
    fn unmade_slots_count_as_made_again_only_from_a_record() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let Some(grey) = neutral(0, GREY).cloned() else {
            return;
        };
        assert!(is_neutral(&grey));
        heap.unmade_mark(6, Unmade::Address0);
        heap.keep(6, Some(grey));
        assert_eq!(
            heap.unmade_why[6].load(std::sync::atomic::Ordering::Relaxed),
            Unmade::Address0 as u8
        );
        let Some(host) = host() else { return };
        // SAFETY: plain resource creation.
        let buffer: ID3D12Resource = unsafe {
            let mut made: Option<ID3D12Resource> = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut made,
                )
                .unwrap();
            made.unwrap()
        };
        assert!(!is_neutral(&buffer));
        let before =
            UNMADE_COUNTS[1][Unmade::Address0 as usize].load(std::sync::atomic::Ordering::Relaxed);
        heap.keep(6, Some(buffer));
        assert_eq!(
            heap.unmade_why[6].load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert!(
            UNMADE_COUNTS[1][Unmade::Address0 as usize].load(std::sync::atomic::Ordering::Relaxed)
                > before
        );
        heap.keep(6, None);
    }

    /// Address-0 placed texture views (no memory yet) of two sizes clash at
    /// start 0 when both are in the spans: the earlier slot is made stale
    /// (null). With `skip_addr0_spans` (rdna2-3 6f22413) they are kept out
    /// of the spans: nothing clashes, a slot of a placed view written again
    /// at address 0 leaves the spans, and real views still clash as before.
    #[test]
    fn address_zero_views_stay_out_of_the_spans() {
        let mut spans = Spans::default();
        assert!(spans.note(1, 0, 0x1_0000, true).is_empty());
        // The bug: noted, they clash.
        assert_eq!(spans.note(2, 0, 0x2_0000, true), [1]);
        let mut desc = [0u32; 16];
        assert_eq!(placed_address(&desc), 0);
        (desc[10], desc[11]) = (0xed00_0000, 0x7f);
        assert_eq!(placed_address(&desc), 0x7f_ed00_0000);
        if std::env::var_os("VICTORY_SKIP_ADDR0_SPANS").is_none() {
            assert!(skip_addr0_spans());
        }
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let marked = |slot: u32| heap.spanned.all(u64::MAX).contains(&slot);
        let view = |address: u64, width: u32| {
            let mut desc = [0u32; 16];
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(
                false,
                [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
                desc,
            )
        };
        let note = |slot: u32, at: u64, width: u32| {
            heap.note_buffer_with(slot, Some(&view(at, width)), false, true)
        };
        let skipped = ADDR0_SPANS[1].load(std::sync::atomic::Ordering::Relaxed);
        assert!(note(1, 0, 64).is_empty() && note(2, 0, 128).is_empty());
        assert!(!marked(1) && !marked(2));
        assert!(ADDR0_SPANS[1].load(std::sync::atomic::Ordering::Relaxed) >= skipped + 2);
        // A slot with memory, written again at address 0: out of the spans.
        let at = 0x7fee_0000_0000u64;
        assert!(note(3, at, 64).is_empty() && marked(3));
        assert!(note(3, 0, 64).is_empty() && !marked(3));
        assert!(!heap.placed.lock().unwrap().by_slot.contains_key(&3));
        // Views with memory clash as before.
        assert!(note(4, at, 64).is_empty());
        assert_eq!(note(5, at, 128), [(4, 0)]);
    }

    /// A told cell's slot not made from its record is told apart by kind:
    /// a placed texture view in the texture queue (the pass makes it) or
    /// out of it, and a placed unordered one (a draw makes it).
    #[test]
    fn told_slots_not_made_are_told_apart_by_kind() {
        if std::env::var_os("VICTORY_TOLD_QUEUED_LAWFUL").is_none() {
            assert!(told_queued_lawful());
        }
        assert_eq!(TOLD_KIND_NAMES.len(), TOLD_KINDS[0].len());
        assert_eq!(TOLD_WAIT_NAMES.len(), TOLD_UNLAWFUL);
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let mut desc = [0u32; 16];
        (desc[10], desc[11]) = (0x0000_0000, 0x7fef);
        let resource = [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0];
        let shader = View::Placed(false, resource, desc);
        let _ = heap.note_buffer_with(1, Some(&shader), false, true);
        assert_eq!(heap.told_kind(1, &shader), TOLD_KIND_QUEUED);
        assert_eq!(heap.told_kind(2, &shader), TOLD_KIND_UNQUEUED);
        assert_eq!(
            heap.told_kind(2, &View::Placed(true, resource, desc)),
            TOLD_KIND_PLACED_UAV
        );
    }

    /// Placed texture views at address 0 are told apart; buffers and
    /// unordered views are not such.
    #[test]
    fn placed_views_at_address_zero_are_told() {
        let mut desc = [0u32; 16];
        let resource = [3, 0, 0, 0, 4, 0, 4, 0x1_0001, 28, 1, 0, 0x105, 0, 0];
        assert!(placed_at_zero(&View::Placed(false, resource, desc)));
        assert!(!placed_at_zero(&View::Placed(true, resource, desc)));
        let mut buffer = resource;
        buffer[0] = 1;
        assert!(!placed_at_zero(&View::Placed(false, buffer, desc)));
        desc[11] = 0x10;
        assert!(!placed_at_zero(&View::Placed(false, resource, desc)));
    }

    /// The switches of best1204l are on (or at their defaults) unless set.
    #[test]
    fn unmade_switches_default_on() {
        if std::env::var_os("VICTORY_REST_KEEP").is_none() {
            assert!(rest_keep());
        }
        if std::env::var_os("VICTORY_REST_GRACE").is_none() {
            assert_eq!(rest_grace(), 16);
        }
        if std::env::var_os("VICTORY_GONE_KEEP_MS").is_none() {
            assert_eq!(gone_keep_ms(), 2000);
        }
    }

    #[test]
    fn dynamic_slots_are_held_until_released() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        let a = heap.dynamic(heap.dynamic - 100).unwrap();
        let b = heap.dynamic(60).unwrap();
        assert_eq!((a, b), (4, 4 + heap.dynamic - 100));
        // 40 left at the end: 50 do not fit until something is given back.
        assert_eq!(heap.dynamic(50), None);
        heap.release(a, 50);
        assert_eq!(heap.dynamic(50), Some(4));
        assert_eq!(heap.dynamic(40), Some(4 + heap.dynamic - 40));
    }

    #[test]
    fn dynamic_search_can_find_a_run_across_the_cursor() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("no host descriptor heap; skipped");
            return;
        };
        let first = heap.dynamic(1).unwrap();
        let left = heap.dynamic(2).unwrap();
        let right = heap.dynamic(2).unwrap();
        let rest = heap.dynamic(heap.dynamic - 5).unwrap();
        assert_eq!((first, left, right, rest), (4, 5, 7, 9));

        // Reallocating the left half puts the cursor back in the middle.
        heap.release(left, 2);
        assert_eq!(heap.dynamic(2), Some(left));
        heap.release(left, 2);
        heap.release(right, 2);
        assert_eq!(heap.dynamic(4), Some(left));
        assert_eq!(heap.dynamic(1), None);

        // A free slot at each physical end does not form a two-slot range.
        heap.release(first, 1);
        let last = first + heap.dynamic - 1;
        heap.release(last, 1);
        assert_eq!(heap.dynamic(2), None);
    }
}
