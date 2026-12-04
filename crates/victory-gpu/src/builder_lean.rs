//! `VICTORY_HW_RT_LEAN_BUILDER=1` (off by default; only with
//! `VICTORY_HW_RT=1`): the title's structure builder runs on the card only
//! for the requests whose result the title reads.
//!
//! With hardware ray tracing every traversal loop is lifted to a ray query
//! on the host's own structures ([`crate::hwrt`]), and those are built from
//! the title's inputs: nothing of ours reads what the title's builder
//! writes. The title reads one thing of it: the compacted size a build is
//! asked for (a postbuild description), which is the node count of the tree
//! that build made, read back a frame or two later to size the copy the
//! structure is compacted into. No other program can give that number.
//!
//! So each request of a tapped call (`victory-hle`'s `xboxbvh`) is one of:
//!
//! - **kept**: a bottom-level build that asks a postbuild size. The builder
//!   records and runs it as ever, and its destination holds a real console
//!   structure. A copy whose source is such a structure is kept too (the
//!   title's compacted copy is as real as on the console).
//! - **skipped**: every other build, update, top-level build, rehydrate and
//!   copy. The title's export is still called (its checks, its result and
//!   whatever it keeps on the CPU stay its own), between two marks in the
//!   list ([`skipping`]): the builder's dispatches recorded between them are
//!   dropped when the list is translated, before anything is bound.
//! - **lost**: a request that asks a size and cannot be kept (a top-level
//!   build, or an update of a structure no kept build made: its stages
//!   would read what was never written, and they compute where they store
//!   from what they read). Skipped, counted and said loudly: the title reads
//!   a size nothing wrote. None is expected; a run must show 0.
//!
//! The builder's stages run all or none (`crate::pipeline`): whole calls are
//! kept or skipped, never single stages, and a kept stage reads only what a
//! kept one wrote ([`Lean::real`]).

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::hwrt::XboxBuildDesc;
use crate::object::This;

/// Whether the switch is on (and hardware ray tracing with it), and no
/// traversal loop is left on the software walk: from the first translation
/// of a program with a loop not lifted ([`unlifted`]) the title's builder
/// runs whole again, as without the switch, for the requests that come
/// after (a walk of a structure the builder skipped reads bytes nothing
/// wrote: garbage child addresses, and with `VICTORY_BVH_CARD_READS` raw card
/// reads at them). Structures skipped before stay so until the title builds
/// them again. (Review 2026-12-03, hwrt-ghost.md hazard A.)
///
/// Live (`VICTORY_LIVE`, `hw_rt_lean_builder=0|1`): the key overrides the
/// switch from the next tapped call. Whether a structure is real is kept
/// as the calls come with the switch off too ([`tracking`]), so that one
/// turned on again finds the title's structures as they are. Held off while
/// the traversal loops walk in software (`crate::hwrt::walk_in_software`,
/// [`hold_off`]).
pub fn on() -> bool {
    wanted() && !UNLIFTED.load(Ordering::Relaxed) && !HELD_OFF.load(Ordering::Relaxed)
}

/// Whether the tap tells this module of the title's calls: the switch was
/// asked for, or live controls may ask for it later. Then whether each
/// structure is real is kept whatever [`on`] says.
pub fn tracking() -> bool {
    crate::hwrt::requested() && (asked() || crate::live::enabled())
}

/// The switch as asked: the live key, else the environment (both refused
/// without hardware ray tracing lifting the loops, [`asked`]).
fn wanted() -> bool {
    if !crate::hwrt::requested() || !victory_shader::emit::hw_rt_lift_asked() {
        return false;
    }
    crate::live::HW_RT_LEAN_BUILDER.on(asked)
}

/// The tap tells this module of a call while the switch is off
/// ([`tracking`]): the title's builder runs it whole, and it is noted.
fn off() -> bool {
    !on() && tracking()
}

/// Held off by the software walk ([`hold_off`]).
static HELD_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The traversal loops go to the software walk (`held`) or back: while
/// they walk, the builder runs whole ([`on`] is false). Whether no request
/// was ever skipped, decided under the lock every verdict is given under
/// (after it, none is skipped until let go): only then does every
/// structure the title still uses hold what its builder makes, which the
/// software walk reads.
pub(crate) fn hold_off(held: bool) -> bool {
    with(|_| {
        HELD_OFF.store(held, Ordering::Relaxed);
        !ever_skipped()
    })
}

/// Whether any request was ever skipped (builds, updates, top levels,
/// rehydrates, copies).
pub(crate) fn ever_skipped() -> bool {
    [1, 2, 3, 4, 6].iter().any(|&i| COUNTS[i].load(Ordering::Relaxed) != 0)
}

/// A program with a traversal loop not lifted was translated.
static UNLIFTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `crate::hwrt::note_program`: a program keeps `walks` traversal loops on
/// the software walk.
pub(crate) fn unlifted(walks: u32) {
    if walks > 0 && asked() && !UNLIFTED.swap(true, Ordering::Relaxed) {
        tracing::error!(
            walks,
            "lean builder: a program walks the title's structures in software (a loop not lifted): the title's \
             builder runs whole again from here on (VICTORY_HW_RT_LEAN_BUILDER off in effect)"
        );
    }
}

fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("VICTORY_HW_RT_LEAN_BUILDER").is_some_and(|v| v == "1");
        if asked && !crate::hwrt::requested() {
            tracing::error!(
                "VICTORY_HW_RT_LEAN_BUILDER=1 without VICTORY_HW_RT=1: ignored (the software walks read every \
                 structure the title's builder makes)"
            );
            return false;
        }
        if asked && !victory_shader::emit::hw_rt_lift() {
            tracing::error!(
                "VICTORY_HW_RT_LEAN_BUILDER=1 with VICTORY_HW_RT_LIFT=0: ignored (every traversal loop walks the \
                 title's structures, which the lean builder would leave unbuilt)"
            );
            return false;
        }
        if asked {
            tracing::info!(
                "VICTORY_HW_RT_LEAN_BUILDER=1: the title's structure builder runs on the card only for builds that \
                 ask a postbuild size, and for copies of those"
            );
        }
        asked
    })
}

/// Console `PERFORM_UPDATE`.
const PERFORM_UPDATE: u32 = 0x20;

/// What the choice for one build request depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub dest: u64,
    /// The structure an update reads (its own destination when the title
    /// names none).
    pub source: u64,
    pub is_tlas: bool,
    pub is_update: bool,
    /// It carries postbuild descriptions: the title reads a size of it.
    pub asks: bool,
}

impl Request {
    /// The request of `d`, which `asks` a postbuild size or not.
    pub fn of(d: &XboxBuildDesc, asks: bool) -> Self {
        Request {
            dest: d.dest_va,
            source: if d.source_va != 0 { d.source_va } else { d.dest_va },
            is_tlas: d.inputs.kind == 0,
            is_update: d.inputs.flags & PERFORM_UPDATE != 0,
            asks,
        }
    }
}

/// Requests `start..start + len` of a call, all kept or all skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub len: usize,
    pub keep: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Keep,
    Skip,
    Lost,
}

/// The addresses that hold a structure the title's builder really wrote,
/// as the title's calls came.
#[derive(Default)]
struct Lean {
    real: HashSet<u64>,
}

impl Lean {
    fn verdict(&self, r: Request) -> Verdict {
        if !r.asks {
            Verdict::Skip
        } else if r.is_tlas || (r.is_update && !self.real.contains(&r.source)) {
            Verdict::Lost
        } else {
            Verdict::Keep
        }
    }

    /// One build request, in the title's order: its verdict, and what its
    /// destination holds after it.
    fn build(&mut self, r: Request) -> Verdict {
        let v = self.verdict(r);
        if v == Verdict::Keep {
            self.real.insert(r.dest);
        } else if !(r.is_update && r.source == r.dest) {
            // A skipped build gives the address to a structure nothing
            // wrote: whatever was there is the title's no more. (A skipped
            // update in place leaves the structure it would have refitted.)
            self.real.remove(&r.dest);
        }
        v
    }

    /// One build request the title's builder runs whole (the switch off):
    /// what its destination holds after it. An update of a structure
    /// nothing wrote reads garbage, and so is no real structure.
    fn built_whole(&mut self, r: Request) {
        if !r.is_update || self.real.contains(&r.source) {
            self.real.insert(r.dest);
        } else if r.source != r.dest {
            self.real.remove(&r.dest);
        }
    }

    /// A copy the title's builder runs whole: the destination is real if
    /// the source is.
    fn copied_whole(&mut self, dest: u64, src: u64) {
        if self.real.contains(&src) {
            self.real.insert(dest);
        } else {
            self.real.remove(&dest);
        }
    }

    /// The requests of one call as runs to keep or skip, in their order,
    /// and how many were lost.
    fn plan(&mut self, requests: &[Request]) -> (Vec<Run>, u64) {
        let mut runs: Vec<Run> = Vec::new();
        let mut lost = 0;
        for (i, &r) in requests.iter().enumerate() {
            let v = self.build(r);
            lost += u64::from(v == Verdict::Lost);
            let keep = v == Verdict::Keep;
            match runs.last_mut() {
                Some(run) if run.keep == keep => run.len += 1,
                _ => runs.push(Run { start: i, len: 1, keep }),
            }
        }
        (runs, lost)
    }

    /// A copy of the structure at `src` to `dest`: kept if the source is
    /// real, and then the destination is.
    fn copy(&mut self, dest: u64, src: u64) -> bool {
        let keep = self.real.contains(&src);
        if keep {
            self.real.insert(dest);
        } else {
            self.real.remove(&dest);
        }
        keep
    }
}

static LEAN: Mutex<Option<Lean>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Lean) -> R) -> R {
    f(LEAN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// 0 requests kept, 1 builds skipped, 2 updates skipped, 3 top-level builds
/// skipped, 4 rehydrates skipped, 5 copies kept, 6 copies skipped,
/// 7 requests lost, 8 builder dispatches dropped (since the last line),
/// 9 calls the title's export was given in more than one part.
static COUNTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

fn count(i: usize, n: u64) {
    COUNTS[i].fetch_add(n, Ordering::Relaxed);
}

/// The build requests of one tapped call, in the title's order: the runs
/// to give the title's export, kept or between [`skipping`]'s marks.
pub fn plan(requests: &[Request]) -> Vec<Run> {
    // (Off: every request runs whole, and is noted.)
    let planned = with(|l| {
        if !off() {
            return Some(l.plan(requests));
        }
        for &r in requests {
            l.built_whole(r);
        }
        None
    });
    let Some((runs, lost)) = planned else {
        return if requests.is_empty() { Vec::new() } else { vec![Run { start: 0, len: requests.len(), keep: true }] };
    };
    let kept: usize = runs.iter().filter(|r| r.keep).map(|r| r.len).sum();
    count(0, kept as u64);
    for (i, r) in requests.iter().enumerate() {
        if runs.iter().any(|run| run.keep && (run.start..run.start + run.len).contains(&i)) {
            continue;
        }
        count(if r.is_tlas { 3 } else if r.is_update { 2 } else { 1 }, 1);
    }
    if runs.len() > 1 {
        count(9, 1);
    }
    if lost != 0 {
        count(7, lost);
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            let r = requests.iter().find(|r| r.asks).copied();
            tracing::error!(
                lost,
                first = ?r,
                "lean builder: a request asks a postbuild size and cannot be kept (a top-level build, or an update \
                 of a structure no kept build made): skipped, the title reads a size nothing wrote (a bug)"
            );
        }
    }
    runs
}

/// A tapped copy of the structure at `src` to `dest`: whether the title's
/// builder runs it.
pub fn copy(dest: u64, src: u64) -> bool {
    let keep = with(|l| {
        if off() {
            l.copied_whole(dest, src);
            return None;
        }
        Some(l.copy(dest, src))
    });
    let Some(keep) = keep else { return true };
    count(if keep { 5 } else { 6 }, 1);
    keep
}

/// Rehydrates of `dests`: skipped (true) with the switch on, none asks a
/// size (the structures are ready-made on the console); else run whole,
/// and their structures are real.
pub fn rehydrated(dests: impl Iterator<Item = u64>) -> bool {
    let skipped = with(|l| {
        if off() {
            dests.for_each(|d| {
                l.real.insert(d);
            });
            return None;
        }
        Some(dests.map(|d| l.real.remove(&d)).count())
    });
    let Some(n) = skipped else { return false };
    count(4, n as u64);
    true
}

/// Whether the bytes at `dest` are those of the structure the title's last
/// call there made, as the calls came: always without the switch; with it,
/// only for a structure the title's builder really wrote (a kept build or
/// copy, an update in place of one). Asked right after the tap handed the
/// call to the builder. A skipped build, an update into another address
/// and a rehydrate leave there what was there before, which
/// `crate::hwrt`'s `VICTORY_HW_RT_REUSE` must not take for their header.
/// (Review 2026-12-03, hwrt-review-host.md.)
///
/// (With live controls the module is told of every call ([`tracking`]):
/// then, once a request was skipped, by what is real whatever the switch
/// says now; before, always.)
pub fn wrote(dest: u64) -> bool {
    if tracking() && !on() {
        return !ever_skipped() || with(|l| l.real.contains(&dest));
    }
    !on() || with(|l| l.real.contains(&dest))
}

/// A structure the title's builder wrote on the CPU at `dest` (its
/// rehydrate with no list): real.
pub fn made_on_cpu(dest: u64) {
    with(|l| l.real.insert(dest));
}

/// Runs `title` (an export of the title's builder recording into `list`)
/// with the builder's dispatches it records dropped: a mark before and one
/// after it in the list's stream, read when the list is translated.
pub fn skipping<R>(list: This, title: impl FnOnce() -> R) -> R {
    crate::list::builder_skip(list, true);
    let result = title();
    crate::list::builder_skip(list, false);
    result
}

/// A builder dispatch dropped between [`skipping`]'s marks.
pub(crate) fn dropped() {
    count(8, 1);
}

/// The counters, with the hardware ray-tracing lines.
pub(crate) fn report(frames: f64) {
    if !on() {
        return;
    }
    let c = |i: usize| COUNTS[i].load(Ordering::Relaxed);
    let dropped = COUNTS[8].swap(0, Ordering::Relaxed) as f64 / frames.max(1.0);
    let real = with(|l| l.real.len());
    tracing::info!(
        "lean builder: requests kept {} (they ask a size), skipped builds {} / updates {} / top-level {} / \
         rehydrates {}, copies kept {} / skipped {}, lost {} (a bug if not 0), calls given in parts {}, real \
         structures {real}; per frame {dropped:.0} builder dispatches dropped",
        c(0),
        c(1),
        c(2),
        c(3),
        c(4),
        c(5),
        c(6),
        c(7),
        c(9),
    );
}

/// Dispatches that read title memory by address while the switch is on:
/// a program that walks structures the builder no longer makes.
pub(crate) fn walked(per_frame: f64) {
    if on() && per_frame > 0.0 {
        tracing::error!(
            per_frame,
            "lean builder: dispatches read title memory by address (a program not lifted walks structures the \
             title's builder is not making: a picture loss; run without VICTORY_HW_RT_LEAN_BUILDER)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blas(dest: u64, asks: bool) -> Request {
        Request { dest, source: dest, is_tlas: false, is_update: false, asks }
    }

    fn update(dest: u64, source: u64, asks: bool) -> Request {
        Request { dest, source, is_tlas: false, is_update: true, asks }
    }

    fn tlas(dest: u64, asks: bool) -> Request {
        Request { dest, source: dest, is_tlas: true, is_update: false, asks }
    }

    #[test]
    fn a_request_is_read_from_the_titles_description() {
        // SAFETY: plain data.
        let mut d: XboxBuildDesc = unsafe { std::mem::zeroed() };
        d.dest_va = 0x1000;
        d.inputs.kind = 1;
        d.inputs.flags = 0x2;
        assert_eq!(Request::of(&d, true), blas(0x1000, true));
        // An update names its source, or is in place; a top level is kind 0.
        d.inputs.flags = 0x2 | PERFORM_UPDATE;
        assert_eq!(Request::of(&d, false), update(0x1000, 0x1000, false));
        d.source_va = 0x2000;
        assert_eq!(Request::of(&d, false), update(0x1000, 0x2000, false));
        d.inputs.kind = 0;
        d.inputs.flags = 0;
        d.source_va = 0;
        assert_eq!(Request::of(&d, false), tlas(0x1000, false));
    }

    #[test]
    fn only_builds_that_ask_a_size_are_kept_in_their_order() {
        let mut l = Lean::default();
        let batch = [
            blas(0x100, false),
            blas(0x200, true),
            blas(0x300, true),
            update(0x400, 0x400, false),
            tlas(0x500, false),
            blas(0x600, true),
        ];
        let (runs, lost) = l.plan(&batch);
        assert_eq!(lost, 0);
        assert_eq!(
            runs,
            [
                Run { start: 0, len: 1, keep: false },
                Run { start: 1, len: 2, keep: true },
                Run { start: 3, len: 2, keep: false },
                Run { start: 5, len: 1, keep: true },
            ]
        );
        // Every request is in one run, once.
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), batch.len());
        assert_eq!(l.real, HashSet::from([0x200, 0x300, 0x600]));
        // A call that asks nothing is one skipped run; an empty one, none.
        assert_eq!(l.plan(&[blas(0x700, false), tlas(0x800, false)]).0, [Run { start: 0, len: 2, keep: false }]);
        assert_eq!(l.plan(&[]).0, []);
    }

    #[test]
    fn a_copy_is_kept_only_from_a_structure_a_kept_build_made() {
        let mut l = Lean::default();
        l.plan(&[blas(0x100, true), blas(0x200, false)]);
        // The compacted copy of a kept build is real, and its copies.
        assert!(l.copy(0x900, 0x100));
        assert!(l.copy(0xa00, 0x900));
        // Nothing wrote 0x200: its copy would read garbage.
        assert!(!l.copy(0xb00, 0x200));
        assert!(!l.copy(0xc00, 0xb00));
        // A skipped copy over a real structure ends it.
        assert!(!l.copy(0x900, 0x200));
        assert!(!l.copy(0xd00, 0x900));
    }

    #[test]
    fn a_skipped_build_ends_the_real_structure_at_its_address() {
        let mut l = Lean::default();
        l.plan(&[blas(0x100, true)]);
        // An update in place that asks nothing: skipped, the structure stays.
        assert_eq!(l.plan(&[update(0x100, 0x100, false)]).0, [Run { start: 0, len: 1, keep: false }]);
        assert!(l.copy(0x900, 0x100));
        // A full build at the address that asks nothing: the title's
        // structure there is one nothing wrote.
        l.plan(&[blas(0x100, false)]);
        assert!(!l.copy(0xa00, 0x100));
        // And an update into another address leaves that one unwritten.
        l.plan(&[blas(0x200, true), blas(0x300, true)]);
        l.plan(&[update(0x300, 0x200, false)]);
        assert!(l.copy(0xb00, 0x200));
        assert!(!l.copy(0xc00, 0x300));
    }

    #[test]
    fn a_size_asked_of_what_cannot_be_kept_is_lost_and_skipped() {
        let mut l = Lean::default();
        // A top level; an update of a structure no kept build made.
        let (runs, lost) = l.plan(&[tlas(0x100, true), update(0x200, 0x200, true), update(0x300, 0x250, true)]);
        assert_eq!(lost, 3);
        assert_eq!(runs, [Run { start: 0, len: 3, keep: false }]);
        assert!(l.real.is_empty());
        // An update of a kept build that asks a size is kept.
        let (runs, lost) = l.plan(&[blas(0x400, true), update(0x400, 0x400, true), update(0x500, 0x400, true)]);
        assert_eq!(lost, 0);
        assert_eq!(runs, [Run { start: 0, len: 3, keep: true }]);
        assert_eq!(l.real, HashSet::from([0x400, 0x500]));
    }
}
