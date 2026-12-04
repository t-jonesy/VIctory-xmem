//! Diagnostics: how long the card works on each compute dispatch, by its own
//! timestamps (`VICTORY_RT_STAMPS=1`, diagnostics builds; for the ray-tracing port
//! (`crate::port_rt`)). A timestamp goes in front of and behind every
//! dispatch the title records (direct and indirect), and the pair is read
//! back some frames later. The sums are kept by pipeline and by kind: a stage
//! of the ray-tracing structure builder, a program that walks the structures
//! (it reads title memory by address), and the others.
//!
//! What a pair measures: from the moment the work ahead of the first stamp
//! was done to the moment the dispatch's was. Work of other queues that runs
//! at the same time is in it; a dispatch that overlaps the one ahead of it is
//! counted from the end of that one. Sums of many dispatches are the card's
//! time on them to within that.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

use super::Host;

/// Pairs of stamps in the ring: they are read long before they come round.
const PAIRS: usize = 1 << 17;

/// What kind of dispatch a pair is of.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Kind {
    /// A stage of the structure builder.
    Builder,
    /// A program that reads title memory by address (walks the structures).
    Walks,
    /// A program with a traversal loop run as a hardware ray query
    /// (`VICTORY_HW_RT=1`), whatever else it reads.
    Lifted,
    /// The host's own structure work for hardware ray tracing: builds,
    /// refits and copies with the copies of their inputs (`crate::hwrt`).
    HostBuild,
    /// Any other compute dispatch.
    Other,
}

impl Kind {
    const ALL: [Kind; 5] = [Kind::Builder, Kind::Walks, Kind::Lifted, Kind::HostBuild, Kind::Other];

    fn name(self) -> &'static str {
        match self {
            Kind::Builder => "the structure builder",
            Kind::Walks => "programs that walk the structures",
            Kind::Lifted => "programs with hardware ray queries",
            Kind::HostBuild => "host structure builds and copies",
            Kind::Other => "other dispatches",
        }
    }
}

/// Which dispatches get stamps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Off,
    /// `VICTORY_RT_STAMPS=1`: every compute dispatch. (Some 3,000 pairs a
    /// frame keep the card from overlapping its work: the frame takes about
    /// twice as long, so only the split is of use.)
    All,
    /// `VICTORY_RT_STAMPS=rt`: the ray-tracing ones only (every kind but
    /// [`Kind::Other`]), a few hundred a frame.
    Rt,
}

fn mode_of(value: Option<&str>) -> Mode {
    match value {
        Some("1") => Mode::All,
        Some("rt") => Mode::Rt,
        _ => Mode::Off,
    }
}

fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("VICTORY_RT_STAMPS").ok().as_deref()))
}

/// Whether a dispatch of `kind` is stamped in `mode`.
fn stamped(mode: Mode, kind: Kind) -> bool {
    match mode {
        Mode::Off => false,
        Mode::All => true,
        Mode::Rt => kind != Kind::Other,
    }
}

struct Ring {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The mapping of `back`: two tick counts a pair.
    data: usize,
    ticks_per_ms: f64,
}

// SAFETY: free-threaded objects, and a mapping read and cleared behind a lock.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

static RING: std::sync::OnceLock<Option<Ring>> = std::sync::OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A pair of stamps asked for and not read yet.
struct Pending {
    pair: usize,
    kind: Kind,
    /// The pipeline (its state object's address) and its name.
    pso: usize,
    frame: u64,
    weight: u64,
}

#[derive(Default)]
struct Sums {
    pending: Vec<Pending>,
    names: HashMap<usize, String>,
    /// By kind: dispatches, ticks.
    kinds: HashMap<Kind, (u64, u64)>,
    /// By pipeline: its kind, dispatches, ticks.
    pipelines: HashMap<usize, (Kind, u64, u64)>,
    /// Pairs never written (their list did not run).
    lost: u64,
}

static SUMS: Mutex<Option<Sums>> = Mutex::new(None);

fn ring() -> Option<&'static Ring> {
    RING.get_or_init(|| {
        let host = super::host()?;
        host.make_rt_ring()
            .inspect_err(|e| tracing::warn!(error = %e, "no stamps around dispatches"))
            .ok()
    })
    .as_ref()
}

impl Host {
    fn make_rt_ring(&self) -> windows::core::Result<Ring> {
        // SAFETY: plain object creation; the mapping holds `PAIRS` pairs.
        unsafe {
            let mut heap: Option<ID3D12QueryHeap> = None;
            self.device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 2 * PAIRS as u32,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let back = self
                .read_back_buffer(16 * PAIRS as u64)
                .ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data))?;
            std::ptr::write_bytes(data.cast::<u8>(), 0, 16 * PAIRS);
            Ok(Ring {
                heap,
                back,
                data: data as usize,
                ticks_per_ms: self.queue.GetTimestampFrequency()? as f64 / 1000.0,
            })
        }
    }
}

/// The first stamp of a dispatch of `kind` about to be recorded into `list`,
/// if its kind is stamped; the pair's place, for [`after`].
pub(crate) fn before(list: &ID3D12GraphicsCommandList, kind: impl FnOnce() -> Kind) -> Option<usize> {
    let mode = mode();
    if mode == Mode::Off || !stamped(mode, kind()) {
        return None;
    }
    start(list)
}

/// Stamps around the host's own structure work recorded into `list` until
/// the scope is dropped (one pair for all of it), under `label`.
pub(crate) fn host_build<'a>(list: &'a ID3D12GraphicsCommandList, label: &'static str) -> Option<Scope<'a>> {
    if !stamped(mode(), Kind::HostBuild) {
        return None;
    }
    start(list).map(|pair| Scope(Some((list, pair, label, 1, Kind::HostBuild)), None))
}

fn start(list: &ID3D12GraphicsCommandList) -> Option<usize> {
    let ring = ring()?;
    let pair = (NEXT.fetch_add(1, Relaxed) as usize) % PAIRS;
    // SAFETY: an open list; the query is inside the heap.
    unsafe { list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * pair as u32) };
    Some(pair)
}

pub(crate) struct Scope<'a>(
    Option<(&'a ID3D12GraphicsCommandList, usize, &'static str, u64, Kind)>,
    #[allow(dead_code)] Option<super::tiles::Scope>,
);

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        if let Some((list, pair, label, weight, kind)) = self.0 {
            after_weighted(
                list,
                Some(pair),
                kind,
                label.as_ptr() as usize,
                label,
                weight,
            );
        }
    }
}

pub(crate) fn port<'a>(
    get: impl FnOnce() -> &'a ID3D12GraphicsCommandList,
    label: &'static str,
) -> Option<Scope<'a>> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let timed =
        *ON.get_or_init(|| std::env::var_os("VICTORY_PORT_TIMES").is_some_and(|v| v == "1"));
    if !timed && !super::tiles::open() {
        return None;
    }
    let list = get();
    let tile = super::tiles::scope(list, label);
    let pair = if timed { start(list) } else { None };
    (pair.is_some() || tile.is_some())
        .then(|| Scope(pair.map(|pair| (list, pair, label, 1, Kind::Other)), tile))
}

pub(crate) fn sample<'a>(
    get: impl FnOnce() -> &'a ID3D12GraphicsCommandList,
    label: &'static str,
) -> Option<Scope<'a>> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_PASS_SAMPLE").is_some_and(|v| v == "1")) {
        return None;
    }
    let mut x = SEQ.fetch_add(1, Relaxed);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    if x >> 59 != 0 {
        return None;
    }
    let list = get();
    start(list).map(|pair| Scope(Some((list, pair, label, 32, Kind::Other)), None))
}

/// The second stamp of the dispatch just recorded, and its pair read back.
pub(crate) fn after(
    list: &ID3D12GraphicsCommandList,
    pair: Option<usize>,
    kind: Kind,
    pso: usize,
    name: &str,
) {
    after_weighted(list, pair, kind, pso, name, 1);
}

fn after_weighted(
    list: &ID3D12GraphicsCommandList,
    pair: Option<usize>,
    kind: Kind,
    pso: usize,
    name: &str,
    weight: u64,
) {
    let (Some(pair), Some(ring)) = (pair, RING.get().and_then(Option::as_ref)) else {
        return;
    };
    // SAFETY: an open list; queries and destination inside heap and buffer
    // (a read-back buffer is always a copy's destination).
    unsafe {
        list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * pair as u32 + 1);
        list.ResolveQueryData(
            &ring.heap,
            D3D12_QUERY_TYPE_TIMESTAMP,
            2 * pair as u32,
            2,
            &ring.back,
            16 * pair as u64,
        );
    }
    let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    let sums = sums.get_or_insert_with(Default::default);
    if !sums.names.contains_key(&pso) {
        sums.names.insert(pso, name.to_owned());
    }
    sums.pending.push(Pending {
        pair,
        weight,
        kind,
        pso,
        frame: crate::frame::current(),
    });
    if sums.pending.len() % 4096 == 0 {
        read(ring, sums, crate::frame::current());
    }
}

/// Reads the pairs of frames that have run.
fn read(ring: &Ring, sums: &mut Sums, now: u64) {
    let pending = std::mem::take(&mut sums.pending);
    for p in pending {
        if p.frame + 3 > now {
            sums.pending.push(p);
            continue;
        }
        // SAFETY: inside the mapping; the card writes whole words.
        let (start, end) = unsafe {
            let at = (ring.data as *mut u64).add(2 * p.pair);
            (at.read_volatile(), at.add(1).read_volatile())
        };
        if start == 0 || end == 0 {
            if p.frame + 30 > now {
                sums.pending.push(p);
            } else {
                sums.lost += 1;
            }
            continue;
        }
        // SAFETY: as above.
        unsafe {
            let at = (ring.data as *mut u64).add(2 * p.pair);
            at.write_volatile(0);
            at.add(1).write_volatile(0);
        }
        let took = end.saturating_sub(start).saturating_mul(p.weight);
        let k = sums.kinds.entry(p.kind).or_default();
        *k = (k.0 + p.weight, k.1 + took);
        let e = sums.pipelines.entry(p.pso).or_insert((p.kind, 0, 0));
        *e = (e.0, e.1 + p.weight, e.2 + took);
    }
}

/// For the frame-rate line: the sums since the last one, per frame.
pub(crate) fn line(frames: f64) {
    let Some(ring) = RING.get().and_then(Option::as_ref) else {
        return;
    };
    let mut guard = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sums) = guard.as_mut() else {
        return;
    };
    read(ring, sums, crate::frame::current());
    let ms = |ticks: u64| ticks as f64 / ring.ticks_per_ms / frames;
    let mut kinds: Vec<String> = Kind::ALL
        .iter()
        .map(|k| {
            let (n, t) = sums.kinds.get(k).copied().unwrap_or_default();
            format!("{} {:.1} ms in {:.0}", k.name(), ms(t), n as f64 / frames)
        })
        .collect();
    kinds.push(format!(
        "{:.1} pairs not written",
        sums.lost as f64 / frames
    ));
    tracing::info!(
        "renderer port RT: the card's time on dispatches per frame, by their own stamps (VICTORY_RT_STAMPS=1, or =rt \
         for the ray-tracing kinds only): {}",
        kinds.join(", ")
    );
    let mut top: Vec<(usize, (Kind, u64, u64))> = sums.pipelines.drain().collect();
    top.sort_unstable_by_key(|(_, (_, _, t))| std::cmp::Reverse(*t));
    for (pso, (kind, n, t)) in top.into_iter().take(12) {
        let name = sums.names.get(&pso).map_or("?", String::as_str);
        tracing::info!(
            "renderer port RT: dispatches by their own stamps per frame: {:.2} ms in {:.1} ({}) {name}",
            ms(t),
            n as f64 / frames,
            kind.name()
        );
    }
    sums.kinds.clear();
    sums.lost = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ray_tracing_mode_stamps_every_kind_but_the_others() {
        assert_eq!(mode_of(None), Mode::Off);
        assert_eq!(mode_of(Some("0")), Mode::Off);
        assert_eq!(mode_of(Some("1")), Mode::All);
        assert_eq!(mode_of(Some("rt")), Mode::Rt);
        for kind in Kind::ALL {
            assert!(!stamped(Mode::Off, kind), "{kind:?} with stamps off");
            assert!(stamped(Mode::All, kind), "{kind:?} with every dispatch stamped");
            assert_eq!(stamped(Mode::Rt, kind), kind != Kind::Other, "{kind:?} in the ray-tracing mode");
        }
    }
}
