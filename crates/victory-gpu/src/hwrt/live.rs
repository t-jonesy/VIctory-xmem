//! The switches of hardware ray tracing as live controls (`VICTORY_LIVE`,
//! `crate::live`): each `hw_rt_*` key, while the file sets it, overrides its
//! `VICTORY_HW_RT_*` switch, so one session can be bisected at one spot (the
//! title always loads near the apartment, never at the save). `ab=` turns
//! take these keys as any other. Every change is acted on here and logged:
//! "live: hw_rt_<x> = v, rebuilt N structures (...)".
//!
//! What can change at run time, and how (correctness first: no change may
//! leave a structure, a piece of memory or a map in a state no launch with
//! the switch could reach):
//!
//! - `hw_rt_lift=0` (and `hw_rt=0`, the same: "HW RT off"): every compute
//!   program with lifted queries runs its software-walk twin, translated as
//!   `VICTORY_HW_RT_LIFT=0` translates it (`crate::pipeline`'s
//!   `Shader::twin`, made on demand by the workers; the shader cache shares
//!   it with `LIFT=0` launches). The host structures go on being built, so
//!   that `=1` again finds them as a launch with the switch would. Refused
//!   when the lean builder skipped any title build this session: the walk
//!   would read structures nothing wrote. The lean builder is held off while
//!   the walk runs. `=1` with `VICTORY_HW_RT_LIFT=0` at launch does nothing
//!   (nothing was translated lifted).
//! - `hw_rt_lean_builder`: from the title's next call. Whether a structure
//!   is real is kept with the switch off too (`crate::builder_lean`), so one
//!   turned on again plans as a launch with it would. Structures skipped
//!   before stay unwritten until the title builds them again.
//! - `hw_rt_refit`, `hw_rt_pack`, `hw_rt_demote`, `hw_rt_remap_snapshots`:
//!   decided at each build, update, card point or remap: from the next one.
//!   A structure refitted, moved or demoted before stays as it is (each the
//!   same triangles) until the title writes it again: the host has no
//!   inputs to build again the structures the title does not.
//! - `hw_rt_pool`: the lease pools and the spare blocks of structures keep
//!   spare pieces as the switch says from now; spare pieces past the new
//!   bounds are let go (nobody holds a spare piece).
//! - `hw_rt_reuse`: from the next header; the book of what landed is
//!   cleared at each change (no write is judged against one noted while the
//!   switch was off). Structures dropped before stay dropped.
//! - `hw_rt_freed_gathered`: the gathering only; the gates stay whenever
//!   live controls are on (`super::gathered_on`). `hw_rt_freed_index`: the
//!   five maps are laid out again with the index or without (same entries).
//! - `hw_rt_trace`: the TLAS binding log (diagnostics, no change).
//!
//! Not live: `VICTORY_DRV_RQ_ONE_STACK` is the driver's, read once at its
//! first ray-query compile and folded into its cache key.
//!
//! Also here, for the period-2 flicker (review 1204): which TLAS each lifted
//! program is given frame to frame (S1, always on, cheap), and what the
//! ray-flags probe (`VICTORY_HW_RT_FLAGS_PROBE=1`, S3) noted.

use super::*;
use std::sync::atomic::AtomicU32;

/// Lifted programs run their software-walk twins ([`walk_in_software`]).
static SOFTWARE: AtomicBool = AtomicBool::new(false);

/// Whether the live "lift off" is in effect: every compute program with
/// lifted queries runs its software-walk twin (`crate::pipeline`).
pub(crate) fn walk_in_software() -> bool {
    SOFTWARE.load(Ordering::Relaxed)
}

/// Twins translated (for the log).
static TWINS: AtomicU64 = AtomicU64::new(0);

/// A software-walk twin was translated, with `q` its ray queries (none
/// lifted): the pages its walks read must be shown to the card, as for any
/// program that walks in software. (The lean builder is held off by the
/// switch, not for good as for a program that never lifts.)
pub(crate) fn note_twin(q: &victory_shader::emit::RayQueries) {
    if !requested() {
        return;
    }
    crate::um::lazy::walks_on_title(q.found().saturating_sub(q.lifted()));
    TWINS.fetch_add(1, Ordering::Relaxed);
}

/// What a key is now, for the log: its value, or the environment's.
fn shown(name: &str, effective: bool) -> String {
    match crate::live::knob(name) {
        Some(v) => format!("{v} (now {})", u8::from(effective)),
        None => format!("unset (back to the launch's: {})", u8::from(effective)),
    }
}

/// `crate::live`: the key `name` (an `hw_rt*` one) changed in the file or
/// by a turn.
pub(crate) fn changed(name: &'static str) {
    if !requested() {
        tracing::warn!(name, "live: a hardware RT key without VICTORY_HW_RT=1: nothing to do");
        return;
    }
    // (Frees gathered before are applied first, when there are maps.)
    let _rt = manager_if_made().and_then(|_| rt_activity());
    let line = |effective: bool, rebuilt: usize, what: &str| {
        tracing::info!("live: {name} = {}, rebuilt {rebuilt} structures ({what})", shown(name, effective));
    };
    match name {
        "hw_rt" | "hw_rt_lift" => software(name),
        "hw_rt_lean_builder" => line(
            crate::builder_lean::on(),
            0,
            "from the title's next call; structures skipped before stay unwritten until the title builds them again",
        ),
        "hw_rt_refit" => line(
            blas_refit_enabled(),
            0,
            "from the title's next update; one refitted before stays so until the title writes it again",
        ),
        "hw_rt_pack" => line(pack_on(), 0, "from the next card point; structures moved before stay moved (clones)"),
        "hw_rt_demote" => line(
            demote_on(),
            0,
            "from the next card point and build; structures demoted before stay compact until the title updates them",
        ),
        "hw_rt_remap_snapshots" => line(remap_snapshots_on(), 0, "from the next TLAS remap"),
        "hw_rt_trace" => line(trace_on(), 0, "the TLAS binding log"),
        "hw_rt_freed_gathered" => {
            line(gathering_on(), 0, "frees gathered from the next page-mapping group; the gates stay on")
        }
        "hw_rt_freed_index" => {
            let n = relayout(freed_index_on());
            line(freed_index_on(), 0, &format!("{n} entries of the five maps laid out again"));
        }
        "hw_rt_pool" => {
            let (pieces, blocks) = repool(pool_on());
            line(pool_on(), 0, &format!("spare pieces let go {pieces}, spare blocks let go {blocks}"));
        }
        "hw_rt_reuse" => {
            let (spans, dropped, heads) = reuse_cleared();
            line(
                reuse_on(),
                0,
                &format!(
                    "book cleared: {spans} spans, {dropped} dropped addresses, {heads} headers waiting; structures \
                     dropped before stay dropped until the title writes them again"
                ),
            );
        }
        _ => tracing::warn!(name, "live: no such hardware RT key"),
    }
}

/// `hw_rt` / `hw_rt_lift`: to the software walk or back.
fn software(name: &'static str) {
    let want = [&crate::live::HW_RT, &crate::live::HW_RT_LIFT].iter().any(|k| k.get() == Some(0));
    let value = shown(name, !want);
    if want == SOFTWARE.load(Ordering::Relaxed) {
        tracing::info!("live: {name} = {value}, rebuilt 0 structures (no change: the loops were already so)");
        return;
    }
    if !want {
        SOFTWARE.store(false, Ordering::Relaxed);
        crate::builder_lean::hold_off(false);
        tracing::info!(
            "live: {name} = {value}, rebuilt 0 structures (the lifted programs run lifted again on the host \
             structures, which were built all along; the lean builder as its switch says)"
        );
        return;
    }
    if !victory_shader::emit::hw_rt_lift_asked() {
        tracing::info!(
            "live: {name} = {value}, rebuilt 0 structures (VICTORY_HW_RT_LIFT=0 at launch: every loop walks in \
             software already)"
        );
        return;
    }
    if !crate::builder_lean::hold_off(true) {
        crate::builder_lean::hold_off(false);
        tracing::error!(
            "live: {name} = {value} REFUSED, rebuilt 0 structures: the lean builder skipped title builds this \
             session (VICTORY_HW_RT_LEAN_BUILDER), so the software walk would read structures nothing wrote \
             (garbage child addresses, card reads at them). Launch with the lean builder off (LEAN=0, or \
             hw_rt_lean_builder=0 in the live file from the start). The loops stay lifted."
        );
        return;
    }
    SOFTWARE.store(true, Ordering::Relaxed);
    let twins = crate::pipeline::prepare_twins();
    tracing::info!(
        "live: {name} = {value}, rebuilt 0 structures ({twins} programs with lifted queries go to their \
         software-walk twins, made now by the workers (dispatches wait for them); host structures are still \
         built; the lean builder is held off; twins translated before {})",
        TWINS.load(Ordering::Relaxed)
    );
}

/// `hw_rt_freed_index`: the maps a free looks through laid out again,
/// `indexed` or not; their entries in all.
fn relayout(indexed: bool) -> usize {
    let Some(mgr) = manager_if_made() else { return 0 };
    let mut n = mgr.registry.write().unwrap_or_else(|e| e.into_inner()).relayout(indexed);
    n += mgr.ledger.lock().unwrap_or_else(|e| e.into_inner()).map.relayout(indexed);
    n += mgr.decoded_ibs.write().unwrap_or_else(|e| e.into_inner()).relayout(indexed);
    n += mgr.validated_ibs.write().unwrap_or_else(|e| e.into_inner()).relayout(indexed);
    n += mgr.reuse.lock().unwrap_or_else(|e| e.into_inner()).dropped.relayout(indexed);
    n
}

/// The bounds a lease pool keeps spare pieces by, `pooled` or not: as
/// [`lease_pool`] (`plain_spare` without the switch) or [`table_pool`] made
/// it.
fn bounds(pooled: bool, pooled_spare: u64, plain_spare: u64) -> (u64, u64) {
    if pooled { (pooled_spare, POOL_IDLE_MS) } else { (plain_spare, LEASE_IDLE_MS) }
}

/// `hw_rt_pool`: every pool of hardware RT memory as a launch with the
/// switch `on` makes it; the spare pieces and spare blocks let go.
fn repool(on: bool) -> (usize, usize) {
    let Some(mgr) = manager_if_made() else { return (0, 0) };
    let now = now_ms();
    let mut pieces = 0;
    for (pool, (spare, idle)) in [
        (&mgr.leases, bounds(on, pool_spare(), LEASE_SPARE)),
        (&mgr.kept_leases, bounds(on, LEASE_SPARE, LEASE_SPARE)),
    ] {
        let gone = pool.lock().unwrap_or_else(|e| e.into_inner()).set_pooled(on, spare, idle, now);
        pieces += gone.len();
        gone.into_iter().for_each(retire_resource);
    }
    let table = table_spare().unwrap_or(LEASE_SPARE);
    let (spare, idle) = bounds(on, table, table);
    let gone = mgr.tables.lock().unwrap_or_else(|e| e.into_inner()).set_pooled(on, spare, idle, now);
    pieces += gone.len();
    gone.into_iter().for_each(|(buffer, ..)| retire_resource(buffer));
    let blocks = if arena_on() { crate::pool::spare_blocks_set(on, pool_blocks()) } else { 0 };
    (pieces, blocks)
}

/// `hw_rt_reuse`: the book and the headers waiting cleared (spans,
/// dropped addresses, headers).
fn reuse_cleared() -> (usize, usize, usize) {
    let Some(mgr) = manager_if_made() else { return (0, 0, 0) };
    let (spans, dropped) = {
        let mut book = mgr.reuse.lock().unwrap_or_else(|e| e.into_inner());
        let n = (book.spans.len(), book.dropped.len());
        *book = Reuse::default();
        n
    };
    let heads = std::mem::take(&mut *mgr.heads.lock().unwrap_or_else(|e| e.into_inner())).len();
    (spans, dropped, heads)
}

// ---------------------------------------------------------------------------
// S1: the TLAS a lifted program is given, frame to frame
// ---------------------------------------------------------------------------

/// What one lifted program was given at one root slot.
#[derive(Default)]
struct Chosen {
    hash: String,
    /// It ran before.
    seen: bool,
    /// The frame of its last dispatch, and the console TLAS its first
    /// dispatch of that frame was given.
    frame: u64,
    first: u64,
    /// Those of the frames before (in which it ran).
    before: u64,
    before2: u64,
    /// Since the last line: frames it ran, frames whose first TLAS was not
    /// the frame before's, of those the one two frames before (A B A), and
    /// dispatches given another TLAS than the frame's first.
    counts: [u64; 4],
}

impl Chosen {
    /// A dispatch at `frame` given console TLAS `va`.
    fn given(&mut self, frame: u64, va: u64) {
        if self.seen && self.frame == frame {
            if va != self.first {
                self.counts[3] += 1;
            }
            return;
        }
        if self.seen {
            (self.before2, self.before) = (self.before, self.first);
        }
        (self.seen, self.frame, self.first) = (true, frame, va);
        self.counts[0] += 1;
        if self.before != 0 && va != self.before {
            self.counts[1] += 1;
            if va == self.before2 {
                self.counts[2] += 1;
            }
        }
    }
}

static CHOSEN: Mutex<Option<HashMap<(usize, u8), Chosen>>> = Mutex::new(None);

/// `crate::draw`: a lifted dispatch of the program `shader` (its hash) is
/// given the host structure of console TLAS `console_va` at root `slot`.
pub(crate) fn tlas_chosen(shader: usize, hash: &str, slot: u8, console_va: u64) {
    let frame = crate::frame::current();
    let mut map = CHOSEN.lock().unwrap_or_else(|e| e.into_inner());
    let e = map
        .get_or_insert_with(HashMap::new)
        .entry((shader, slot))
        .or_insert_with(|| Chosen { hash: hash.to_owned(), ..Chosen::default() });
    e.given(frame, console_va);
}

/// Every 5 s: the S1 line.
fn chosen_line() {
    let mut map = CHOSEN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = map.as_mut() else { return };
    let mut all = [0u64; 4];
    let mut worst: Vec<(u64, u64, String, u8)> = Vec::new();
    for (&(_, slot), e) in map.iter_mut() {
        let c = std::mem::take(&mut e.counts);
        for i in 0..4 {
            all[i] += c[i];
        }
        if c[1] != 0 || c[3] != 0 {
            worst.push((c[2], c[1], e.hash.clone(), slot));
        }
    }
    worst.sort_unstable_by(|a, b| b.cmp(a));
    let top: Vec<String> = worst
        .iter()
        .take(6)
        .map(|(pp, ch, h, s)| format!("{h}/t{s}: {ch} changed, {pp} A-B-A"))
        .collect();
    tracing::info!(
        "hwrt S1: lifted programs' TLAS by frame (5 s): program-frames {}, given another TLAS than their frame \
         before {}, of them back to the one two frames before (ping-pong) {}; dispatches given another TLAS than \
         the frame's first {}; programs {}{}",
        all[0],
        all[1],
        all[2],
        all[3],
        map.len(),
        if top.is_empty() { String::new() } else { format!("; most: {}", top.join(", ")) }
    );
}

// ---------------------------------------------------------------------------
// S3: the ray-flags probe (`VICTORY_HW_RT_FLAGS_PROBE=1`)
// ---------------------------------------------------------------------------

/// The probe's buffer: [`victory_shader::emit::RT_FLAGS_SLOTS`] places of
/// [`victory_shader::emit::RT_FLAGS_WORDS`] dwords, mapped.
struct Probe {
    buffer: ID3D12Resource,
    data: *mut u32,
}

// SAFETY: a D3D12 resource and a mapping that lives as long as it; the
// words are read and written as atomics.
unsafe impl Send for Probe {}
// SAFETY: as above.
unsafe impl Sync for Probe {}

static PROBE: OnceLock<Option<Probe>> = OnceLock::new();

fn probe() -> Option<&'static Probe> {
    if !victory_shader::emit::hw_rt_flags_probe() {
        return None;
    }
    PROBE
        .get_or_init(|| {
            let words = victory_shader::emit::RT_FLAGS_SLOTS * victory_shader::emit::RT_FLAGS_WORDS;
            let (buffer, data) = host()?.shared_buffer(u64::from(words) * 4)?;
            crate::host::name(&buffer, || "hwrt: ray-flags probe".into());
            let data = data.cast::<u32>();
            for i in 0..words as usize {
                let v = if i % 4 == 1 { u32::MAX } else { 0 };
                // SAFETY: inside the fresh mapping.
                unsafe { data.add(i).write_volatile(v) };
            }
            tracing::info!(
                "VICTORY_HW_RT_FLAGS_PROBE=1: lifted queries whose ray flags are a value note them (the S3 line)"
            );
            Some(Probe { buffer, data })
        })
        .as_ref()
}

/// `crate::draw`: the address to bind at root UAV
/// `victory_shader::emit::SLOT_RT_FLAGS` (`None`: no probe buffer; the
/// dispatch is dropped).
pub(crate) fn flags_probe_gpu() -> Option<u64> {
    // SAFETY: a live buffer.
    probe().map(|p| unsafe { p.buffer.GetGPUVirtualAddress() })
}

/// What the probe saw of one place, frame to frame.
#[derive(Default, Clone, Copy)]
struct Seen {
    /// The OR of the last frame it ran in, and of the one before.
    last: u32,
    last2: u32,
    /// Since the line: frames, waves, waves with a bit above 0x3FF, frames
    /// with such a wave, frames whose OR is not the frame before's, of them
    /// the one two before (A B A), frames whose OR and AND differ (lanes
    /// gave different words), and the OR and AND over them.
    frames: u64,
    waves: u64,
    high: u64,
    high_frames: u64,
    changed: u64,
    pingpong: u64,
    mixed: u64,
    or: u32,
    and: u32,
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());
/// Programs by their place ([`victory_shader::emit::rt_flags_slot`]).
static NAMES: Mutex<Option<HashMap<u32, Vec<String>>>> = Mutex::new(None);

/// `super::note_program`, with the probe on: the place of a lifted program.
pub(crate) fn note_probed(container: &[u8], program: &str) {
    if !victory_shader::emit::hw_rt_flags_probe() {
        return;
    }
    let slot = victory_shader::emit::rt_flags_slot(container);
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let list = names.get_or_insert_with(HashMap::new).entry(slot).or_default();
    if !list.iter().any(|p| p == program) {
        list.push(program.to_owned());
    }
}

/// Each presented frame (`crate::live::presented`): the probe's words
/// read and set back. (The card may be writing: a wave noted between the
/// read and the reset is lost, the counts are close, not exact.)
pub(crate) fn frame() {
    let Some(p) = PROBE.get().and_then(Option::as_ref) else { return };
    let slots = victory_shader::emit::RT_FLAGS_SLOTS as usize;
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.is_empty() {
        seen.resize(slots, Seen { and: u32::MAX, ..Seen::default() });
    }
    for (slot, s) in seen.iter_mut().enumerate() {
        // SAFETY: inside the mapping, dword aligned; the card's atomics and
        // these touch the same words.
        let word = |i: usize| unsafe { &*p.data.add(slot * 4 + i).cast::<AtomicU32>() };
        let waves = word(2).swap(0, Ordering::Relaxed);
        if waves == 0 {
            continue;
        }
        let or = word(0).swap(0, Ordering::Relaxed);
        let and = word(1).swap(u32::MAX, Ordering::Relaxed);
        let high = word(3).swap(0, Ordering::Relaxed);
        s.frames += 1;
        s.waves += u64::from(waves);
        s.high += u64::from(high);
        s.high_frames += u64::from(high != 0);
        s.mixed += u64::from(or != and);
        if s.frames > 1 && or != s.last {
            s.changed += 1;
            s.pingpong += u64::from(or == s.last2);
        }
        (s.last2, s.last) = (s.last, or);
        s.or |= or;
        s.and &= and;
    }
}

/// Every 5 s: the S3 line, when the probe is on.
fn probe_line() {
    if PROBE.get().and_then(Option::as_ref).is_none() {
        return;
    }
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let mut parts = Vec::new();
    for (slot, s) in seen.iter_mut().enumerate() {
        if s.frames == 0 {
            continue;
        }
        let programs = names
            .as_ref()
            .and_then(|n| n.get(&(slot as u32)))
            .map_or_else(|| "?".to_owned(), |p| p.join("+"));
        parts.push(format!(
            "[{slot} {programs}: frames {}, waves {}, waves with bits above 0x3FF {} (in {} frames), OR {:#x} AND \
             {:#x}, frames whose OR changed {} (A-B-A {}), frames with lanes differing {}]",
            s.frames, s.waves, s.high, s.high_frames, s.or, s.and, s.changed, s.pingpong, s.mixed
        ));
        let (last, last2) = (s.last, s.last2);
        *s = Seen { last, last2, and: u32::MAX, ..Seen::default() };
    }
    tracing::info!(
        "hwrt S3 ray-flags probe (5 s): {}",
        if parts.is_empty() { "no lifted query with dynamic flags ran".to_owned() } else { parts.join(" ") }
    );
}

/// From the report (`super::report_line`): the S1 and S3 lines, every 5 s.
pub(crate) fn lines() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 5_000 || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    chosen_line();
    probe_line();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tlas_that_alternates_by_frame_is_a_ping_pong() {
        let mut c = Chosen::default();
        for (frame, va) in [(1, 0xa00), (2, 0xb00), (3, 0xa00), (4, 0xb00), (5, 0xb00)] {
            c.given(frame, va);
        }
        assert_eq!(c.counts[0], 5, "frames");
        assert_eq!(c.counts[1], 3, "another than the frame before: 2, 3, 4");
        assert_eq!(c.counts[2], 2, "the one two before: 3, 4");
        assert_eq!(c.counts[3], 0);
        // Other TLASes within a frame are not frame to frame.
        c.given(6, 0xb00);
        c.given(6, 0xc00);
        c.given(6, 0xb00);
        assert_eq!((c.counts[1], c.counts[3]), (3, 1));
    }

    #[test]
    fn a_steady_tlas_is_no_change() {
        let mut c = Chosen::default();
        for frame in 1..10 {
            c.given(frame, 0xa00);
            c.given(frame, 0xa00);
        }
        assert_eq!(c.counts, [9, 0, 0, 0]);
    }

    #[test]
    fn pool_bounds_follow_the_switch() {
        assert_eq!(bounds(true, 512 << 20, LEASE_SPARE), (512 << 20, POOL_IDLE_MS));
        assert_eq!(bounds(false, 512 << 20, LEASE_SPARE), (LEASE_SPARE, LEASE_IDLE_MS));
        let mut pool: LeasePool<u32> = LeasePool::pooled(1 << 30);
        assert!(pool.give(1 << 20, 1, 0).is_empty());
        assert!(pool.give(1 << 20, 2, 0).is_empty());
        // Off: past the plain bounds (here a spare of one piece) the oldest
        // goes; what stays is served as before.
        let gone = pool.set_pooled(false, 1 << 20, LEASE_IDLE_MS, 1);
        assert_eq!(gone.len(), 1);
        assert!(!pool.pooled);
        assert_eq!(pool.take_fit(1 << 20, 2).map(|(b, _)| b), Some(1 << 20));
        // A piece one size up is no longer taken unpooled.
        assert!(pool.set_pooled(false, 8 << 20, LEASE_IDLE_MS, 2).is_empty());
        assert!(pool.give(4 << 20, 3, 3).is_empty());
        assert_eq!(pool.take_fit(2 << 20, 4), None);
        pool.set_pooled(true, 1 << 30, POOL_IDLE_MS, 5);
        assert_eq!(pool.take_fit(2 << 20, 6).map(|(b, _)| b), Some(4 << 20));
    }
}
