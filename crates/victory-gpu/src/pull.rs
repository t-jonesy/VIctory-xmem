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

/// Bytes one copy moves at most: each reading thread's read-back buffer.
const PIECE: usize = 4 << 20;

/// Milliseconds a copy may take; one that takes longer turns the card's
/// copies off for the run (its thread's buffer is never used again).
const LONGEST_MS: u32 = 2000;

/// Turned on by a copy that did not end in time.
static OFF: AtomicBool = AtomicBool::new(false);

/// Since the start: bytes read by copies of the card, and their
/// microseconds, waits included.
pub(crate) static PULLED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether reads of the card's memory go by its copies (`VICTORY_CARD_PULL=0`:
/// by the processor, as before).
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::live::CARD_PULL.on(|| {
        *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_PULL").is_none_or(|v| v != "0"))
    }) && !OFF.load(Ordering::Relaxed)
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
                    let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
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

/// A reading thread's list, read-back buffer and event.
struct Reader {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    buffer: ID3D12Resource,
    /// The buffer's mapping, [`PIECE`] bytes.
    data: *const u8,
    event: HANDLE,
}

impl Reader {
    fn new(host: &crate::host::Host) -> Option<Reader> {
        let buffer = host.read_back_buffer(PIECE as u64)?;
        crate::host::name(&buffer, || {
            "title memory on the card, read back (a thread's)".into()
        });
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
                let mut data = std::ptr::null_mut();
                buffer.Map(0, None, Some(&mut data))?;
                let event = CreateEventW(None, false, false, None)?;
                Ok(Reader {
                    allocator,
                    list,
                    buffer: buffer.clone(),
                    data: data.cast_const().cast(),
                    event,
                })
            })()
        };
        match made {
            Ok(reader) if !reader.data.is_null() => Some(reader),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %e, "no list to read title memory on the card back with");
                None
            }
        }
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
            if queue.fence.GetCompletedValue() < value {
                queue
                    .fence
                    .SetEventOnCompletion(value, self.event)
                    .map_err(|_| true)?;
                if WaitForSingleObject(self.event, LONGEST_MS) != WAIT_OBJECT_0 {
                    return Err(true);
                }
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
/// part) into `dst` by copies the card makes, [`PIECE`] bytes at a time.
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
    let read = READER.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            *cell = Reader::new(host);
            if cell.is_none() {
                OFF.store(true, Ordering::Relaxed);
                return false;
            }
        }
        let outcome = cell
            .as_ref()
            .map_or(Err(false), |reader| pieces(reader, queue, src, dst, len));
        if outcome == Err(true) {
            // The card may still write this thread's buffer: it is not used,
            // nor freed, again.
            OFF.store(true, Ordering::Relaxed);
            std::mem::forget(cell.take());
            tracing::warn!(
                ms = LONGEST_MS,
                "a copy of title memory on the card did not end in time: the processor reads it from now on"
            );
        }
        outcome.is_ok()
    });
    if !read {
        return false;
    }
    PULLED[0].fetch_add(len as u64, Ordering::Relaxed);
    PULLED[1].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    true
}

/// [`read`]'s copies, one [`PIECE`] at a time, each into `dst` once it ended.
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
        let n = (len - at).min(PIECE);
        let (mirror, offset) = crate::um::mirror_at((src + at) as u64, n as u64).ok_or(false)?;
        reader.copy(queue, &mirror, offset, n)?;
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
