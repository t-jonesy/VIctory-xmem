//! The VRAM governor (`VICTORY_VRAM_GOVERNOR=1`, off by default): keeps what
//! this process wants of the card's memory under the card, with room left for
//! the desktop and its scanout.
//!
//! Why. In drive-1203-2105 (17 min, stable, RT memory flat at 530 MB) the
//! device's VRAM stood at 15.0-15.7 GiB of 15.92 for most of the drive, the
//! game's own buffers were spilled and moved back, and the budget every
//! budget-led choice here counts on was DXGI's: the driver's "card size less
//! what all processes hold, plus what we allocated". That budget is above the
//! card whenever any of ours sits in the PC's memory (the more we spill, the
//! more budget it shows: 15.4 GiB at the start, 16.1 GiB late in the drive)
//! and has no notion of scanout or desktop room. Meanwhile 1-1.3 GB stood free
//! inside texture blocks (about 10 of 40-47 blocks held under a tenth), the
//! texture side let 47 GB of host copies go "for room or age" (that frees
//! space inside blocks, not the card), and the unified-memory card room
//! (4,016 MB) let page residency promote into whatever was free.
//!
//! Its view, once a second on a thread of its own (never on the submitting
//! thread or a title thread; pools and tables are only tried, never waited
//! for, and copied out before anything is decided):
//! - the card: `mem_info_vram_total` and `mem_info_vram_used` (sysfs, the
//!   device-wide use), read through Wine's `\\?\unix` namespace;
//! - ours: what the driver counts as our allocations made for the card's
//!   memory, wherever the kernel holds them now (DXGI's own-group usage; RADV
//!   counts every buffer made for VRAM, unified memory's card pages
//!   included). Not amdgpu's `amd-requested-vram`: the kernel keeps a buffer
//!   in its fdinfo stats under the placement it was made with when
//!   `AMDGPU_GEM_OP_SET_PLACEMENT` changes its preferred domains (the stats
//!   are only moved on TTM moves and VM add/remove, by the preferred domain
//!   of the moment), and unified memory's pages are moved between card and
//!   PC that way. In drive-1203-2105 it counted 1.5-1.9 GiB too much from
//!   minute 4 on, and requested GTT as much too little (requested VRAM minus
//!   RADV's count equalled RADV's GTT count minus requested GTT to within
//!   60 MiB at every sample). It is logged beside ours, as the drift;
//! - ours resident: `drm-memory-vram` of our amdgpu clients (`/proc/self/fdinfo`);
//! - others: the card's use less ours resident (desktop, scanout, kernel), the
//!   highest of the last 10 s.
//!
//! The budget: `VICTORY_VRAM_TARGET_MB` if set, else the card less the larger
//! of `VICTORY_VRAM_HEADROOM_MB` (800) and others plus 256 MB.
//!
//! What it does, cheapest first, once ours is over the budget (and until it
//! is 128 MB under it again):
//! 1. texture blocks (at once): the texture look ([`crate::resource`]
//!    `let_go_idle`, once a second as before) is asked for the excess in
//!    whole blocks given back (whole idle blocks emptied, the least pinned
//!    drained). Texture blocks at most `VICTORY_VRAM_SPARSE_PERCENT` (10)
//!    full are compacted by the governor's thread: marked in the pool (no
//!    new pieces there) and their textures moved out to free space of the
//!    other blocks, `VICTORY_POOL_MOVE_MB` (128) a second, 8,192 table
//!    entries a view. Only blocks made 10 s ago and sparse at 3 views in a
//!    row, only as many as the others' free space takes with a block to
//!    spare, starting once compaction was wanted 3 s and ending 15 s after it
//!    no longer is. Emptied blocks go back through the pool's own reclaim,
//!    which keeps its spare blocks (no free and make again in seconds).
//!    Compaction is also wanted within 768 MB of the budget while blocks hold
//!    2 or more blocks' worth of free space, so the card is not filled in the
//!    first place;
//! 2. unified memory's card room (after 2 s over): page residency moves
//!    pages down for room until ours would be under the budget. Below the
//!    budget the room never grows past what the budget leaves free, so
//!    promotions do not fill the card back up;
//! 3. textures (after 4 s over): no new host copies of textures beyond the
//!    floor, and idle host copies outside blocks go for the excess.
//!
//! The budget-led choices that read [`crate::host::Host::video_memory`]
//! (texture admissions, texture let-go, spare blocks, staging, mip caps) see
//! the governor's budget in place of DXGI's (`VICTORY_VRAM_BUDGET_MB`, if set,
//! still wins there; `VICTORY_VRAM_GOVERNOR=2`: they keep DXGI's, the
//! governor only acts). Their percentages of it (admissions close at 92 %)
//! then close texture admissions some 0.5 GB earlier than DXGI's budget did. HW RT structures are counted, not acted on: their own
//! PACK gives sparse blocks back, and REUSE kept them flat at 0.5 GB.
//!
//! A line every 10 s says its view, ours by kind and what it did.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

const MB: u64 = 1 << 20;
/// Under the budget by this much before it stops acting.
const HYSTERESIS: u64 = 128 * MB;
/// Others' room at the least: what they hold plus this.
const OTHERS_MARGIN: u64 = 256 * MB;
/// Default `VICTORY_VRAM_HEADROOM_MB`.
const HEADROOM_DEFAULT_MB: u64 = 800;
/// Over the budget this long before unified memory's card room shrinks.
const UM_AFTER_MS: u64 = 2_000;
/// Over the budget this long before textures are held and let go.
const TEXTURES_AFTER_MS: u64 = 4_000;
/// Within this of the budget, sparse texture blocks are compacted already.
const NEAR: u64 = 768 * MB;
/// Unified memory's card room never goes under this.
const UM_FLOOR: u64 = 256 * MB;
/// Sparse texture blocks drained at once at most.
const SPARSE_MOST: usize = 4;
/// How often the view is taken (and every action decided).
const TICK_MS: u64 = 1_000;
/// Compaction starts once wanted this long, and stops once not wanted this
/// long (a block given back must not be one needed again in seconds).
const COMPACT_AFTER_MS: u64 = 3_000;
const COMPACT_HOLD_MS: u64 = 15_000;
/// A block is compacted only if made this long ago (a new block fills
/// up) and sparse at this many views in a row.
const BLOCK_AGE_MS: u64 = 10_000;
const SPARSE_VIEWS: u8 = 3;
/// Table entries looked at per view while compacting (the table is held
/// for that long at most, some 0.5 ms).
const COMPACT_ENTRIES: usize = 8_192;
/// Others' highest is kept over this long.
const OTHERS_WINDOW_MS: u64 = 10_000;

/// Whether the governor is on (`VICTORY_VRAM_GOVERNOR=1`, or `2`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_VRAM_GOVERNOR"))
}

/// Whether the budget-led choices see the governor's budget: not with
/// `VICTORY_VRAM_GOVERNOR=2` (the governor acts, the texture side keeps
/// DXGI's budget and its own percentages of it).
fn budget_shown() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        on() && std::env::var("VICTORY_VRAM_GOVERNOR").is_ok_and(|v| v.trim() != "2")
    })
}

fn env_mb(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// `VICTORY_VRAM_TARGET_MB` (1,024 or more): the budget, in bytes.
fn target() -> Option<u64> {
    static ON: OnceLock<Option<u64>> = OnceLock::new();
    *ON.get_or_init(|| {
        env_mb("VICTORY_VRAM_TARGET_MB")
            .filter(|&mb| mb >= 1024)
            .map(|mb| mb * MB)
    })
}

/// `VICTORY_VRAM_HEADROOM_MB` (0 to 8,192; 800), in bytes.
fn headroom() -> u64 {
    static ON: OnceLock<u64> = OnceLock::new();
    *ON.get_or_init(|| {
        env_mb("VICTORY_VRAM_HEADROOM_MB").map_or(HEADROOM_DEFAULT_MB, |mb| mb.min(8192)) * MB
    })
}

/// `VICTORY_VRAM_SPARSE_PERCENT` (1 to 50; 10).
fn sparse_percent() -> u64 {
    static ON: OnceLock<u64> = OnceLock::new();
    *ON.get_or_init(|| env_mb("VICTORY_VRAM_SPARSE_PERCENT").map_or(10, |p| p.clamp(1, 50)))
}

// The view, as the hooks read it (0 budget: no view, every hook passes).
static BUDGET: AtomicU64 = AtomicU64::new(0);
static OVER: AtomicU64 = AtomicU64::new(0);
static SLACK: AtomicU64 = AtomicU64::new(0);
static STAGE: AtomicU8 = AtomicU8::new(0);
/// Unified memory's bytes on the card at the last view.
static UM_AT: AtomicU64 = AtomicU64::new(0);

// What it did, since the start.
/// Texture blocks marked to be compacted (each once per marking).
static SPARSE_MARKS: AtomicU64 = AtomicU64::new(0);
/// Host copies the compaction moved out, and their bytes.
static COMPACTED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Looks where whole blocks were asked for, and the bytes asked.
static BACK_ASKED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Views where unified memory's room was cut under what it held, and the most cut.
static UM_CUTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Milliseconds over the budget, of them with textures held, and the most over.
static OVER_MS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Times it went over the budget.
static PRESSES: AtomicU64 = AtomicU64::new(0);

/// The budget for the budget-led choices, if the governor has a view.
pub(crate) fn budget() -> Option<u64> {
    if !on() {
        return None;
    }
    start();
    Some(BUDGET.load(Relaxed)).filter(|&b| b != 0 && budget_shown())
}

/// What the texture look is asked for ([`crate::resource`] `let_go_idle`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TextureAsk {
    /// Bytes of whole blocks to give back.
    pub(crate) back: u64,
    /// Idle host copies outside blocks go for `back` too.
    pub(crate) outside: bool,
}

impl TextureAsk {
    pub(crate) fn any(&self) -> bool {
        self.back != 0
    }
}

pub(crate) fn textures() -> TextureAsk {
    if !on() || BUDGET.load(Relaxed) == 0 {
        return TextureAsk::default();
    }
    let stage = STAGE.load(Relaxed);
    let back = if stage >= 1 { OVER.load(Relaxed) } else { 0 };
    if back != 0 {
        BACK_ASKED[0].fetch_add(1, Relaxed);
        BACK_ASKED[1].fetch_add(back, Relaxed);
    }
    TextureAsk {
        back,
        outside: stage >= 3,
    }
}

/// Whether new host copies of textures wait (past the floor).
pub(crate) fn hold_textures() -> bool {
    on() && BUDGET.load(Relaxed) != 0 && STAGE.load(Relaxed) >= 3
}

/// Unified memory's card room `room` as the governor allows it: under the
/// budget, what it held at the last view plus what the budget leaves free;
/// over it for [`UM_AFTER_MS`], what it held less the excess.
pub(crate) fn um_room(room: u64) -> u64 {
    if !on() || BUDGET.load(Relaxed) == 0 {
        return room;
    }
    um_cap(
        room,
        UM_AT.load(Relaxed),
        STAGE.load(Relaxed),
        OVER.load(Relaxed),
        SLACK.load(Relaxed),
    )
}

fn um_cap(room: u64, at: u64, stage: u8, over: u64, slack: u64) -> u64 {
    let cap = if stage >= 2 {
        at.saturating_sub(over)
    } else {
        at.saturating_add(slack)
    };
    room.min(cap.max(UM_FLOOR.min(room)))
}

/// Of texture blocks (index, bytes staying in it, whether it may be
/// compacted), those to compact: at most `most`, the emptiest first, each
/// eligible, at most `percent` full and not empty, and only as many as the free space of the blocks left takes, with
/// a block to spare (moved textures must not make new blocks).
fn sparse_of(kept: &[(usize, u64, bool)], block: u64, percent: u64, most: usize) -> Vec<usize> {
    let line = block / 100 * percent;
    let mut candidates: Vec<(u64, usize)> = kept
        .iter()
        .filter(|&&(_, staying, eligible)| eligible && staying > 0 && staying <= line)
        .map(|&(i, staying, _)| (staying, i))
        .collect();
    candidates.sort_unstable();
    candidates.truncate(most);
    loop {
        let chosen: Vec<usize> = candidates.iter().map(|&(_, i)| i).collect();
        let moving: u64 = candidates.iter().map(|&(s, _)| s).sum();
        let free_left: u64 = kept
            .iter()
            .filter(|(i, _, _)| !chosen.contains(i))
            .map(|&(_, staying, _)| block.saturating_sub(staying))
            .sum();
        if candidates.is_empty() || moving + block <= free_left {
            return chosen;
        }
        candidates.pop();
    }
}

/// The budget: `target`, else the card less the larger of `headroom` and
/// others' highest plus [`OTHERS_MARGIN`].
fn budget_of(total: u64, others_peak: u64, headroom: u64, target: Option<u64>) -> u64 {
    target.unwrap_or_else(|| total.saturating_sub(headroom.max(others_peak + OTHERS_MARGIN)))
}

/// Over the budget and since when (governor's milliseconds), with the
/// hysteresis: on once ours passes the budget, off once it is
/// [`HYSTERESIS`] under it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Press {
    since: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Plan {
    /// Bytes to shed to come [`HYSTERESIS`] under the budget (0 if not over).
    over: u64,
    /// Bytes ours may still grow before the budget less [`HYSTERESIS`].
    slack: u64,
    stage: u8,
    compact: bool,
}

impl Press {
    fn plan(&mut self, now: u64, budget: u64, ours: u64, free_in_blocks: u64, block: u64) -> Plan {
        let line = budget.saturating_sub(HYSTERESIS);
        match self.since {
            None if ours > budget => self.since = Some(now),
            Some(_) if ours <= line => self.since = None,
            _ => {}
        }
        let (over, stage) = match self.since {
            None => (0, 0),
            Some(since) => {
                let long = now.saturating_sub(since);
                let stage = if long >= TEXTURES_AFTER_MS {
                    3
                } else if long >= UM_AFTER_MS {
                    2
                } else {
                    1
                };
                (ours.saturating_sub(line), stage)
            }
        };
        let compact = stage != 0 || (ours + NEAR > budget && free_in_blocks >= 2 * block);
        Plan {
            over,
            slack: line.saturating_sub(ours),
            stage,
            compact,
        }
    }
}

/// What amdgpu says this process holds, in bytes (our clients summed), and
/// the card's size and use.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Kernel {
    /// `drm-memory-vram`: in the card's memory.
    resident: u64,
    /// `amd-requested-vram` (see the module's note on its drift).
    requested: u64,
    /// `drm-memory-gtt`: in the PC's memory, the card's view.
    gtt: u64,
    /// `amd-requested-gtt`.
    requested_gtt: u64,
    /// `mem_info_vram_total` (0: unknown).
    total: u64,
    /// `mem_info_vram_used` (0: unknown).
    used: u64,
}

/// One `fdinfo` text's amdgpu client: its id, PCI device and memory (KiB
/// values in bytes). `None` for another driver's or a plain file's.
fn parse_fdinfo(text: &str) -> Option<(u64, String, Kernel)> {
    let mut driver = false;
    let (mut id, mut pdev, mut m) = (None, String::new(), Kernel::default());
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let kib = || {
            value
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .map_or(0, |n| n << 10)
        };
        match key.trim() {
            "drm-driver" => driver = value == "amdgpu",
            "drm-client-id" => id = value.parse::<u64>().ok(),
            "drm-pdev" => value.clone_into(&mut pdev),
            "drm-memory-vram" => m.resident = kib(),
            "amd-requested-vram" => m.requested = kib(),
            "drm-memory-gtt" => m.gtt = kib(),
            "amd-requested-gtt" => m.requested_gtt = kib(),
            _ => {}
        }
    }
    if !driver {
        return None;
    }
    Some((id?, pdev, m))
}

/// `PCI_SLOT_NAME` of a sysfs `uevent` text.
fn slot_of(uevent: &str) -> Option<&str> {
    uevent
        .lines()
        .find_map(|l| l.strip_prefix("PCI_SLOT_NAME="))
        .map(str::trim)
}

/// The places Linux files may be read at from inside Wine.
const UNIX_ROOTS: [&str; 2] = [r"\\?\unix\", r"Z:\"];

/// This process's amdgpu clients in `/proc/self/fdinfo` and the card's
/// sysfs files (found by `/sys/class/drm/card*/device/uevent`, whose path
/// has no `:` for Wine to take as a stream name).
struct Reader {
    root: Option<&'static str>,
    /// `proc\<pid>` of this process. Not `proc\self`: Wine opens files in
    /// the wineserver, so `self` there is the wineserver (no amdgpu client).
    me: Option<String>,
    fds: Vec<std::path::PathBuf>,
    card: Option<std::path::PathBuf>,
    total: u64,
    scanned: u64,
    warned: bool,
}

impl Reader {
    fn new() -> Self {
        let root = UNIX_ROOTS
            .into_iter()
            .find(|r| std::fs::read_dir(format!(r"{r}proc\self\fdinfo")).is_ok());
        if root.is_none() {
            tracing::warn!(
                "VRAM governor: /proc/self/fdinfo cannot be read from here; no kernel view"
            );
        }
        Self {
            root,
            me: None,
            fds: Vec::new(),
            card: None,
            total: 0,
            scanned: 0,
            warned: false,
        }
    }

    fn read_u64(path: &std::path::Path) -> u64 {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| t.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }

    /// `proc\<pid>` of the process that has a thread named as the
    /// governor's (Wine gives the Linux thread the name, cut to 15 bytes).
    fn find_me(root: &str) -> Option<String> {
        const NAME: &str = "victory-vram-go";
        std::fs::read_dir(format!(r"{root}proc"))
            .ok()?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .find(|pid| {
                std::fs::read_dir(format!(r"{root}proc\{pid}\task")).is_ok_and(|tasks| {
                    tasks.filter_map(Result::ok).any(|t| {
                        std::fs::read_to_string(t.path().join("comm"))
                            .is_ok_and(|c| c.trim_end() == NAME)
                    })
                })
            })
            .map(|pid| format!(r"proc\{pid}"))
    }

    fn read(&mut self, now: u64) -> Option<Kernel> {
        let root = self.root?;
        if self.fds.is_empty() || now.saturating_sub(self.scanned) >= 30_000 {
            self.scanned = now;
            if self.me.is_none() {
                self.me = Self::find_me(root);
                tracing::info!(me = ?self.me, "VRAM governor: this process in /proc (by the governor thread's name)");
            }
            let me = self.me.as_deref().unwrap_or(r"proc\self");
            self.fds = std::fs::read_dir(format!(r"{root}{me}\fdinfo"))
                .ok()?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| std::fs::read_to_string(p).is_ok_and(|t| parse_fdinfo(&t).is_some()))
                .collect();
            if self.card.is_none() {
                let pdev = self
                    .fds
                    .iter()
                    .find_map(|p| Some(parse_fdinfo(&std::fs::read_to_string(p).ok()?)?.1));
                self.card = pdev.and_then(|pdev| {
                    std::fs::read_dir(format!(r"{root}sys\class\drm"))
                        .ok()?
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| {
                            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                                n.strip_prefix("card").is_some_and(|d| {
                                    !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
                                })
                            })
                        })
                        .map(|p| p.join("device"))
                        .find(|d| {
                            std::fs::read_to_string(d.join("uevent"))
                                .ok()
                                .is_some_and(|u| slot_of(&u) == Some(pdev.as_str()))
                        })
                });
                self.total = self
                    .card
                    .as_ref()
                    .map_or(0, |d| Self::read_u64(&d.join("mem_info_vram_total")));
                tracing::info!(
                    root,
                    clients = self.fds.len(),
                    card = ?self.card,
                    vram_total_mb = self.total >> 20,
                    "VRAM governor: the kernel's view from amdgpu's fdinfo and the card's sysfs"
                );
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut sum = Kernel {
            total: self.total,
            used: self
                .card
                .as_ref()
                .map_or(0, |d| Self::read_u64(&d.join("mem_info_vram_used"))),
            ..Default::default()
        };
        for p in &self.fds {
            let Some((id, _, m)) = std::fs::read_to_string(p)
                .ok()
                .and_then(|t| parse_fdinfo(&t))
            else {
                continue;
            };
            if seen.insert(id) {
                sum.resident += m.resident;
                sum.requested += m.requested;
                sum.gtt += m.gtt;
                sum.requested_gtt += m.requested_gtt;
            }
        }
        if seen.is_empty() {
            if !self.warned {
                self.warned = true;
                tracing::warn!("VRAM governor: no amdgpu client in /proc/self/fdinfo");
            }
            self.fds.clear();
            return None;
        }
        Some(sum)
    }
}

/// Starts the governor's thread once (when on).
fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.load(Relaxed) || STARTED.swap(true, Relaxed) {
        return;
    }
    tracing::info!(
        target_mb = target().map(|t| t >> 20),
        headroom_mb = headroom() >> 20,
        texture_side_sees_it = budget_shown(),
        sparse_percent = sparse_percent(),
        "VRAM governor on (VICTORY_VRAM_GOVERNOR=1): ours kept under the card less room for the desktop"
    );
    let spawned = std::thread::Builder::new()
        .name("victory-vram-governor".into())
        .spawn(run);
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "VRAM governor: no thread; off");
    }
}

/// The loop's own state.
#[derive(Default)]
struct Loop {
    press: Press,
    compact: Compact,
    /// The last texture blocks' snapshot's free bytes, blocks given back,
    /// HW RT's bytes (pools held when looked at keep the last).
    free_in_blocks: u64,
    gone: u64,
    rt: u64,
    blocks: Blocks,
    /// (milliseconds, others) of the last [`OTHERS_WINDOW_MS`].
    others: std::collections::VecDeque<(u64, u64)>,
    last_line: u64,
    last_tick: u64,
    stage: u8,
    told: u64,
}

fn run() {
    let mut reader = Reader::new();
    let mut state = Loop::default();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(TICK_MS));
        tick(&mut reader, &mut state);
    }
}

fn tick(reader: &mut Reader, state: &mut Loop) {
    let now = crate::host::now_ms();
    let kernel = reader.read(now);
    let Some(host) = crate::host::host() else {
        return;
    };
    let groups = host.video_memory_groups();
    // Ours as the driver counts it; without it, the kernel's resident.
    let Some(ours) = groups
        .map(|[own, _]| own[1])
        .or_else(|| kernel.map(|k| k.resident))
    else {
        return;
    };
    let others = kernel.map_or(0, |k| k.used.saturating_sub(k.resident));
    state.others.push_back((now, others));
    while state
        .others
        .front()
        .is_some_and(|&(t, _)| now.saturating_sub(t) > OTHERS_WINDOW_MS)
    {
        state.others.pop_front();
    }
    let others_peak = state.others.iter().map(|&(_, o)| o).max().unwrap_or(0);
    let total = kernel.map_or(0, |k| k.total);
    if total == 0 && target().is_none() {
        BUDGET.store(0, Relaxed);
        return;
    }
    let budget = budget_of(total, others_peak, headroom(), target());
    // The texture blocks, copied out if the pool is free this moment.
    let snapshot = crate::pool::texture_snapshot();
    if let Some(snap) = &snapshot {
        state.free_in_blocks = snap.free;
        state.gone = snap.gone;
        state.blocks = Blocks::of(&snap.blocks);
    }
    let plan = state
        .press
        .plan(now, budget, ours, state.free_in_blocks, crate::pool::BLOCK);
    let um = crate::um::card_bytes();
    UM_AT.store(um, Relaxed);
    OVER.store(plan.over, Relaxed);
    SLACK.store(plan.slack, Relaxed);
    STAGE.store(plan.stage, Relaxed);
    BUDGET.store(budget, Relaxed);
    let step = if state.last_tick == 0 {
        0
    } else {
        now.saturating_sub(state.last_tick)
    };
    state.last_tick = now;
    if plan.stage != 0 {
        OVER_MS[0].fetch_add(step, Relaxed);
        OVER_MS[2].fetch_max(plan.over, Relaxed);
        if plan.stage >= 3 {
            OVER_MS[1].fetch_add(step, Relaxed);
        }
        if plan.stage >= 2 && plan.over > 0 && um > UM_FLOOR {
            UM_CUTS[0].fetch_add(1, Relaxed);
            UM_CUTS[1].fetch_max(plan.over.min(um), Relaxed);
        }
    }
    if plan.stage != state.stage {
        if state.stage == 0 {
            PRESSES.fetch_add(1, Relaxed);
        }
        state.told += 1;
        if state.told <= 32 || state.told.is_power_of_two() {
            tracing::info!(
                from = state.stage,
                to = plan.stage,
                budget_mb = budget >> 20,
                ours_mb = ours >> 20,
                over_mb = plan.over >> 20,
                times = state.told,
                "VRAM governor: stage"
            );
        }
        state.stage = plan.stage;
    }
    // Compaction: decided here, marked in the pool under its lock at once,
    // and a batch of textures moved out (the table only tried).
    let on = state.compact.switch(now, plan.compact);
    if let Some(snap) = &snapshot {
        let chosen = if on {
            let each: Vec<Option<(u64, u64)>> = snap
                .blocks
                .iter()
                .map(|b| b.map(|b| (b.staying(), b.since)))
                .collect();
            state.compact.choose(
                now,
                &each,
                crate::pool::BLOCK,
                sparse_percent(),
                SPARSE_MOST,
            )
        } else {
            Vec::new()
        };
        if chosen != state.compact.marked && crate::pool::texture_compact(&chosen) {
            let added = chosen
                .iter()
                .filter(|b| !state.compact.marked.contains(b))
                .count();
            SPARSE_MARKS.fetch_add(added as u64, Relaxed);
            state.compact.marked = chosen;
        }
    }
    if !state.compact.marked.is_empty() {
        let (bytes, n) = crate::resource::compact_step(
            &state.compact.marked,
            &mut state.compact.cursor,
            COMPACT_ENTRIES,
        );
        COMPACTED[0].fetch_add(n, Relaxed);
        COMPACTED[1].fetch_add(bytes, Relaxed);
    }
    if now.saturating_sub(state.last_line) >= 10_000 {
        state.last_line = now;
        if let Some(rt) = crate::hwrt::card_bytes() {
            state.rt = rt;
        }
        line(
            budget,
            ours,
            others,
            others_peak,
            kernel,
            groups,
            &plan,
            um,
            state,
        );
    }
}

/// The texture blocks at the last snapshot, for the line.
#[derive(Clone, Copy, Debug, Default)]
struct Blocks {
    alive: u64,
    sparse: u64,
    draining: u64,
    marked: u64,
}

impl Blocks {
    fn of(each: &[Option<crate::pool::Standing>]) -> Self {
        let line = crate::pool::BLOCK / 100 * sparse_percent();
        let all = || each.iter().flatten();
        Blocks {
            alive: all().count() as u64,
            sparse: all()
                .filter(|b| b.staying() > 0 && b.staying() <= line)
                .count() as u64,
            draining: all().filter(|b| b.draining).count() as u64,
            marked: all().filter(|b| b.compact).count() as u64,
        }
    }
}

/// Compaction's state on the governor's thread: on and off with
/// hysteresis, how many views in a row each block was sparse, the blocks
/// marked and where the table's walk stands.
#[derive(Default)]
struct Compact {
    on: bool,
    wanted_since: Option<u64>,
    unwanted_since: Option<u64>,
    views: Vec<u8>,
    marked: Vec<usize>,
    cursor: usize,
}

impl Compact {
    /// On once wanted [`COMPACT_AFTER_MS`], off once not wanted
    /// [`COMPACT_HOLD_MS`].
    fn switch(&mut self, now: u64, want: bool) -> bool {
        if want {
            self.unwanted_since = None;
            let since = *self.wanted_since.get_or_insert(now);
            if now.saturating_sub(since) >= COMPACT_AFTER_MS {
                self.on = true;
            }
        } else {
            self.wanted_since = None;
            let since = *self.unwanted_since.get_or_insert(now);
            if now.saturating_sub(since) >= COMPACT_HOLD_MS {
                self.on = false;
            }
        }
        self.on
    }

    /// The blocks to compact of `each` (bytes staying, when made): those
    /// sparse at [`SPARSE_VIEWS`] views in a row and made
    /// [`BLOCK_AGE_MS`] ago, by [`sparse_of`].
    fn choose(
        &mut self,
        now: u64,
        each: &[Option<(u64, u64)>],
        block: u64,
        percent: u64,
        most: usize,
    ) -> Vec<usize> {
        let line = block / 100 * percent;
        self.views.resize(each.len(), 0);
        for (views, b) in self.views.iter_mut().zip(each) {
            *views = match b {
                Some((staying, since))
                    if *staying > 0
                        && *staying <= line
                        && now.saturating_sub(*since) >= BLOCK_AGE_MS =>
                {
                    views.saturating_add(1)
                }
                _ => 0,
            };
        }
        let kept: Vec<(usize, u64, bool)> = each
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.map(|(staying, _)| (i, staying, self.views[i] >= SPARSE_VIEWS)))
            .collect();
        sparse_of(&kept, block, percent, most)
    }
}

#[allow(clippy::too_many_arguments)]
fn line(
    budget: u64,
    ours: u64,
    others: u64,
    others_peak: u64,
    kernel: Option<Kernel>,
    groups: Option<[[u64; 4]; 2]>,
    plan: &Plan,
    um: u64,
    state: &Loop,
) {
    let mb = |b: u64| b >> 20;
    let k = kernel.unwrap_or_default();
    let b = state.blocks;
    let blocks = b.alive * crate::pool::BLOCK;
    let free = state.free_in_blocks;
    let host_textures = crate::resource::host_texture_bytes();
    // Host textures outside blocks: render targets, twins, committed copies.
    let outside = host_textures.saturating_sub(blocks.saturating_sub(free));
    let rt = state.rt;
    let card_pool = crate::card_pool::bytes();
    let counted = blocks + outside + um + rt + card_pool;
    let [own, shared] = groups.unwrap_or_default();
    let um_cap = um_room(u64::MAX);
    tracing::info!(
        "VRAM governor: budget {} MB (card {} MB less {} MB: headroom {} MB, others {} MB now, {} MB at the most in 10 s), \
         ours {} MB as the driver counts it (DXGI's budget {} MB), {} {} MB, stage {}; ours by kind: texture blocks {} MB \
         ({} alive, {} MB free in them, {} at most {} % full, {} draining, {} marked to be compacted, compaction {}), host \
         textures outside blocks {} MB, unified memory on the card {} MB (the governor's cap on its room {} MB), HW RT \
         structures {} MB, small card buffers {} MB, the rest {} MB; the kernel: ours resident {} MB, requested {} MB \
         ({:+} MB against the driver's count), GTT resident {} MB, requested {} MB (the driver's GTT count {} MB), the \
         card's use {} MB; since the start: over the budget {} times, {:.1} s ({:.1} s with textures held, {} MB over at \
         the most), whole blocks asked for at {} looks ({} MB), blocks marked to be compacted {}, host copies compacted {} \
         ({} MB), texture blocks given back {}, unified memory's room cut at {} views ({} MB at the most)",
        mb(budget),
        mb(k.total),
        mb(k.total.saturating_sub(budget)),
        mb(headroom()),
        mb(others),
        mb(others_peak),
        mb(ours),
        mb(own[0]),
        if plan.over > 0 {
            "over by"
        } else {
            "free to grow"
        },
        mb(if plan.over > 0 { plan.over } else { plan.slack }),
        plan.stage,
        mb(blocks),
        b.alive,
        mb(free),
        b.sparse,
        sparse_percent(),
        b.draining,
        b.marked,
        if state.compact.on { "on" } else { "off" },
        mb(outside),
        mb(um),
        mb(um_cap),
        mb(rt),
        mb(card_pool),
        mb(ours.saturating_sub(counted)),
        mb(k.resident),
        mb(k.requested),
        mb(k.requested) as i64 - mb(ours) as i64,
        mb(k.gtt),
        mb(k.requested_gtt),
        mb(shared[1]),
        mb(k.used),
        PRESSES.load(Relaxed),
        OVER_MS[0].load(Relaxed) as f64 / 1000.0,
        OVER_MS[1].load(Relaxed) as f64 / 1000.0,
        mb(OVER_MS[2].load(Relaxed)),
        BACK_ASKED[0].load(Relaxed),
        mb(BACK_ASKED[1].load(Relaxed)),
        SPARSE_MARKS.load(Relaxed),
        COMPACTED[0].load(Relaxed),
        mb(COMPACTED[1].load(Relaxed)),
        state.gone,
        UM_CUTS[0].load(Relaxed),
        mb(UM_CUTS[1].load(Relaxed)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = 64 * MB;

    #[test]
    fn fdinfo_gives_an_amdgpu_clients_memory() {
        let text = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t7\n\
                    drm-pdev:\t0000:03:00.0\ndrm-memory-vram:\t15000000 KiB\ndrm-memory-gtt:\t17000000 KiB\n\
                    amd-requested-vram:\t16500000 KiB\namd-requested-gtt:\t15000000 KiB\n";
        let (id, pdev, k) = parse_fdinfo(text).unwrap();
        assert_eq!((id, pdev.as_str()), (7, "0000:03:00.0"));
        assert_eq!(k.resident, 15_000_000 << 10);
        assert_eq!(k.gtt, 17_000_000 << 10);
        assert_eq!(k.requested, 16_500_000 << 10);
        assert_eq!(k.requested_gtt, 15_000_000 << 10);
        assert!(parse_fdinfo("pos:\t0\nflags:\t0100000\n").is_none());
        assert!(parse_fdinfo("drm-driver:\ti915\ndrm-client-id:\t3\n").is_none());
    }

    /// From inside Wine this process's `/proc/self/fdinfo` can be listed and
    /// read at one of [`UNIX_ROOTS`] (no card needed: any descriptor has one).
    #[test]
    fn proc_self_fdinfo_is_readable_from_here() {
        let root = UNIX_ROOTS
            .into_iter()
            .find(|r| std::fs::read_dir(format!(r"{r}proc\self\fdinfo")).is_ok())
            .expect("neither root lists");
        let any = std::fs::read_dir(format!(r"{root}proc\self\fdinfo"))
            .unwrap()
            .filter_map(|e| e.ok())
            .find_map(|e| std::fs::read_to_string(e.path()).ok());
        assert!(any.is_some_and(|t| t.contains("pos:")), "{root}");
    }

    /// The card's sysfs directory is found by `/sys/class/drm/card*/device`
    /// (no `:` in the path) and its VRAM size read, where an amdgpu card is.
    #[test]
    fn the_cards_vram_size_is_readable_from_here() {
        let Some(root) = UNIX_ROOTS
            .into_iter()
            .find(|r| std::fs::read_dir(format!(r"{r}sys\class\drm")).is_ok())
        else {
            return;
        };
        let totals: Vec<u64> = std::fs::read_dir(format!(r"{root}sys\class\drm"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path().join("device")))
            .filter(|d| {
                std::fs::read_to_string(d.join("uevent")).is_ok_and(|u| slot_of(&u).is_some())
            })
            .map(|d| Reader::read_u64(&d.join("mem_info_vram_total")))
            .collect();
        // Every card listed has a slot; an amdgpu one has its size.
        if std::path::Path::new(r"\\?\unix\sys\module\amdgpu").exists() {
            assert!(totals.iter().any(|&t| t > 1 << 30), "{totals:?}");
        }
    }

    #[test]
    fn uevent_gives_the_slot() {
        let u = "DRIVER=amdgpu\nPCI_CLASS=30000\nPCI_SLOT_NAME=0000:03:00.0\nMODALIAS=pci:v1002\n";
        assert_eq!(slot_of(u), Some("0000:03:00.0"));
        assert_eq!(slot_of("DRIVER=amdgpu\n"), None);
    }

    #[test]
    fn budget_leaves_headroom_or_others_with_a_margin() {
        let total = 16_304 * MB;
        // Others small: the headroom.
        assert_eq!(budget_of(total, 300 * MB, 800 * MB, None), 15_504 * MB);
        // Others large: others plus the margin.
        assert_eq!(budget_of(total, 700 * MB, 800 * MB, None), 15_348 * MB);
        // A target wins.
        assert_eq!(
            budget_of(total, 700 * MB, 800 * MB, Some(14_000 * MB)),
            14_000 * MB
        );
        // Never under 0.
        assert_eq!(budget_of(100 * MB, 700 * MB, 800 * MB, None), 0);
    }

    #[test]
    fn pressing_escalates_and_lets_go_with_hysteresis() {
        let mut p = Press::default();
        let b = 15_000 * MB;
        // Under the budget, far from it, no free space in blocks: nothing.
        let plan = p.plan(0, b, 13_000 * MB, 0, BLOCK);
        assert_eq!(
            plan,
            Plan {
                over: 0,
                slack: b - HYSTERESIS - 13_000 * MB,
                stage: 0,
                compact: false
            }
        );
        // Near, with 2 blocks free in blocks: compaction only.
        let plan = p.plan(100, b, 14_500 * MB, 2 * BLOCK, BLOCK);
        assert_eq!((plan.stage, plan.compact, plan.over), (0, true, 0));
        // Over: stage 1 at once, the excess to come under the line.
        let plan = p.plan(1_000, b, 15_100 * MB, 0, BLOCK);
        assert_eq!(
            (plan.stage, plan.over, plan.slack),
            (1, 100 * MB + HYSTERESIS, 0)
        );
        // Still over after 2 s: unified memory; after 4 s: textures.
        assert_eq!(p.plan(3_000, b, 15_050 * MB, 0, BLOCK).stage, 2);
        assert_eq!(p.plan(5_000, b, 15_050 * MB, 0, BLOCK).stage, 3);
        // Under the budget but within the hysteresis: still acting.
        let plan = p.plan(5_250, b, b - 64 * MB, 0, BLOCK);
        assert_eq!((plan.stage, plan.over), (3, 64 * MB));
        // Under the line: done, and a new press starts at stage 1 again.
        assert_eq!(p.plan(5_500, b, b - HYSTERESIS, 0, BLOCK).stage, 0);
        assert_eq!(p.plan(9_000, b, b + MB, 0, BLOCK).stage, 1);
    }

    #[test]
    fn um_room_grows_into_slack_and_shrinks_when_over_long() {
        let room = 4016 * MB;
        // Under: what it holds plus the slack, never past the room.
        assert_eq!(um_cap(room, 1500 * MB, 0, 0, 300 * MB), 1800 * MB);
        assert_eq!(um_cap(room, 3900 * MB, 0, 0, 900 * MB), room);
        // Stage 1: no growth.
        assert_eq!(um_cap(room, 1500 * MB, 1, 200 * MB, 0), 1500 * MB);
        // Stage 2: what it holds less the excess, not under the floor.
        assert_eq!(um_cap(room, 1500 * MB, 2, 200 * MB, 0), 1300 * MB);
        assert_eq!(um_cap(room, 400 * MB, 2, 600 * MB, 0), UM_FLOOR);
        // A room under the floor stays as it is.
        assert_eq!(um_cap(100 * MB, 50 * MB, 2, 600 * MB, 0), 100 * MB);
    }

    /// Every block eligible.
    fn all(blocks: &[(usize, u64)]) -> Vec<(usize, u64, bool)> {
        blocks.iter().map(|&(i, s)| (i, s, true)).collect()
    }

    #[test]
    fn sparse_blocks_emptiest_first_while_the_rest_takes_them() {
        // Blocks 0..6: 1 MB, empty, 6 MB, 30 MB, full, full.
        let kept = all(&[
            (0, MB),
            (1, 0),
            (2, 6 * MB),
            (3, 30 * MB),
            (4, BLOCK),
            (5, BLOCK),
        ]);
        // 10 %: blocks 0 and 2 (6 MB <= 6.4 MB), the emptiest first; the empty one is the pool's.
        assert_eq!(sparse_of(&kept, BLOCK, 10, 4), vec![0, 2]);
        // At most one.
        assert_eq!(sparse_of(&kept, BLOCK, 10, 1), vec![0]);
        // Not eligible (young, or not sparse long enough): left alone.
        let mut young = kept.clone();
        young[0].2 = false;
        assert_eq!(sparse_of(&young, BLOCK, 10, 4), vec![2]);
        // No room elsewhere (every other block full): none.
        let full = all(&[(0, MB), (1, BLOCK), (2, BLOCK)]);
        assert!(sparse_of(&full, BLOCK, 10, 4).is_empty());
        // Two empty blocks left: 128 MB free >= 7 + 64 MB, both go.
        let roomy = all(&[(0, 2 * MB), (1, 5 * MB), (2, 0), (3, 0)]);
        assert_eq!(sparse_of(&roomy, BLOCK, 10, 4), vec![0, 1]);
        // Free left with both: 4 + 64 = 68 MB < 71; with block 0 alone 59 + 4 + 64 = 127 >= 66.
        let tight = all(&[(0, 2 * MB), (1, 5 * MB), (2, BLOCK - 4 * MB), (3, 0)]);
        assert_eq!(sparse_of(&tight, BLOCK, 10, 4), vec![0]);
    }

    #[test]
    fn compaction_switches_with_hysteresis() {
        let mut c = Compact::default();
        assert!(!c.switch(0, true));
        assert!(!c.switch(2_000, true), "wanted under 3 s");
        assert!(c.switch(3_000, true));
        // A blip of not wanted does not stop it; 15 s of it does.
        assert!(c.switch(4_000, false));
        assert!(c.switch(5_000, true));
        assert!(c.switch(6_000, false));
        assert!(c.switch(20_000, false));
        assert!(!c.switch(21_000, false));
        // And it takes 3 s again to start.
        assert!(!c.switch(22_000, true));
        assert!(c.switch(25_000, true));
    }

    #[test]
    fn blocks_are_compacted_when_old_and_sparse_views_in_a_row() {
        let mut c = Compact::default();
        // Block 0 sparse and old, block 1 sparse but new (filling up), 2 and 3 room.
        let each = |now: u64| {
            vec![
                Some((MB, 0)),
                Some((MB, now - 1_000)),
                Some((0, 0)),
                Some((0, 0)),
            ]
        };
        assert!(
            c.choose(20_000, &each(20_000), BLOCK, 10, 4).is_empty(),
            "1 view"
        );
        assert!(
            c.choose(21_000, &each(21_000), BLOCK, 10, 4).is_empty(),
            "2 views"
        );
        assert_eq!(c.choose(22_000, &each(22_000), BLOCK, 10, 4), vec![0]);
        // Filled past the line once: counted again from 0.
        let full = vec![Some((40 * MB, 0)), None, Some((0, 0)), Some((0, 0))];
        assert!(c.choose(23_000, &full, BLOCK, 10, 4).is_empty());
        assert!(c.choose(24_000, &each(24_000), BLOCK, 10, 4).is_empty());
    }
}
