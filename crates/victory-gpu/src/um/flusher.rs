//! `VICTORY_UM_FLUSH=1` / `=2` (off by default): the card's side of the
//! unified-memory maps the title makes (`XMemMapPhysicalPages`,
//! `CopyPageMappingsBatchX`, our own reveals and hides) is written by a thread
//! of ours as soon as they are made, not by the next submission.
//!
//! The driver marks every map and unmap of title memory as a range to write
//! and writes them all, one page-table update per 64 KiB page, at the start
//! of the next submission on whichever thread makes it
//! (`radv_amdgpu_um_flush` in `radv_amdgpu_winsys_cs_submit`): the direct
//! queue's submission thread, or our submitting thread inside
//! [`crate::host::Host::queue_drained`] (its unlock is an empty submission).
//! While driving that is 3,000-7,000 updates a second at 20-26 us each
//! (legacy GEM_VA), 15-34 ms of it in the slow frames, with the card idle
//! behind it (drive-1203-1615 and drive-1203-1704-rtoff: "va-remap", the
//! largest class of the worst 1 % of frames). Here a thread of ours asks the
//! driver to write what is marked as soon as something is marked, so the
//! submissions find little or nothing left to write.
//!
//! Writing the ranges sooner than the next submission is no change of
//! order: a range is marked only when every submission made after it may see
//! the new mapping (the title's own maps take effect at once on the console;
//! `CopyPageMappingsBatchX` marks its ranges once every submission before it
//! was made, `queue_drained`), and work already on the card keeps the old
//! pages until it is done (the unmap half of a legacy REPLACE waits for the
//! VM's fences). The driver's own lock (`um->lock`) orders our write against
//! a submission's: a submission that finds ranges marked waits for the write
//! under way, then finds none.
//!
//! - `1`: the driver's flush operation (`VK_MEMORY_ALIAS_FLUSH_BIT_RADV`,
//!   0x0080_0000 on the alias map: `radv_amdgpu_um_flush(ws)` and nothing
//!   else). A driver without it refuses the call (no size): the thread then
//!   stops and says so.
//! - `2`: no driver change: an empty submission on a queue of our own (the
//!   interop lock and unlock of the device, as `queue_drained` does on the
//!   title's queue), on this thread. The queue's Vulkan queue may be shared
//!   with another D3D12 queue of the same kind, which then waits while the
//!   ranges are written: a stand-in for testing before the driver has `1`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

/// How long the thread lets maps gather before it writes them: the title
/// maps a texture's pages in a few calls, close together. (A spin: a sleep
/// under Wine may round up to a millisecond or a timer tick, and the next
/// submission would then write them first.)
const GATHER: Duration = Duration::from_micros(200);

/// 0 off, 1 the driver's flush, 2 an empty submission of our own; set to 0
/// when the chosen way does not work.
static MODE: AtomicU8 = AtomicU8::new(u8::MAX);
static PENDING: AtomicBool = AtomicBool::new(false);
static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static STARTED: OnceLock<()> = OnceLock::new();

/// Flushes asked, written, microseconds writing, the longest.
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn mode() -> u8 {
    let mode = MODE.load(Ordering::Relaxed);
    if mode != u8::MAX {
        return mode;
    }
    let asked = match std::env::var("VICTORY_UM_FLUSH")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    };
    let _ = MODE.compare_exchange(u8::MAX, asked, Ordering::Relaxed, Ordering::Relaxed);
    MODE.load(Ordering::Relaxed)
}

/// A map or unmap of title memory was told to the driver: the thread
/// writes it soon. Cheap when off, and when a write is asked already.
pub(super) fn poke() {
    if mode() == 0 || PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    STATS[0].fetch_add(1, Ordering::Relaxed);
    STARTED.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("victory-um-flush".into())
            .spawn(run);
        match spawned {
            Ok(_) => tracing::info!(
                mode = mode(),
                "unified memory: maps written to the card by a thread of ours (VICTORY_UM_FLUSH)"
            ),
            Err(e) => {
                MODE.store(0, Ordering::Relaxed);
                tracing::warn!(error = %e, "unified memory: no thread to write maps (VICTORY_UM_FLUSH off)");
            }
        }
    });
    let (lock, cond) = &WAKE;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    cond.notify_one();
}

fn run() {
    let mut queue: Option<OwnQueue> = None;
    loop {
        {
            let (lock, cond) = &WAKE;
            let mut woken = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*woken {
                woken = cond.wait(woken).unwrap_or_else(|e| e.into_inner());
            }
            *woken = false;
        }
        let gathering = crate::clock::Instant::now();
        while gathering.elapsed() < GATHER {
            std::thread::yield_now();
        }
        // What is marked from here on asks again.
        PENDING.store(false, Ordering::Release);
        let started = crate::clock::Instant::now();
        let written = match mode() {
            1 => super::get().is_some_and(super::Um::flush),
            2 => {
                if queue.is_none() {
                    if crate::host::made_host().is_none() {
                        // Maps before the host device is made (start-up):
                        // the first submission writes them, as without us.
                        continue;
                    }
                    queue = OwnQueue::make();
                }
                queue.as_ref().is_some_and(OwnQueue::submit_empty)
            }
            _ => return,
        };
        if !written {
            MODE.store(0, Ordering::Relaxed);
            tracing::warn!(
                "unified memory: the driver did not write maps for a thread of ours (VICTORY_UM_FLUSH off; =1 needs a driver with VK_MEMORY_ALIAS_FLUSH_BIT_RADV)"
            );
            return;
        }
        let us = started.elapsed().as_micros() as u64;
        STATS[1].fetch_add(1, Ordering::Relaxed);
        STATS[2].fetch_add(us, Ordering::Relaxed);
        STATS[3].fetch_max(us, Ordering::Relaxed);
    }
}

/// For the unified-memory line: flushes asked and written, their time.
pub(super) fn line() -> Option<String> {
    if mode() == 0 && STATS[1].load(Ordering::Relaxed) == 0 {
        return None;
    }
    let [asked, written, us, most] = std::array::from_fn(|i| STATS[i].load(Ordering::Relaxed));
    Some(format!(
        "maps written by a thread of ours (VICTORY_UM_FLUSH={}): {asked} asked, {written} written, {:.1} s writing, the longest {:.1} ms",
        mode(),
        us as f64 / 1e6,
        most as f64 / 1e3,
    ))
}

/// A queue of our own and the device's interop lock and unlock (mode 2).
struct OwnQueue {
    queue: windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
    interop: *mut std::ffi::c_void,
    lock: Lock,
    unlock: Lock,
}

type Lock = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    *mut std::ffi::c_void,
) -> windows::core::HRESULT;

impl OwnQueue {
    fn make() -> Option<OwnQueue> {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::{GUID, Interface};
        const INTEROP: GUID = GUID::from_u128(0x39da4e09_bd1c_4198_9fae_86bbe3be41fd);
        let host = crate::host::made_host()?;
        // SAFETY: plain object creation and a query of the device's
        // interface; the lock and unlock are its methods 11 and 12, as in
        // `Host::queue_drained`.
        unsafe {
            let queue: ID3D12CommandQueue = host
                .device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    ..Default::default()
                })
                .ok()?;
            let mut interop: *mut std::ffi::c_void = std::ptr::null_mut();
            if host.device.query(&INTEROP, &mut interop).is_err() || interop.is_null() {
                return None;
            }
            let table = *(interop as *const *const usize);
            Some(OwnQueue {
                queue,
                interop,
                lock: std::mem::transmute::<usize, Lock>(*table.add(11)),
                unlock: std::mem::transmute::<usize, Lock>(*table.add(12)),
            })
        }
    }

    /// The unlock submits an empty batch on this thread; the driver writes
    /// the marked ranges first.
    fn submit_empty(&self) -> bool {
        use windows::core::Interface;
        let queue = self.queue.as_raw();
        // SAFETY: the interop object lives as long as this (never released:
        // the thread runs to the end of the process).
        unsafe {
            (self.lock)(self.interop, queue).is_ok() && (self.unlock)(self.interop, queue).is_ok()
        }
    }
}
