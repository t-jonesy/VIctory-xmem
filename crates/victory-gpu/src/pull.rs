//! Title memory on the card, read by a copy the card makes ([`read`]).
//!
//! The processor reads the card's memory through the BAR at about 100 MB/s
//! at best (`crate::safecopy::calibrate`, an RX 7900 XTX with an i7-13700K:
//! 87-103 MB/s, against 14-22 GB/s from the PC's memory). A copy of the
//! card's own, from the mirror that shows it title memory
//! (`crate::um::mirror_at`) into a read-back buffer of ours, moves the same
//! bytes at the bus's speed, and the processor reads them from there.
//!
//! What reads it: texture refreshes and copies of buffers (`crate::host::read`),
//! of pages the card asked for and the page residency took up. Run
//! play-1201-1751 still read 4.9 GB of title memory on the card by the
//! processor after its pages were taken down again once read: they went up
//! again, 45,761 moves up and 37,894 down in fifteen minutes, and the frames
//! that read 20-60 MB of it took 100-370 ms.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

/// Reads shorter than this are the processor's. A copy sent and waited for
/// took 0.05 ms however short (RX 7900 XTX, `tests`), what 8 KiB read
/// through the BAR take; at 32 KiB the processor took 0.3 ms, at 4 MiB 89 ms
/// against the copy's 0.7. (With room for the card being busier in play.)
pub(crate) const LEAST: usize = 32 << 10;

/// Size of the original copy and of the readback buffer for small reads.
const PIECE: usize = 4 << 20;
const BATCH: usize = 4 * PIECE;
/// Limit for live readback capacity above the original per-thread buffers.
const EXTRA_LIMIT: u64 = 128 << 20;
static EXTRA: AtomicU64 = AtomicU64::new(0);

/// Keep the same time allowance for every 4 MiB of a copy.
const LONGEST_MS: u32 = 2000;

fn batch_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_PULL_BATCH").is_none_or(|v| v != "0"))
}

/// Prefer a contiguous span in the same mirror and keep the original
/// piece size where the larger lookup fails (a hole or a mirror boundary).
fn next_copy<T>(
    left: usize,
    capacity: usize,
    mut lookup: impl FnMut(usize) -> Option<T>,
) -> Option<(T, usize)> {
    let large = left.min(capacity);
    if let Some(span) = lookup(large) {
        return Some((span, large));
    }
    if large <= PIECE {
        return None;
    }
    lookup(PIECE).map(|span| (span, PIECE))
}

/// Turned on by a copy that did not end in time, or by copies that turned
/// out no faster than the processor's reads.
static OFF: AtomicBool = AtomicBool::new(false);

/// Since the start: bytes read by copies of the card, and their
/// microseconds, waits included.
pub(crate) static PULLED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// How fast the processor read the card's memory when unified memory was
/// loaded (`crate::um`'s `calibrate_reads`, the faster of its two ways), in
/// MB/s; 0 when it was not measured.
pub(crate) static CARD_READ_MB_S: AtomicU64 = AtomicU64::new(0);

/// Processor reads of the card's memory at least this fast are left to the
/// processor. Where it reads them at 2,266-2,409 MB/s (streaming loads; RX
/// 9070 XT, Ryzen 7 7800X3D, resizable BAR), waiting for a copy of the card's
/// costs more than the read it replaces: `copy_ms` 14.2 a frame by copies
/// against 2.0 by the processor, same save and place, six minutes each. The
/// card's copies are for reads at ~100 MB/s (the RX 7900 XTX above).
const FAST_MB_S: u64 = 1000;

/// Copies must move at least this many quarters of the processor's reads'
/// speed to be worth their GPU time. On an RX 9070 XT with ray tracing on,
/// the card's copies read 41-79 MB/s where the processor read 76-97: off.
/// It was twice the processor's speed; in play here (RX 7900 XTX, i7-13700K,
/// ray tracing on) the processor read the card's memory at 42-44 MB/s and the copies,
/// each waited for through the fence's thread, at 75 MB/s: they were turned
/// off after the first 64 MiB, and the processor read 13.2 GB of it in the
/// session (play-1202-2207), the frames that refreshed new textures taking
/// 250-820 ms.
const WORTH_IT_QUARTERS: u64 = 5;

/// How long a copy's end is asked for in a loop before its event is waited for.
const SPIN: std::time::Duration = std::time::Duration::from_millis(4);

/// Bytes of copies to watch before judging whether they earn their keep.
const JUDGE_AFTER: u64 = 64 << 20;

/// Bytes after which a copy rate below half the processor's is a clear loss.
/// Smaller than [`JUDGE_AFTER`]: a permanently slow start must not run for a
/// minute before the larger rule sees it.
const JUDGE_EARLY: u64 = 8 << 20;

/// Whether reads of the card's memory go by its copies: `VICTORY_CARD_PULL=0`
/// never (by the processor, as before), `=1` always; unset, only where the
/// processor reads the card's memory slower than [`FAST_MB_S`].
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::live::CARD_PULL.on(|| {
        *ON.get_or_init(|| match std::env::var("VICTORY_CARD_PULL").as_deref() {
            Ok("0") => false,
            Ok("1") => true,
            _ => {
                let speed = CARD_READ_MB_S.load(Ordering::Relaxed);
                let fast = speed >= FAST_MB_S;
                tracing::info!(
                    read_mb_s = speed,
                    "title memory on the card is read by {} (VICTORY_CARD_PULL=0 or 1 to choose)",
                    if fast {
                        "the processor: it reads the card's memory fast here"
                    } else {
                        "copies of the card's own"
                    }
                );
                !fast
            }
        })
    }) && !OFF.load(Ordering::Relaxed)
}

/// Whether copies at `copy_mb_s` are clearly faster than processor reads at
/// `cpu_mb_s`; an unmeasured processor speed leaves the choice alone.
fn worth_it(copy_mb_s: u64, cpu_mb_s: u64) -> bool {
    cpu_mb_s == 0 || copy_mb_s.saturating_mul(4) >= cpu_mb_s.saturating_mul(WORTH_IT_QUARTERS)
}

/// Whether copies seen so far should be turned off. A copy rate below half
/// the processor's is a clear loss after [`JUDGE_EARLY`]; the larger
/// [`JUDGE_AFTER`] rule still catches the narrower cases.
fn verdict(bytes: u64, micros: u64, cpu_mb_s: u64) -> bool {
    if cpu_mb_s == 0 || cpu_mb_s >= FAST_MB_S || micros == 0 {
        return false;
    }
    let copy_mb_s = bytes / micros; // bytes/us == MB/s
    if bytes >= JUDGE_EARLY && copy_mb_s.saturating_mul(2) < cpu_mb_s {
        return true;
    }
    bytes >= JUDGE_AFTER && !worth_it(copy_mb_s, cpu_mb_s)
}

/// Turns copies off for the run once they have moved enough bytes to judge
/// and are not clearly faster than the processor's reads. This catches a
/// busy card, as with ray tracing, where copies are no faster than the BAR.
fn judge_copies() {
    let cpu_mb_s = CARD_READ_MB_S.load(Ordering::Relaxed);
    let bytes = PULLED[0].load(Ordering::Relaxed);
    let micros = PULLED[1].load(Ordering::Relaxed);
    if !verdict(bytes, micros, cpu_mb_s) {
        return;
    }
    let copy_mb_s = bytes / micros;
    if !OFF.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            copy_mb_s,
            cpu_mb_s,
            bytes,
            early = bytes < JUDGE_AFTER,
            "the card's copies of title memory are no faster than the processor's: it reads it from now on"
        );
    }
}

/// A copy queue of our own, beside the host's: a copy waits for nothing the
/// host's lists do, as a read of the processor would not.
struct Queue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`: held while a copy is sent, so the
    /// values go up in the order the copies are.
    sent: Mutex<u64>,
}

// SAFETY: D3D12 queues and fences are free-threaded.
unsafe impl Send for Queue {}
// SAFETY: as above.
unsafe impl Sync for Queue {}

fn queue(device: &ID3D12Device) -> Option<&'static Queue> {
    static QUEUE: OnceLock<Option<Queue>> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            // SAFETY: plain object creation.
            let made = unsafe {
                (|| -> windows::core::Result<Queue> {
                    let queue: ID3D12CommandQueue =
                        device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                            Type: D3D12_COMMAND_LIST_TYPE_COPY,
                            ..Default::default()
                        })?;
                    // Shared: vkd3d-proton answers its completed value from
                    // the semaphore itself, where a plain fence's comes from a
                    // thread that waits on it and is late by that thread's
                    // wake ([`Reader::copy`] asks it in a loop).
                    let fence: ID3D12Fence = device
                        .CreateFence(0, D3D12_FENCE_FLAG_SHARED)
                        .or_else(|_| device.CreateFence(0, D3D12_FENCE_FLAG_NONE))?;
                    Ok(Queue {
                        queue,
                        fence,
                        sent: Mutex::new(0),
                    })
                })()
            };
            match made {
                Ok(queue) => {
                    crate::host::name(&queue.queue, || "title memory on the card, read back".into());
                    tracing::info!(
                        "title memory on the card is read by copies of the card's own, {} KiB or more at a time",
                        LEAST >> 10
                    );
                    Some(queue)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "no copy queue: title memory on the card is read by the processor");
                    None
                }
            }
        })
        .as_ref()
}

struct Extra(u64);

impl Drop for Extra {
    fn drop(&mut self) {
        EXTRA.fetch_sub(self.0, Ordering::AcqRel);
    }
}

/// A reading thread's list, read-back buffer and event.
struct Reader {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    buffer: ID3D12Resource,
    /// The buffer's mapping, `capacity` bytes.
    data: *const u8,
    capacity: usize,
    event: HANDLE,
    // Dropped after the readback buffer. A reader abandoned on timeout
    // continues to hold its reservation with the resource.
    extra: Extra,
}

impl Reader {
    fn mapped_buffer(host: &crate::host::Host, capacity: usize) -> Option<(ID3D12Resource, *const u8)> {
        let buffer = host.read_back_buffer(capacity as u64)?;
        crate::host::name(&buffer, || {
            "title memory on the card, read back (a thread's)".into()
        });
        let mut data = std::ptr::null_mut();
        // SAFETY: a live CPU-visible readback buffer.
        unsafe { buffer.Map(0, None, Some(&mut data)).ok()? };
        (!data.is_null()).then_some((buffer, data.cast_const().cast()))
    }

    fn new(host: &crate::host::Host) -> Option<Reader> {
        let (buffer, data) = Self::mapped_buffer(host, PIECE)?;
        // SAFETY: plain object creation; the read-back buffer stays mapped
        // for as long as it lives.
        let made = unsafe {
            (|| -> windows::core::Result<Reader> {
                let allocator: ID3D12CommandAllocator = host
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_COPY,
                    &allocator,
                    None,
                )?;
                list.Close()?;
                let event = CreateEventW(None, false, false, None)?;
                Ok(Reader {
                    allocator,
                    list,
                    buffer,
                    data,
                    capacity: PIECE,
                    event,
                    extra: Extra(0),
                })
            })()
        };
        match made {
            Ok(reader) => Some(reader),
            Err(e) => {
                tracing::warn!(error = %e, "no list to read title memory on the card back with");
                None
            }
        }
    }

    /// Grows the buffer if `len` needs it. Returns whether the buffer was
    /// replaced, so the read that paid for the allocation is kept out of the
    /// early copy-rate verdict.
    fn grow(&mut self, host: &crate::host::Host, len: usize) -> bool {
        let capacity = len.min(BATCH).next_multiple_of(PIECE);
        if capacity <= self.capacity || !batch_on() {
            return false;
        }
        // Reserve the entire new buffer while the old one is still alive.
        if EXTRA
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                let want = used + capacity as u64;
                (want <= EXTRA_LIMIT).then_some(want)
            })
            .is_err()
        {
            return false;
        }
        let (release, grew) = if let Some((buffer, data)) = Self::mapped_buffer(host, capacity) {
            let old = self.capacity;
            // The thread completes every submitted copy before reusing its
            // reader. An uncertain submission abandons the reader entirely.
            self.buffer = buffer;
            self.data = data;
            self.capacity = capacity;
            self.extra.0 = (capacity - PIECE) as u64;
            (old, true)
        } else {
            (capacity, false)
        };
        EXTRA.fetch_sub(release as u64, Ordering::AcqRel);
        grew
    }

    /// Copies `n` bytes of `mirror` from `offset` into the buffer and waits
    /// for it. `Err(true)`: the copy was sent and did not end in time.
    fn copy(
        &self,
        queue: &Queue,
        mirror: &ID3D12Resource,
        offset: u64,
        n: usize,
    ) -> Result<(), bool> {
        // SAFETY: an allocator and a list of this thread's alone, whose last
        // copy has ended (each is waited for); live resources; a fence and an
        // event of ours.
        unsafe {
            self.allocator.Reset().map_err(|_| false)?;
            self.list.Reset(&self.allocator, None).map_err(|_| false)?;
            self.list
                .CopyBufferRegion(&self.buffer, 0, mirror, offset, n as u64);
            self.list.Close().map_err(|_| false)?;
            let list: ID3D12CommandList = self.list.cast().map_err(|_| false)?;
            let value = {
                let mut sent = queue.sent.lock().unwrap_or_else(|e| e.into_inner());
                queue.queue.ExecuteCommandLists(&[Some(list)]);
                *sent += 1;
                // (Sent without its signal it may still run: as late.)
                queue.queue.Signal(&queue.fence, *sent).map_err(|_| true)?;
                *sent
            };
            // Asked in a loop first, the thread given up between asks:
            // a copy takes 0.05-3 ms, and the event came a wake of
            // vkd3d-proton's fence thread later than the copy ended.
            let asked = std::time::Instant::now();
            while queue.fence.GetCompletedValue() < value {
                if asked.elapsed() >= SPIN {
                    queue
                        .fence
                        .SetEventOnCompletion(value, self.event)
                        .map_err(|_| true)?;
                    let timeout = LONGEST_MS * n.div_ceil(PIECE) as u32;
                    if WaitForSingleObject(self.event, timeout) != WAIT_OBJECT_0 {
                        return Err(true);
                    }
                    break;
                }
                std::thread::yield_now();
            }
        }
        Ok(())
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: our own event.
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

thread_local! {
    static READER: RefCell<Option<Reader>> = const { RefCell::new(None) };
}

/// Copies `len` bytes of title memory at `src` (on the card, at least in
/// part) into `dst` by copies the card makes, up to 16 MiB per fence.
/// False if it cannot: shorter than [`LEAST`], a part the card is not shown
/// (`crate::um::mirror_at`), no copy queue, a copy that failed or did not end
/// in time. Then `dst` holds nothing to go by, and the caller reads it.
///
/// What it reads is what the card's memory holds when the copy runs, as a
/// read of the processor's reads what it holds then: lists of the host's
/// still running may write it meanwhile either way.
pub(crate) fn read(src: usize, dst: *mut u8, len: usize) -> bool {
    if len < LEAST || !on() {
        return false;
    }
    let Some(host) = crate::host::made_host() else {
        return false;
    };
    let Some(queue) = queue(&host.device) else {
        return false;
    };
    let started = crate::clock::Instant::now();
    let mut setup = false;
    let read = READER.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            *cell = Reader::new(host);
            if cell.is_none() {
                OFF.store(true, Ordering::Relaxed);
                return false;
            }
            setup = true;
        }
        let reader = cell.as_mut().expect("a reader was made");
        setup |= reader.grow(host, len);
        let outcome = pieces(reader, queue, src, dst, len);
        if outcome == Err(true) {
            // The card may still write this thread's buffer: it is not used,
            // nor freed, again.
            OFF.store(true, Ordering::Relaxed);
            std::mem::forget(cell.take());
            tracing::warn!(
                "a copy of title memory on the card did not end in time: the processor reads it from now on"
            );
        }
        outcome.is_ok()
    });
    if !read {
        return false;
    }
    // The first read, or the one that grows the buffer, pays for allocation;
    // judging the copy rate on it would make a fast card look slow.
    if !setup {
        PULLED[0].fetch_add(len as u64, Ordering::Relaxed);
        PULLED[1].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    judge_copies();
    true
}

/// [`read`]'s copies, each into `dst` once it ended.
/// `Err(true)`: one was sent and did not end in time.
fn pieces(
    reader: &Reader,
    queue: &Queue,
    src: usize,
    dst: *mut u8,
    len: usize,
) -> Result<(), bool> {
    let mut at = 0;
    while at < len {
        let ((mirror, offset), n) = next_copy(len - at, reader.capacity, |n| {
            crate::um::mirror_at((src + at) as u64, n as u64)
        })
        .ok_or(false)?;
        if let Err(late) = reader.copy(queue, &mirror, offset, n) {
            if late {
                // The queue may still read this resource. The reader and
                // its destination are also retained in that case.
                std::mem::forget(mirror);
            }
            return Err(late);
        }
        // SAFETY: `n` bytes of the mapped buffer the copy just filled, into
        // the caller's `len` bytes.
        unsafe { std::ptr::copy_nonoverlapping(reader.data, dst.add(at), n) };
        at += n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_verdict_turns_off_only_clear_losses() {
        const MIB: u64 = 1 << 20;
        let sample = |mib: u64, mbps: u64| (mib * MIB, mib * MIB / mbps);

        // The reporter's numbers: copies at 14-31 MB/s, processor 329 MB/s.
        for mbps in [14, 31] {
            let (bytes, micros) = sample(8, mbps);
            assert!(verdict(bytes, micros, 329), "{mbps} MB/s at 8 MiB");
        }
        let (bytes, _) = sample(8, 14);
        assert!(!verdict(bytes - 1, (bytes - 1) / 14, 329));

        // A card where copies are genuinely faster stays on.
        for mib in [8, 64] {
            let (bytes, micros) = sample(mib, 75);
            assert!(!verdict(bytes, micros, 43), "75 MB/s at {mib} MiB");
        }

        // The 64 MiB rule still catches the narrower loss.
        let (bytes, micros) = sample(8, 52);
        assert!(!verdict(bytes, micros, 43));
        let (bytes, micros) = sample(64, 52);
        assert!(verdict(bytes, micros, 43));

        // Unknown or fast processor reads leave the choice alone.
        let (bytes, micros) = sample(64, 14);
        assert!(!verdict(bytes, micros, 0));
        assert!(!verdict(bytes, micros, 1000));
        assert!(!verdict(bytes, 0, 329));
    }

    #[test]
    fn larger_reads_preserve_the_old_mirror_coverage_and_copy_order() {
        fn plan(
            from: usize,
            bytes: usize,
            capacity: usize,
            mirror: usize,
        ) -> (usize, Vec<(usize, usize)>) {
            let mut at = from;
            let mut copies = Vec::new();
            while at < from + bytes {
                let Some((source, n)) = next_copy(from + bytes - at, capacity, |n| {
                    (at / mirror == (at + n - 1) / mirror).then_some(at)
                }) else {
                    break;
                };
                copies.push((source, n));
                at += n;
            }
            (at, copies)
        }

        let mut random = 17u64;
        for _ in 0..8192 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let from = (random as usize & 31) * (PIECE / 2);
            let bytes = 1 + ((random >> 8) as usize & (8 * BATCH - 1));
            let mirror = PIECE * (1 + ((random >> 32) as usize & 7));
            let (old_end, _) = plan(from, bytes, PIECE, mirror);
            for capacity in [2 * PIECE, 3 * PIECE, BATCH] {
                let (new_end, copies) = plan(from, bytes, capacity, mirror);
                assert_eq!(new_end, old_end);
                let mut next = from;
                for (offset, copied) in copies {
                    assert_eq!(next, offset);
                    assert!((1..=capacity).contains(&copied));
                    next += copied;
                }
                assert_eq!(next, old_end);
            }
        }
        for (mib, old_count, grouped_count) in [(20, 5, 2), (60, 15, 4)] {
            let size = mib << 20;
            assert_eq!(plan(0, size, PIECE, size).1.len(), old_count);
            assert_eq!(plan(0, size, BATCH, size).1.len(), grouped_count);
        }
    }

    /// Copies are kept only where they are clearly faster than the
    /// processor's reads; an unmeasured speed leaves them alone.
    #[test]
    fn copies_are_kept_only_where_clearly_faster() {
        assert!(worth_it(5_700, 100));
        assert!(!worth_it(50, 90));
        // Play here: copies at 75 MB/s, the processor at 43.
        assert!(worth_it(75, 43));
        assert!(!worth_it(52, 43));
        assert!(worth_it(0, 0));
    }

    /// Title memory on the card read back by the card's copies holds what was
    /// written there, at lengths that cut and do not cut [`PIECE`], and how
    /// long that takes beside the processor's reads (ignored: it needs the
    /// card and the RADV that setup.sh builds; `--ignored --nocapture`).
    #[test]
    #[ignore]
    fn reads_title_memory_on_the_card_back() {
        const BYTES: usize = 3 * PIECE + 12345;
        let Some(at) = crate::um::own(BYTES, true) else {
            println!("no title memory on the card here");
            return;
        };
        assert!(crate::um::touches_card(at, BYTES));
        let pattern: Vec<u8> = (0..BYTES).map(|i| (i * 31 + i / 4099) as u8).collect();
        // SAFETY: our own title memory, `BYTES` long.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), at as *mut u8, BYTES) };
        let _ = crate::host::host();
        // (The first makes the queue and this thread's buffer.)
        assert!(read(at, vec![0u8; LEAST].as_mut_ptr(), LEAST));
        for (from, len) in [
            (0, LEAST),
            (64, 4 * LEAST),
            (128, 16 * LEAST),
            (17, PIECE),
            (4096, 2 * PIECE + 999),
            (0, BYTES),
        ] {
            let mut got = vec![0u8; len];
            let started = crate::clock::Instant::now();
            assert!(
                read(at + from, got.as_mut_ptr(), len),
                "read back {len} bytes"
            );
            let card = started.elapsed();
            assert!(got == pattern[from..from + len], "{len} bytes from {from}");
            let started = crate::clock::Instant::now();
            // SAFETY: as above.
            assert!(unsafe {
                crate::safecopy::read_wc(got.as_mut_ptr(), (at + from) as *const u8, len)
            });
            let processor = started.elapsed();
            println!(
                "{:>8} KiB: the card's copy {:.2} ms, the processor {:.2} ms",
                len >> 10,
                card.as_secs_f64() * 1e3,
                processor.as_secs_f64() * 1e3
            );
        }
        assert!(!read(at, std::ptr::null_mut(), LEAST - 1));
    }
}
