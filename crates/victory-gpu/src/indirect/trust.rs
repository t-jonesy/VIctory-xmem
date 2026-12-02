//! Indirect executions run straight from the title's argument records, with
//! no clamp (`VICTORY_INDIRECT_TRUST`, off by default): a measurement of what
//! the clamp ([`super`]) costs, at the risk of a hung card if the title ever
//! asks for a runaway count.
//!
//! What each step of the clamp guards against, and what is kept here:
//!
//! * The count buffer (threads at or past `min(max, count)` do nothing):
//!   `ExecuteIndirect` reads `min(max, count)` records itself. Kept: the
//!   count buffer is handed to it as before.
//! * Draw records of 2^23 vertices or indices an instance or more run empty,
//!   instances are cut to 2^26 vertex instances: slots the title never
//!   filled. Safety only: dropped.
//! * Dispatches: more than [`super::widest`] groups in x or 65,535 in y or z
//!   cut, more than 2^20 in all run empty: D3D12's limits (an AMD card runs
//!   32-bit counts, as the console does). Safety only: dropped.
//! * Mesh records over 65,535 groups (the title leaves all ones in slots it
//!   does not fill) run empty. Safety only: dropped.
//! * Mesh records' second and third counts: with `VICTORY_MESH_ONE_DIM=1`
//!   `(n, 0, 0)` runs as `(n, 1, 1)` (the terrain's own records; nothing is
//!   drawn otherwise): a transformation the result needs, which only a pass
//!   on the card can make. Kept: mesh executions stay clamped while it is
//!   on. Without it the clamp only cuts each to at most 1, which changes
//!   nothing for the title's `(n, 1, 1)` and `(n, 0, 0)` records: dropped.
//! * The list's budget (2^27 vertex instances or threads; records past it
//!   run empty): against lists of garbage records. Safety only: dropped.
//! * The scratch buffer the clamped records go to, its transitions and the
//!   barrier after the clamp: the clamp's own. Dropped, but for what that
//!   barrier also did: it ordered the title's own writes of the records (its
//!   compute passes) before the card's command processor reads them. The
//!   title's barriers on the host wait for shaders only (`crate::waits`), so
//!   that order is kept in one of two ways:
//!   - level 1 (`=1`): a barrier of ours (shader writes before, indirect
//!     argument reads after) where a batch of clamps would have opened: at a
//!     list's first trusted execution, and after a title barrier that waits
//!     for a stage that wrote buffers since the last one.
//!   - level 2 (`=2`): the title's own barriers also make shader writes
//!     readable as indirect arguments, and ours stands only at a list's
//!     first trusted execution and after a buffer copy: none in between.
//!
//! An execution whose arguments cannot be read where they are (not 4-byte
//! aligned, or past the host buffer's end) stays clamped, as every one does
//! without enhanced barriers.
//!
//! `VICTORY_INDIRECT_TRUST_KINDS` (a comma list of `draw`, `indexed`,
//! `dispatch`, `mesh`; all by default) trusts only some kinds, to find one
//! that hangs. `VICTORY_INDIRECT_TRUST_CHECK=N` copies the records of one
//! trusted execution in N (and its count) aside; when the list comes back
//! they are put through the clamp's rules here ([`would_clamp`]) and any
//! record the clamp would have changed is told (perturbs timing: a barrier
//! and a copy per sample).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::*;

/// Off, or how the title's argument writes are ordered before the reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Level {
    Off,
    /// A barrier of ours where a batch of clamps would have opened.
    Lazy,
    /// The title's barriers widened; ours only at a list's start and after
    /// copies.
    Title,
}

fn parse_level(value: Option<&str>) -> Level {
    match value.map(str::trim) {
        Some("1") => Level::Lazy,
        Some("2") => Level::Title,
        _ => Level::Off,
    }
}

/// Kinds (PC numbering) as bits: draw, indexed draw, dispatch, mesh.
fn kind_bit(kind: u32) -> u8 {
    match kind {
        0 => 1,
        1 => 2,
        2 => 4,
        10 => 8,
        _ => 0,
    }
}

fn parse_kinds(value: Option<&str>) -> u8 {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return 15;
    };
    value
        .split(',')
        .map(|k| match k.trim() {
            "draw" => 1,
            "indexed" => 2,
            "dispatch" => 4,
            "mesh" => 8,
            "all" => 15,
            _ => 0,
        })
        .fold(0, |a, b| a | b)
}

fn parse_check(value: Option<&str>) -> u32 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

struct Settings {
    level: Level,
    kinds: u8,
    check: u32,
}

fn settings() -> &'static Settings {
    static SET: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        let set = Settings {
            level: parse_level(var("VICTORY_INDIRECT_TRUST").as_deref()),
            kinds: parse_kinds(var("VICTORY_INDIRECT_TRUST_KINDS").as_deref()),
            check: parse_check(var("VICTORY_INDIRECT_TRUST_CHECK").as_deref()),
        };
        if set.level != Level::Off {
            tracing::info!(
                level = ?set.level,
                kinds = format_args!("{:#06b} (mesh, dispatch, indexed, draw)", set.kinds),
                check_one_in = set.check,
                "indirect executions read the title's records unclamped (VICTORY_INDIRECT_TRUST)"
            );
        }
        set
    })
}

pub(crate) fn level() -> Level {
    settings().level
}

/// Why an execution stays clamped while trust is on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kept {
    /// Its kind is not in `VICTORY_INDIRECT_TRUST_KINDS`.
    Kind = 0,
    /// A mesh record with `VICTORY_MESH_ONE_DIM=1`: `(n, 0, 0)` must become
    /// `(n, 1, 1)`.
    MeshOneDim = 1,
    /// Not 4-byte aligned, or past the host buffer's end.
    Layout = 2,
    /// No enhanced barriers to order the reads with.
    NotPrecise = 3,
}

/// Whether an execution of `kind` may run from the title's records, by
/// kind alone (`one_dim`: `VICTORY_MESH_ONE_DIM=1`).
pub(crate) fn admits_kind(kind: u32, one_dim: bool) -> Result<(), Kept> {
    if kind_bit(kind) & settings().kinds == 0 {
        return Err(Kept::Kind);
    }
    if kind == 10 && one_dim {
        return Err(Kept::MeshOneDim);
    }
    Ok(())
}

/// Whether `ExecuteIndirect` can read `max` records `stride` bytes apart at
/// `offset` of a buffer of `width` bytes, and a count at `count` (an offset
/// in its buffer, and that buffer's width).
pub(crate) fn admits_layout(
    stride: u32,
    max: u32,
    offset: u64,
    width: u64,
    count: Option<(u64, u64)>,
) -> Result<(), Kept> {
    let len = u64::from(stride) * u64::from(max.max(1));
    let fits = |at: u64, len: u64, width: u64| {
        at.is_multiple_of(4) && at.checked_add(len).is_some_and(|end| end <= width)
    };
    if !stride.is_multiple_of(4) || !fits(offset, len, width) {
        return Err(Kept::Layout);
    }
    if let Some((at, width)) = count
        && !fits(at, 4, width)
    {
        return Err(Kept::Layout);
    }
    Ok(())
}

/// Since the last line: trusted executions by kind (draw, indexed,
/// dispatch, mesh), those still clamped by [`Kept`], and our barriers.
static TRUSTED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static KEPT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static BARRIERS: AtomicU64 = AtomicU64::new(0);

fn slot(kind: u32) -> usize {
    match kind {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    }
}

pub(crate) fn trusted(kind: u32) {
    TRUSTED[slot(kind)].fetch_add(1, Relaxed);
}

pub(crate) fn kept(why: Kept) {
    KEPT[why as usize].fetch_add(1, Relaxed);
}

pub(crate) fn barrier_recorded() {
    BARRIERS.fetch_add(1, Relaxed);
}

/// What the clamp would change in one record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Change {
    /// A draw of 2^23 vertices or indices an instance or more: emptied.
    DrawHuge = 0,
    /// A draw's instances cut to 2^26 vertex instances.
    DrawInstances = 1,
    /// A dispatch's group counts cut to the host's limits.
    DispatchCut = 2,
    /// A dispatch of more than 2^20 groups: emptied.
    DispatchHuge = 3,
    /// A mesh record over 65,535 groups: emptied.
    MeshHuge = 4,
    /// A mesh record's second or third count cut (to 1, or set to 1 with
    /// `VICTORY_MESH_ONE_DIM=1`).
    MeshCounts = 5,
}

const CHANGES: [&str; 6] = [
    "draw >= 2^23 vertices emptied",
    "draw instances cut",
    "dispatch counts cut",
    "dispatch > 2^20 groups emptied",
    "mesh > 65535 groups emptied",
    "mesh y/z changed",
];

/// What the clamp ([`super::SOURCE`], [`super::batch::SOURCE`]) does to one
/// record of `kind` (its first three words) with a fresh budget, if
/// anything: the record as clamped, and the first change.
pub(crate) fn would_clamp(
    kind: u32,
    record: [u32; 3],
    widest: u32,
    one_dim: bool,
) -> Option<([u32; 3], Change)> {
    const MOST_DRAW: u32 = 1 << 23;
    const GROUPS: u32 = 1 << 20;
    let mut out = record;
    let mut change = None;
    let mut note = |c: Change| {
        change.get_or_insert(c);
    };
    match kind {
        0 | 1 => {
            if out[0] >= MOST_DRAW {
                out[0] = 0;
                out[1] = 0;
                note(Change::DrawHuge);
            }
            let instances = out[1].min((1u32 << 26) / out[0].max(1));
            if instances != out[1] {
                out[1] = instances;
                note(Change::DrawInstances);
            }
        }
        2 => {
            let cap = [
                if out[0] <= widest { widest } else { 65_535 },
                65_535,
                65_535,
            ];
            let mut g = [0; 3];
            for i in 0..3 {
                g[i] = out[i].min(cap[i]);
            }
            if g != out {
                note(Change::DispatchCut);
            }
            if (g[1] != 0 && g[0] > GROUPS / g[1])
                || (g[2] != 0 && g[0].wrapping_mul(g[1]) > GROUPS / g[2])
            {
                g = [0; 3];
                note(Change::DispatchHuge);
            }
            out = g;
        }
        10 => {
            if out[0] > 65_535 {
                out = [0; 3];
                note(Change::MeshHuge);
            }
            let one = one_dim && out[0] > 0;
            let (y, z) = if one {
                (1, 1)
            } else {
                (out[1].min(1), out[2].min(1))
            };
            if (y, z) != (out[1], out[2]) {
                out[1] = y;
                out[2] = z;
                note(Change::MeshCounts);
            }
        }
        _ => return None,
    }
    change.map(|c| (out, c))
}

/// The sanity check's tallies since the last line: executions sampled,
/// records looked at, mesh records `(n, 0, 0)`-like (a first count with a
/// zero after it), samples that had not landed, and records changed by kind
/// of change.
static CHECKED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static CHANGED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// Since the start: records the clamp would have changed (the first ones
/// are told one by one).
static TOLD: AtomicU64 = AtomicU64::new(0);

/// The records of a sampled execution looked at, at most.
pub(crate) const SAMPLE_RECORDS: u32 = 8;
/// Bytes of a list's sample buffer.
pub(crate) const SAMPLE_BYTES: u64 = 64 << 10;
/// What a sample's words hold until the card has copied over them.
const UNLANDED: u32 = 0xDEAD_BEEF;

/// One sampled execution: where its copy is in the list's sample buffer.
pub(crate) struct Sample {
    kind: u32,
    stride: u32,
    max: u32,
    counted: bool,
    address: u64,
    at: u32,
}

/// A list's sample buffer (in memory the CPU maps) and the samples recorded
/// into it since the list's last reset.
#[derive(Default)]
pub(crate) struct Samples {
    #[cfg(windows)]
    buffer: Option<(ID3D12Resource, usize)>,
    used: u32,
    taken: Vec<Sample>,
}

// SAFETY: the buffer is a free-threaded D3D12 object; the address is its
// mapping, used under the list's lock.
#[cfg(windows)]
unsafe impl Send for Samples {}

/// Whether this trusted execution is one to sample.
pub(crate) fn sample_due() -> bool {
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let every = settings().check;
    every != 0 && SEEN.fetch_add(1, Relaxed).is_multiple_of(u64::from(every))
}

/// Records, in `list` before the execution, copies of its first records
/// (`max` of `kind`, `stride` bytes apart at `src`) and of its count into
/// the list's sample buffer, after a barrier that orders them after every
/// earlier shader write.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn sample(
    list: &crate::host::HostList,
    samples: &std::sync::Mutex<Samples>,
    precise: &ID3D12GraphicsCommandList7,
    (kind, stride, max): (u32, u32, u32),
    address: u64,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
) {
    let mut s = samples.lock().unwrap_or_else(|e| e.into_inner());
    let records = max.clamp(1, SAMPLE_RECORDS);
    let bytes = 4 + stride.min(64) * records;
    if stride > 64 || s.used + bytes > SAMPLE_BYTES as u32 {
        return;
    }
    if s.buffer.is_none() {
        let Some((buffer, data)) = crate::host::host().and_then(|h| h.shared_buffer(SAMPLE_BYTES))
        else {
            return;
        };
        crate::host::name(&buffer, || "indirect trust samples".to_owned());
        s.buffer = Some((buffer, data as usize));
    }
    let Some((buffer, data)) = s.buffer.clone() else {
        return;
    };
    let at = s.used;
    s.used += bytes.next_multiple_of(16);
    // SAFETY: inside the mapped buffer (checked above); the card writes
    // these words only once the list runs, after this.
    unsafe {
        let words = (data as *mut u8).add(at as usize).cast::<u32>();
        for w in 0..(bytes / 4) as usize {
            words.add(w).write_volatile(UNLANDED);
        }
    }
    let barrier = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_COPY,
        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
    };
    // SAFETY: an open list; live buffers, the sample buffer the list's own
    // and kept until it is dropped; the ranges were checked by the caller
    // (`admits_layout`) and above.
    unsafe {
        crate::waits::record(precise, &barrier);
        if let Some((count, offset)) = count {
            list.list
                .CopyBufferRegion(&buffer, u64::from(at), count, offset, 4);
        }
        list.list.CopyBufferRegion(
            &buffer,
            u64::from(at) + 4,
            src.0,
            src.1,
            u64::from(stride * records),
        );
    }
    s.taken.push(Sample {
        kind,
        stride,
        max,
        counted: count.is_some(),
        address,
        at,
    });
}

/// At the list's reset (every submission of it has run): the samples put
/// through the clamp's rules.
#[cfg(windows)]
pub(crate) fn evaluate(samples: &std::sync::Mutex<Samples>) {
    let mut s = samples.lock().unwrap_or_else(|e| e.into_inner());
    let taken = std::mem::take(&mut s.taken);
    s.used = 0;
    let Some((_, data)) = &s.buffer else {
        return;
    };
    let one_dim = super::one_dim();
    let widest = super::widest_here();
    for sample in &taken {
        // SAFETY: inside the mapped buffer, where `sample` put it.
        let word = |i: u32| unsafe {
            (*data as *const u8)
                .add((sample.at + 4 * i) as usize)
                .cast::<u32>()
                .read_volatile()
        };
        let count = if sample.counted { word(0) } else { u32::MAX };
        let records = sample.max.min(count).min(SAMPLE_RECORDS);
        let first = word(1);
        if (sample.counted && count == UNLANDED) || (records > 0 && first == UNLANDED) {
            CHECKED[3].fetch_add(1, Relaxed);
            continue;
        }
        CHECKED[0].fetch_add(1, Relaxed);
        for r in 0..records {
            let base = 1 + r * sample.stride / 4;
            let record = [word(base), word(base + 1), word(base + 2)];
            CHECKED[1].fetch_add(1, Relaxed);
            if sample.kind == 10 && record[0] > 0 && (record[1] == 0 || record[2] == 0) {
                CHECKED[2].fetch_add(1, Relaxed);
            }
            if let Some((clamped, change)) = would_clamp(sample.kind, record, widest, one_dim) {
                CHANGED[change as usize].fetch_add(1, Relaxed);
                if TOLD.fetch_add(1, Relaxed) < 64 {
                    tracing::warn!(
                        kind = sample.kind,
                        address = format_args!("{:#x}", sample.address + u64::from(r * sample.stride)),
                        record = ?record,
                        clamped = ?clamped,
                        change = CHANGES[change as usize],
                        "trusted indirect record the clamp would have changed (VICTORY_INDIRECT_TRUST_CHECK)"
                    );
                }
            }
        }
    }
}

/// With the frame line: trusted and still-clamped executions per second.
pub(crate) fn line(frames: f64) {
    if level() == Level::Off {
        return;
    }
    let t = TRUSTED.each_ref().map(|c| c.swap(0, Relaxed));
    let k = KEPT.each_ref().map(|c| c.swap(0, Relaxed));
    let barriers = BARRIERS.swap(0, Relaxed);
    let per = |n: u64| n as f64 / frames;
    tracing::info!(
        "indirect trust (VICTORY_INDIRECT_TRUST={}): per frame {:.0} trusted ({:.0} draws, {:.0} indexed, {:.0} dispatches, {:.0} mesh), {:.0} still clamped ({:.0} kind not trusted, {:.0} mesh one-dim, {:.0} layout, {:.0} no enhanced barriers), {:.1} trust barriers",
        match level() {
            Level::Title => 2,
            _ => 1,
        },
        per(t.iter().sum()),
        per(t[0]),
        per(t[1]),
        per(t[2]),
        per(t[3]),
        per(k.iter().sum()),
        per(k[0]),
        per(k[1]),
        per(k[2]),
        per(k[3]),
        per(barriers)
    );
    if settings().check == 0 {
        return;
    }
    let c = CHECKED.each_ref().map(|c| c.swap(0, Relaxed));
    let changed = CHANGED.each_ref().map(|c| c.swap(0, Relaxed));
    let told: Vec<String> = changed
        .iter()
        .zip(CHANGES)
        .filter(|(n, _)| **n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
    tracing::info!(
        "indirect trust check: {} executions sampled ({} not landed), {} records, {} would be changed by the clamp{}{}; mesh records (n, 0, 0)-like: {}",
        c[0],
        c[3],
        c[1],
        changed.iter().sum::<u64>(),
        if told.is_empty() { "" } else { ": " },
        told.join(", "),
        c[2]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_kinds_parse() {
        assert_eq!(parse_level(None), Level::Off);
        assert_eq!(parse_level(Some("0")), Level::Off);
        assert_eq!(parse_level(Some("1")), Level::Lazy);
        assert_eq!(parse_level(Some(" 2 ")), Level::Title);
        assert_eq!(parse_kinds(None), 15);
        assert_eq!(parse_kinds(Some("")), 15);
        assert_eq!(parse_kinds(Some("draw,mesh")), 9);
        assert_eq!(parse_kinds(Some("dispatch")), 4);
        assert_eq!(parse_kinds(Some("indexed, draw")), 3);
        assert_eq!(parse_check(Some("16")), 16);
        assert_eq!(parse_check(Some("x")), 0);
    }

    #[test]
    fn layouts_that_execute_indirect_reads_in_place() {
        assert_eq!(admits_layout(16, 1, 0, 16, None), Ok(()));
        assert_eq!(admits_layout(16, 4, 64, 128, None), Ok(()));
        assert_eq!(admits_layout(16, 4, 72, 128, None), Err(Kept::Layout));
        assert_eq!(admits_layout(12, 1, 2, 128, None), Err(Kept::Layout));
        assert_eq!(admits_layout(14, 1, 0, 128, None), Err(Kept::Layout));
        assert_eq!(admits_layout(12, 1, 0, 128, Some((4, 8))), Ok(()));
        assert_eq!(
            admits_layout(12, 1, 0, 128, Some((6, 64))),
            Err(Kept::Layout)
        );
        assert_eq!(
            admits_layout(12, 1, 0, 128, Some((8, 8))),
            Err(Kept::Layout)
        );
        assert_eq!(
            admits_layout(16, u32::MAX, u64::MAX - 8, u64::MAX, None),
            Err(Kept::Layout)
        );
    }

    #[test]
    fn records_the_clamp_leaves_alone() {
        for one_dim in [false, true] {
            assert_eq!(would_clamp(0, [3, 1, 0], 65_535, one_dim), None);
            assert_eq!(would_clamp(1, [36, 200, 7], 65_535, one_dim), None);
            assert_eq!(would_clamp(2, [65_535, 1, 1], 65_535, one_dim), None);
            assert_eq!(would_clamp(2, [67_440, 1, 1], 1 << 20, one_dim), None);
            assert_eq!(would_clamp(10, [748, 1, 1], 65_535, one_dim), None);
            assert_eq!(would_clamp(10, [0, 0, 0], 65_535, one_dim), None);
        }
        // The terrain's (n, 0, 0): left alone without the one-dimensional
        // fix (and drawn as nothing either way), made (n, 1, 1) with it.
        assert_eq!(would_clamp(10, [12, 0, 0], 65_535, false), None);
        assert_eq!(
            would_clamp(10, [12, 0, 0], 65_535, true),
            Some(([12, 1, 1], Change::MeshCounts))
        );
    }

    #[test]
    fn records_the_clamp_changes() {
        assert_eq!(
            would_clamp(0, [1 << 23, 1, 0], 65_535, false),
            Some(([0, 0, 0], Change::DrawHuge))
        );
        assert_eq!(
            would_clamp(1, [1 << 10, 1 << 20, 5], 65_535, false),
            Some(([1 << 10, 1 << 16, 5], Change::DrawInstances))
        );
        assert_eq!(
            would_clamp(2, [67_440, 1, 1], 65_535, false),
            Some(([65_535, 1, 1], Change::DispatchCut))
        );
        assert_eq!(
            would_clamp(2, [2048, 1024, 1], 1 << 20, false),
            Some(([0, 0, 0], Change::DispatchHuge))
        );
        assert_eq!(
            would_clamp(10, [u32::MAX, u32::MAX, u32::MAX], 65_535, false),
            Some(([0, 0, 0], Change::MeshHuge))
        );
        assert_eq!(
            would_clamp(10, [5, 3, 1], 65_535, false),
            Some(([5, 1, 1], Change::MeshCounts))
        );
    }
}
