//! What of ours stands behind "the PC's memory shared with the card"
//! (`VICTORY_SHARED_LEDGER=1`; off by default). Counters only: nothing is
//! freed, kept or placed differently.
//!
//! The system's figure (`Host::video_memory_groups`, the non-local group)
//! is, under vkd3d on RADV, every allocation of the process asked for in
//! the driver's system-memory domain (GTT). In play it climbs from the
//! title's own memory (some 9.6 GB) to its budget (15 GB), and nothing in
//! the log says what the rest is. With the switch one line goes with the
//! "video memory as the system counts it" line: the command allocators
//! alive, the buffers of ours alive in memory the processor maps, by who
//! makes them, and what of the system's figure is left unnamed.
//!
//! Which buffers count. Those whose D3D12 heap vkd3d gives a Vulkan memory
//! type that is not the card's own (`vkd3d_select_memory_flags`), which RADV
//! places in GTT:
//! - read-back heaps and custom heaps with write-back pages (host-visible,
//!   cached): always the PC's memory;
//! - custom heaps with write-combined pages, unless the pool asked for is L1
//!   (the card's): the PC's memory;
//! - upload heaps: host-visible on the card while vkd3d's limit of such
//!   memory is not used up, the PC's memory past it. Which of the two a
//!   buffer got is not known here: they are counted, and said apart.
//!
//! Default heaps (the card's) are not counted: the hardware RT build memory
//! of both lease pools is such. What vkd3d and the driver keep for themselves
//! (command buffers, descriptor memory, the rounding of its chunks) cannot
//! be seen from here and is in the unnamed rest.
//!
//! A buffer counts from where it is made until its last reference goes,
//! whoever lets it go: it carries a private interface of ours whose release
//! takes it off (as `crate::book` and the texture blocks do). So what waits
//! retired ([`super::retire`]) still counts, and is said beside.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::AtomicU64;

use windows::core::{GUID, HRESULT, IUnknown};

use super::*;

/// Whether the ledger is kept (`VICTORY_SHARED_LEDGER=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_SHARED_LEDGER"))
}

/// Who makes a buffer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Maker {
    /// `Host::texture_staging`.
    Staging,
    /// `Host::upload_buffer`: list scratch, the lists' other uploads, what
    /// submissions send up, records tables and the rest.
    Upload,
    /// `Host::read_back_buffer`.
    ReadBack,
    /// `Host::shared_buffer`: host copies of title memory and the like.
    Shared,
    /// Hardware RT buffers on a processor's heap (`RangeKind::Cpu`).
    RtCpu,
    /// Hardware RT remap tables (`RangeKind::Table`).
    RtTable,
    /// Hardware RT marks (`RangeKind::Marks`).
    RtMarks,
    /// Hardware RT build memory, both lease pools (`RangeKind::Lease`,
    /// `RangeKind::LeaseInputs`).
    RtBuild,
}

const MAKERS: usize = 8;

impl Maker {
    /// The maker of a buffer noted for a page fault's address
    /// ([`super::range_made`]), if it is of a kind that may be in memory the
    /// processor maps.
    fn of(kind: RangeKind) -> Option<Maker> {
        Some(match kind {
            RangeKind::Cpu => Maker::RtCpu,
            RangeKind::Table => Maker::RtTable,
            RangeKind::Marks => Maker::RtMarks,
            RangeKind::Lease | RangeKind::LeaseInputs => Maker::RtBuild,
            _ => return None,
        })
    }
}

/// Where vkd3d puts a heap the processor maps (the module's text).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Heap {
    Upload,
    ReadBack,
    WriteBack,
    WriteCombined,
}

const HEAPS: usize = 4;

/// The kind of a heap with `props`, if a buffer in it may be in the PC's
/// memory.
fn heap_of(props: &D3D12_HEAP_PROPERTIES) -> Option<Heap> {
    match props.Type {
        D3D12_HEAP_TYPE_UPLOAD => Some(Heap::Upload),
        D3D12_HEAP_TYPE_READBACK => Some(Heap::ReadBack),
        D3D12_HEAP_TYPE_CUSTOM => match props.CPUPageProperty {
            D3D12_CPU_PAGE_PROPERTY_WRITE_BACK => Some(Heap::WriteBack),
            D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE if props.MemoryPoolPreference != D3D12_MEMORY_POOL_L1 => {
                Some(Heap::WriteCombined)
            }
            _ => None,
        },
        _ => None,
    }
}

/// Bytes alive by maker and heap, and buffers alive by maker.
pub(crate) struct Ledger {
    bytes: [[AtomicU64; HEAPS]; MAKERS],
    buffers: [AtomicU64; MAKERS],
}

impl Ledger {
    pub(crate) const fn new() -> Ledger {
        Ledger {
            bytes: [const { [const { AtomicU64::new(0) }; HEAPS] }; MAKERS],
            buffers: [const { AtomicU64::new(0) }; MAKERS],
        }
    }

    fn add(&self, maker: Maker, heap: Heap, bytes: u64) {
        self.bytes[maker as usize][heap as usize].fetch_add(bytes, Ordering::Relaxed);
        self.buffers[maker as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn remove(&self, maker: Maker, heap: Heap, bytes: u64) {
        self.bytes[maker as usize][heap as usize].fetch_sub(bytes, Ordering::Relaxed);
        self.buffers[maker as usize].fetch_sub(1, Ordering::Relaxed);
    }

    /// Bytes alive of `maker`'s.
    fn of(&self, maker: Maker) -> u64 {
        self.bytes[maker as usize].iter().map(|b| b.load(Ordering::Relaxed)).sum()
    }

    /// Bytes alive in heaps of kind `heap`.
    fn in_heap(&self, heap: Heap) -> u64 {
        self.bytes.iter().map(|m| m[heap as usize].load(Ordering::Relaxed)).sum()
    }

    /// Bytes and buffers alive in all.
    fn sum(&self) -> (u64, u64) {
        (
            self.bytes.iter().flatten().map(|b| b.load(Ordering::Relaxed)).sum(),
            self.buffers.iter().map(|b| b.load(Ordering::Relaxed)).sum(),
        )
    }
}

static LIVE: Ledger = Ledger::new();

/// What a counted buffer carries: its release takes the buffer off its
/// ledger (a COM object: three methods and a reference count).
#[repr(C)]
struct Notice {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    ledger: &'static Ledger,
    maker: Maker,
    heap: Heap,
    bytes: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static NOTICE: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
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
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Notice>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Notice>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Notice>());
            gone.ledger.remove(gone.maker, gone.heap, gone.bytes);
        }
        left
    }
}

/// `bytes` of `maker`'s in `heap` on `ledger`, until the last reference to
/// what is returned goes.
fn notice(ledger: &'static Ledger, maker: Maker, heap: Heap, bytes: u64) -> IUnknown {
    ledger.add(maker, heap, bytes);
    let made = Box::into_raw(Box::new(Notice {
        methods: &NOTICE.0,
        references: AtomicU32::new(1),
        ledger,
        maker,
        heap,
        bytes,
    }));
    // SAFETY: a COM object of ours with one reference, which the result owns.
    unsafe { IUnknown::from_raw(made.cast()) }
}

const KEY: GUID = GUID::from_u128(0x8d3b61c2_47fa_4e0d_b6a9_1c5e92f07a34);

/// Counts `buffer` as `maker`'s on `ledger` while it lives, if its heap is
/// one the processor maps. (Noted again, the buffer drops the older notice:
/// counted once, as the last maker's.)
fn track(ledger: &'static Ledger, maker: Maker, buffer: &ID3D12Resource) {
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: plain queries of a live resource.
    let desc = unsafe {
        if buffer.GetHeapProperties(Some(&mut props), None).is_err() {
            return;
        }
        buffer.GetDesc()
    };
    let Some(heap) = heap_of(&props) else {
        return;
    };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER {
        return;
    }
    let notice = notice(ledger, maker, heap, desc.Width);
    // SAFETY: a live resource; it takes its own reference. (Refused, ours
    // below is the last and the buffer is taken off again.)
    let _ = unsafe { buffer.SetPrivateDataInterface(&KEY, &notice) };
}

/// `buffer` was made by `maker`.
pub(crate) fn made(maker: Maker, buffer: &ID3D12Resource) {
    if on() {
        track(&LIVE, maker, buffer);
    }
}

/// `buffer` was noted as of `kind` ([`super::range_made`]).
pub(super) fn made_kind(kind: RangeKind, buffer: &ID3D12Resource) {
    if on()
        && let Some(maker) = Maker::of(kind)
    {
        track(&LIVE, maker, buffer);
    }
}

/// The bytes `resource` is counted with, if it is.
fn counted(resource: &ID3D12Resource) -> Option<u64> {
    let mut object: *mut c_void = std::ptr::null_mut();
    let mut size = size_of::<*mut c_void>() as u32;
    // SAFETY: a live resource; what it answers under our key is a notice of
    // ours with a reference for us, given back here.
    unsafe {
        resource.GetPrivateData(&KEY, &mut size, Some((&raw mut object).cast())).ok()?;
        if object.is_null() {
            return None;
        }
        let bytes = (*object.cast::<Notice>()).bytes;
        release(object);
        Some(bytes)
    }
}

// ---------------------------------------------------------------------------
// Host lists and their allocators
// ---------------------------------------------------------------------------

/// A host list alive: when it was last reset (made, before the first) and
/// when its allocator was made ([`super::now_ms`]).
#[derive(Clone, Copy)]
struct Seen {
    reset: u64,
    allocator: u64,
}

static SEEN: Mutex<Option<HashMap<u64, Seen>>> = Mutex::new(None);

fn seen<T>(f: impl FnOnce(&mut HashMap<u64, Seen>) -> T) -> T {
    f(SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new))
}

/// Host list `id` was made, with its allocator.
pub(super) fn list_made(id: u64) {
    if on() {
        let now = now_ms();
        seen(|s| s.insert(id, Seen { reset: now, allocator: now }));
    }
}

/// Host list `id` was reset; its allocator was made at `allocator`.
pub(super) fn list_reset(id: u64, allocator: u64) {
    if on() {
        let reset = now_ms();
        seen(|s| s.insert(id, Seen { reset, allocator }));
    }
}

/// Host list `id` is gone.
pub(super) fn list_gone(id: u64) {
    if on() {
        seen(|s| s.remove(&id));
    }
}

/// Of `lists` at `now`: how many were not reset for over `stale` ms, the
/// longest any was not reset, and the age of the oldest allocator (ms).
fn lists_summary(lists: impl Iterator<Item = Seen>, now: u64, stale: u64) -> (u64, u64, u64) {
    lists.fold((0, 0, 0), |(n, longest, oldest), l| {
        let idle = now.saturating_sub(l.reset);
        (n + u64::from(idle > stale), longest.max(idle), oldest.max(now.saturating_sub(l.allocator)))
    })
}

// ---------------------------------------------------------------------------
// What waits retired
// ---------------------------------------------------------------------------

/// Of the objects retired and not yet dropped: all, the command allocators
/// among them, the counted buffers among them and their bytes, and the
/// lowest submission number any waits for.
#[derive(Default, Debug, PartialEq, Eq)]
struct Waiting {
    objects: u64,
    allocators: u64,
    buffers: u64,
    bytes: u64,
    oldest: Option<u64>,
}

/// Adds one part of the retired to `w`. (A buffer held inside another
/// object, a send buffer's holder say, is not seen: it is among the objects
/// of unknown size, and still in the makers' sums.)
fn waiting_in(part: &VecDeque<(u64, Retired)>, w: &mut Waiting) {
    for (at, object) in part {
        w.objects += 1;
        w.oldest = Some(w.oldest.map_or(*at, |o| o.min(*at)));
        let resource = match object {
            Retired::Resource(r) => Some(r),
            Retired::Any(any) if any.is::<ID3D12CommandAllocator>() => {
                w.allocators += 1;
                None
            }
            Retired::Any(any) => any.downcast_ref::<ID3D12Resource>(),
        };
        if let Some(bytes) = resource.and_then(counted) {
            w.buffers += 1;
            w.bytes += bytes;
        }
    }
}

// ---------------------------------------------------------------------------
// The line
// ---------------------------------------------------------------------------

/// What of the upload buffers' bytes none of the three holders that count
/// their own (list scratch, the lists' other uploads, what submissions send
/// up) accounts for.
fn other_uploads(uploads: u64, scratch: u64, lists_other: u64, send: u64) -> u64 {
    uploads.saturating_sub(scratch).saturating_sub(lists_other).saturating_sub(send)
}

/// The system's shared memory in use, less title memory in RAM and less
/// ours: below zero when upload buffers counted here are on the card.
fn unnamed(shared_in_use: u64, title_ram: u64, ours: u64) -> i64 {
    shared_in_use as i64 - title_ram as i64 - ours as i64
}

/// The ledger's line, with `shared_in_use` bytes of the PC's memory shared
/// with the card in use as the system counts it.
pub(super) fn line(host: &Host, shared_in_use: u64) -> String {
    let started = crate::clock::Instant::now();
    let now = now_ms();
    let mb = |bytes: u64| bytes >> 20;
    // Allocators.
    let lists = ALIVE[0].load(Ordering::Relaxed);
    let (idle_lists, _) = crate::list::idle_pool();
    // SAFETY: a plain query of our fence.
    let completed = unsafe { host.fence.GetCompletedValue() };
    let (preludes, preludes_idle) = {
        let pool = PRELUDE_POOL.lock().unwrap_or_else(|e| e.into_inner());
        (PRELUDE_POOL_STATS[0].load(Ordering::Relaxed), pool.iter().filter(|p| p.fence <= completed).count())
    };
    let (stale, longest, oldest) = seen(|s| lists_summary(s.values().copied(), now, ALLOCATOR_TRIM * 1000));
    let mut waiting = Waiting::default();
    for part in &RETIRED {
        waiting_in(&part.lock().unwrap_or_else(|e| e.into_inner()), &mut waiting);
    }
    let behind = waiting.oldest.map_or(0, |at| STARTED.load(Ordering::Acquire).saturating_sub(at));
    // Buffers.
    let uploads = LIVE.of(Maker::Upload);
    let scratch = ALIVE[2].load(Ordering::Relaxed);
    let lists_other = ALIVE[7].load(Ordering::Relaxed);
    let send = send::alive_bytes();
    let (ours, buffers) = LIVE.sum();
    let (title_ram, _, _, _) = crate::um::panel_counts();
    let rest = unnamed(shared_in_use, title_ram, ours);
    format!(
        "shared memory ledger (VICTORY_SHARED_LEDGER): command allocators alive: {lists} of host lists ({idle_lists} of \
         those lists idle in the pool), {preludes} of shared preludes ({preludes_idle} of them idle), {} retired and not \
         yet dropped; the oldest list allocator is {} s old; {stale} lists not reset for over {} s (the longest {} s; \
         what they recorded is not counted); our buffers alive in memory the processor maps, by maker: texture staging \
         {} MB, list scratch {} MB, the lists' other uploads {} MB, what submissions send up {} MB, other uploads \
         (records tables and the rest) {} MB, read-backs {} MB, shared buffers (host copies of title memory and the \
         like) {} MB, hardware RT buffers on a processor's heap {} MB, remap tables {} MB, marks {} MB, hardware RT \
         build memory {} MB (both lease pools are the card's own: not counted); in all {} MB in {buffers} buffers: {} MB \
         write-back and {} MB read-back (always the PC's), {} MB write-combined, {} MB upload (the PC's only past \
         vkd3d's limit of upload memory on the card: not told apart); retired and not yet dropped: {} MB of that in {} \
         buffers, among {} objects (the size of the others is not known), the oldest {behind} submissions behind; title \
         memory in RAM {} MB; shared in use {} MB; unnamed {} MB = in use - title memory - ours (vkd3d's and the \
         driver's own memory that we cannot see, command buffers among it, and buffers made outside the makers \
         above); {:.1} ms to count",
        waiting.allocators,
        oldest / 1000,
        ALLOCATOR_TRIM,
        longest / 1000,
        mb(LIVE.of(Maker::Staging)),
        mb(scratch),
        mb(lists_other),
        mb(send),
        mb(other_uploads(uploads, scratch, lists_other, send)),
        mb(LIVE.of(Maker::ReadBack)),
        mb(LIVE.of(Maker::Shared)),
        mb(LIVE.of(Maker::RtCpu)),
        mb(LIVE.of(Maker::RtTable)),
        mb(LIVE.of(Maker::RtMarks)),
        mb(LIVE.of(Maker::RtBuild)),
        mb(ours),
        mb(LIVE.in_heap(Heap::WriteBack)),
        mb(LIVE.in_heap(Heap::ReadBack)),
        mb(LIVE.in_heap(Heap::WriteCombined)),
        mb(LIVE.in_heap(Heap::Upload)),
        mb(waiting.bytes),
        waiting.buffers,
        waiting.objects,
        mb(title_ram),
        mb(shared_in_use),
        rest / (1 << 20),
        started.elapsed().as_secs_f64() * 1e3,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaked() -> &'static Ledger {
        Box::leak(Box::new(Ledger::new()))
    }

    #[test]
    fn a_ledger_adds_and_removes_by_maker_and_heap() {
        let l = Ledger::new();
        l.add(Maker::Staging, Heap::WriteBack, 64 << 20);
        l.add(Maker::Upload, Heap::Upload, 3 << 20);
        l.add(Maker::Upload, Heap::Upload, 1 << 20);
        l.add(Maker::RtCpu, Heap::ReadBack, 4096);
        assert_eq!(l.of(Maker::Staging), 64 << 20);
        assert_eq!(l.of(Maker::Upload), 4 << 20);
        assert_eq!(l.of(Maker::Shared), 0);
        assert_eq!(l.in_heap(Heap::Upload), 4 << 20);
        assert_eq!(l.in_heap(Heap::ReadBack), 4096);
        assert_eq!(l.sum(), ((68 << 20) + 4096, 4));
        l.remove(Maker::Upload, Heap::Upload, 3 << 20);
        assert_eq!((l.of(Maker::Upload), l.in_heap(Heap::Upload)), (1 << 20, 1 << 20));
        l.remove(Maker::Upload, Heap::Upload, 1 << 20);
        l.remove(Maker::Staging, Heap::WriteBack, 64 << 20);
        l.remove(Maker::RtCpu, Heap::ReadBack, 4096);
        assert_eq!(l.sum(), (0, 0));
    }

    #[test]
    fn a_notice_counts_until_its_last_reference_goes() {
        let l = leaked();
        let first = notice(l, Maker::ReadBack, Heap::ReadBack, 4096);
        let other = notice(l, Maker::Shared, Heap::WriteBack, 1 << 20);
        assert_eq!((l.of(Maker::ReadBack), l.of(Maker::Shared)), (4096, 1 << 20));
        // A second holder (as the buffer is, beside the maker's own).
        let second = first.clone();
        let asked: IUnknown = first.cast().unwrap();
        drop(first);
        drop(asked);
        assert_eq!(l.of(Maker::ReadBack), 4096);
        drop(second);
        assert_eq!((l.of(Maker::ReadBack), l.sum()), (0, (1 << 20, 1)));
        drop(other);
        assert_eq!(l.sum(), (0, 0));
    }

    /// On the device: a real buffer counts from its tracking until the last
    /// reference to it goes, and a buffer in the card's own heap never does.
    #[test]
    fn a_tracked_buffer_counts_until_it_is_destroyed() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let l = leaked();
        let back = host.read_back_buffer(8192).unwrap();
        track(l, Maker::ReadBack, &back);
        assert_eq!((l.of(Maker::ReadBack), l.in_heap(Heap::ReadBack), l.sum().1), (8192, 8192, 1));
        // (Counted on its own ledger, not on the one the switch keeps.)
        let second = back.clone();
        drop(back);
        assert_eq!(l.of(Maker::ReadBack), 8192);
        // Noted again as another maker's: once, as the last.
        track(l, Maker::RtCpu, &second);
        assert_eq!((l.of(Maker::ReadBack), l.of(Maker::RtCpu), l.sum()), (0, 8192, (8192, 1)));
        drop(second);
        assert_eq!(l.sum(), (0, 0));
        let card = host.uav_buffer(4096).unwrap();
        track(l, Maker::RtBuild, &card);
        assert_eq!(l.sum(), (0, 0));
    }

    /// On the device: what a counted buffer is counted with is read back
    /// from it (for the retired), and an uncounted one says none.
    #[test]
    fn a_counted_buffer_says_its_bytes() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let l = leaked();
        let back = host.read_back_buffer(4096).unwrap();
        assert_eq!(counted(&back), None);
        track(l, Maker::ReadBack, &back);
        assert_eq!(counted(&back), Some(4096));
        // (Asking leaves the count as it was.)
        assert_eq!(l.sum(), (4096, 1));
        let mut part = VecDeque::new();
        part.push_back((3u64, Retired::Resource(back)));
        let mut w = Waiting::default();
        waiting_in(&part, &mut w);
        assert_eq!(w, Waiting { objects: 1, allocators: 0, buffers: 1, bytes: 4096, oldest: Some(3) });
        drop(part);
        assert_eq!(l.sum(), (0, 0));
    }

    #[test]
    fn heaps_the_processor_maps_are_told_from_the_card_s() {
        let heap = |kind, pages, pool| D3D12_HEAP_PROPERTIES {
            Type: kind,
            CPUPageProperty: pages,
            MemoryPoolPreference: pool,
            ..Default::default()
        };
        let (unknown, l0, l1) = (D3D12_MEMORY_POOL_UNKNOWN, D3D12_MEMORY_POOL_L0, D3D12_MEMORY_POOL_L1);
        let none = D3D12_CPU_PAGE_PROPERTY_UNKNOWN;
        assert_eq!(heap_of(&heap(D3D12_HEAP_TYPE_UPLOAD, none, unknown)), Some(Heap::Upload));
        assert_eq!(heap_of(&heap(D3D12_HEAP_TYPE_READBACK, none, unknown)), Some(Heap::ReadBack));
        assert_eq!(heap_of(&heap(D3D12_HEAP_TYPE_DEFAULT, none, unknown)), None);
        let custom = D3D12_HEAP_TYPE_CUSTOM;
        assert_eq!(heap_of(&heap(custom, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, l0)), Some(Heap::WriteBack));
        assert_eq!(heap_of(&heap(custom, D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE, l0)), Some(Heap::WriteCombined));
        assert_eq!(heap_of(&heap(custom, D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE, l1)), None);
        assert_eq!(heap_of(&heap(custom, D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, l1)), None);
    }

    #[test]
    fn hardware_rt_kinds_have_their_makers_and_the_card_s_none() {
        assert_eq!(Maker::of(RangeKind::Cpu), Some(Maker::RtCpu));
        assert_eq!(Maker::of(RangeKind::Table), Some(Maker::RtTable));
        assert_eq!(Maker::of(RangeKind::Marks), Some(Maker::RtMarks));
        assert_eq!(Maker::of(RangeKind::Lease), Some(Maker::RtBuild));
        assert_eq!(Maker::of(RangeKind::LeaseInputs), Some(Maker::RtBuild));
        for kind in [RangeKind::Card, RangeKind::StructureBlock, RangeKind::Structure, RangeKind::Upload, RangeKind::Title] {
            assert_eq!(Maker::of(kind), None, "{}", kind.name());
        }
    }

    #[test]
    fn the_unnamed_rest_is_what_neither_the_title_nor_we_account_for() {
        // The 15-minute play's end: 15,020 MB in use, 10,112 MB of title memory.
        assert_eq!(unnamed(15_020 << 20, 10_112 << 20, 1_100 << 20), 3_808 << 20);
        // Upload buffers on the card are counted as ours: below zero, not wrapped.
        assert_eq!(unnamed(9_644 << 20, 9_615 << 20, 200 << 20), -(171 << 20));
        assert_eq!(unnamed(0, 0, 0), 0);
    }

    #[test]
    fn other_uploads_are_what_the_three_holders_do_not_count() {
        assert_eq!(other_uploads(1000, 157, 3, 40), 800);
        assert_eq!(other_uploads(200, 157, 0, 43), 0);
        // (The holders' counters are read a moment apart from the ledger's.)
        assert_eq!(other_uploads(100, 157, 0, 0), 0);
    }

    #[test]
    fn lists_not_reset_and_the_oldest_allocator() {
        let lists = [
            Seen { reset: 100_000, allocator: 70_000 },
            Seen { reset: 39_999, allocator: 39_999 },
            Seen { reset: 40_000, allocator: 5_000 },
            Seen { reset: 1_000, allocator: 90_000 },
        ];
        // Over 60 s at 100 s: the ones last reset at 39.999 s and at 1 s.
        assert_eq!(lists_summary(lists.into_iter(), 100_000, 60_000), (2, 99_000, 95_000));
        assert_eq!(lists_summary([].into_iter(), 100_000, 60_000), (0, 0, 0));
    }

    #[test]
    fn what_waits_retired_is_counted_with_the_oldest_number() {
        let mut part = VecDeque::new();
        part.push_back((7u64, Retired::Any(Box::new(1u32))));
        part.push_back((5, Retired::Any(Box::new("held"))));
        part.push_back((9, Retired::Any(Box::new(vec![0u8; 4]))));
        let mut w = Waiting::default();
        waiting_in(&part, &mut w);
        assert_eq!(w, Waiting { objects: 3, allocators: 0, buffers: 0, bytes: 0, oldest: Some(5) });
        // A second part adds to the first.
        let mut next = VecDeque::new();
        next.push_back((2u64, Retired::Any(Box::new(0u8))));
        waiting_in(&next, &mut w);
        assert_eq!((w.objects, w.oldest), (4, Some(2)));
    }
}
