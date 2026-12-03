//! Presented frames written to PNG files, to see what reaches the screen:
//! with `VICTORY_CAPTURE=<folder>`, every frame whose number is a power of
//! two (the frames the log reports) is saved as `frame-<n>.png`, at half
//! size. Only in builds with diagnostics.

use std::path::PathBuf;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// The folder frames go to, if capturing.
pub(crate) fn folder() -> Option<&'static PathBuf> {
    static FOLDER: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOLDER
        .get_or_init(|| std::env::var_os("VICTORY_CAPTURE").map(PathBuf::from))
        .as_ref()
}

/// Frames listed in `VICTORY_CAPTURE_FRAMES` (comma-separated): saved
/// too, and their draws traced at debug level.
pub(crate) fn listed(n: u64) -> bool {
    static LIST: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    let named = LIST
        .get_or_init(|| {
            let list = std::env::var("VICTORY_CAPTURE_FRAMES").unwrap_or_default();
            list.split(',')
                .filter_map(|f| f.trim().parse().ok())
                .collect()
        })
        .contains(&n);
    // `VICTORY_CAPTURE_WORLD`: also the 2nd and the 6th frame after the first
    // one that ran 500 draws or more (a title's first 3D frames: their
    // numbers depend on how long the menus were shown), and the 30th and
    // the 80th (the title opens with a cutscene made in the
    // engine: later shots of it, in case the first is dark by design).
    //
    // `VICTORY_CAPTURE_WORLD_ALSO` (comma-separated): more frames counted
    // from that first one (the title's blue patches show from
    // about the 118th frame on, when the window's model has arrived and
    // the reflections hold values: none of the four above has them).
    static ALSO: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    let also = ALSO.get_or_init(|| {
        let list = std::env::var("VICTORY_CAPTURE_WORLD_ALSO").unwrap_or_default();
        list.split(',')
            .filter_map(|f| f.trim().parse().ok())
            .collect()
    });
    let first = WORLD.load(std::sync::atomic::Ordering::Relaxed);
    let after = n.wrapping_sub(first);
    // A file named `go` in the folder: the third and the sixth frame after
    // the one that finds it (someone playing brings what is to be seen onto
    // the screen and then asks; no frame number is known ahead).
    let asked = ASKED.load(std::sync::atomic::Ordering::Relaxed);
    let asked = asked != u64::MAX && [3, 6].contains(&n.wrapping_sub(asked));
    named
        || asked
        || first != u64::MAX && ([2, 6, 30, 80].contains(&after) || also.contains(&after))
}

/// The frame that found the `go` file ([`listed`]).
static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// With a capture folder, for the frames [`listed`]: `what` is added to
/// the frame's `frame-<n>-ops.txt`, one line per draw, dispatch, copy or
/// drop in the order recorded (the title records on several threads, so
/// lines of different lists interleave; each names its list). The file
/// says which pass writes which target, to find the pass whose output
/// stays empty.
#[cfg(feature = "diagnostics")]
pub(crate) fn op(list: usize, what: impl FnOnce() -> String) {
    use std::io::Write;
    let frame = crate::queue::presented() + 1;
    if !listed(frame) && !trace_lists(frame) {
        // Before the world: the last lines are kept, and written out when
        // it starts (`before-world-ops.txt`): what the title drew just
        // before (the title shows a title card there, whose text
        // did not show).
        if world_on() && WORLD.load(std::sync::atomic::Ordering::Relaxed) == u64::MAX {
            // At most 300 lines of a frame: the world's first frame alone
            // (thousands of operations, recorded before it is known to be
            // the world's) pushed everything before it out.
            static IN_FRAME: std::sync::Mutex<(u64, u32)> = std::sync::Mutex::new((0, 0));
            {
                let mut in_frame = IN_FRAME.lock().unwrap_or_else(|e| e.into_inner());
                if in_frame.0 != frame {
                    *in_frame = (frame, 0);
                }
                in_frame.1 += 1;
                if in_frame.1 > 300 {
                    return;
                }
            }
            let what = what();
            let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
            if ring.len() >= RING_LINES {
                ring.pop_front();
            }
            ring.push_back(format!("frame {frame} list {list:#x} {what}"));
        }
        return;
    }
    let Some(folder) = folder() else {
        return;
    };
    // One file a frame, kept open while others are written: threads that
    // record frames side by side write lines of both in turn. The lines
    // are numbered across the files, in the order written.
    static FILES: std::sync::Mutex<(u64, Vec<(u64, std::fs::File)>)> =
        std::sync::Mutex::new((0, Vec::new()));
    let what = what();
    let mut files = FILES.lock().unwrap_or_else(|e| e.into_inner());
    if !files.1.iter().any(|f| f.0 == frame) {
        let Ok(made) = std::fs::File::create(folder.join(format!("frame-{frame}-ops.txt"))) else {
            return;
        };
        files.1.push((frame, made));
        if files.1.len() > 8 {
            files.1.remove(0);
        }
    }
    files.0 += 1;
    let n = files.0;
    if let Some((_, f)) = files.1.iter_mut().find(|f| f.0 == frame) {
        let _ = writeln!(f, "{n} list {list:#x} {what}");
    }
}

/// The last lines of [`op`] before the world.
#[cfg(feature = "diagnostics")]
static RING: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
#[cfg(feature = "diagnostics")]
const RING_LINES: usize = 6000;

/// Whether `VICTORY_CAPTURE_WORLD` is set.
fn world_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_WORLD").is_some())
}

/// The first frame that ran 500 draws or more (`VICTORY_CAPTURE_WORLD`).
static WORLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// At the present of `frame`: the draws run on the host so far.
pub(crate) fn frame_drew(frame: u64, drawn: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let before = LAST.swap(drawn, Relaxed);
    if let Some(go) = folder().map(|f| f.join("go"))
        && go.exists()
        && std::fs::remove_file(&go).is_ok()
    {
        ASKED.store(frame, Relaxed);
        tracing::info!(frame, "capture asked for: frames {} and {}", frame + 3, frame + 6);
    }
    #[cfg(feature = "diagnostics")]
    places_armed(frame, drawn.saturating_sub(before));
    if world_on()
        && drawn.saturating_sub(before) >= 500
        && WORLD
            .compare_exchange(u64::MAX, frame, Relaxed, Relaxed)
            .is_ok()
    {
        tracing::info!(
            frame,
            "the first frame of 500 draws or more: frames {} and {} are captured",
            frame + 2,
            frame + 6
        );
        #[cfg(feature = "diagnostics")]
        if let Some(folder) = folder() {
            let lines: Vec<String> =
                std::mem::take(&mut *RING.lock().unwrap_or_else(|e| e.into_inner())).into();
            let _ = std::fs::write(
                folder.join("before-world-ops.txt"),
                lines.join(
                    "
",
                ),
            );
        }
    }
}

/// `VICTORY_TRACE_PLACES="x:y/x:y"` (screen fractions 0..1, at most 2;
/// `,` and `;` work too where the launcher allows them) with
/// `VICTORY_CAPTURE=<folder>` (diagnostics builds): the trace of
/// [`trace`] is armed without `go` or a hot texel, `VICTORY_TRACE_WORLD_AT`
/// frames (default 1500) after the first frame of 500 draws or more: every
/// screen-shaped texture a pass reads or writes in the two traced frames has
/// a box read back at those places, before its first use in a list and
/// after each operation that writes it (`trace-probe-*.bin`,
/// `trace-probe.txt`, the ops in `frame-<n>-ops.txt`). For the HW RT "ghost"
/// (local/scratch/hwrt-ghost.md): a frozen picture over the walls is a
/// texture some pass reads that nothing writes any more; this names it,
/// and `local/scratch/ghosttrace.py` turns the boxes into pictures.
#[cfg(feature = "diagnostics")]
fn places_armed(frame: u64, drew: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static PLACES: std::sync::OnceLock<Vec<(f32, f32)>> = std::sync::OnceLock::new();
    static AT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static FIRST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let places = PLACES.get_or_init(|| {
        let list = std::env::var("VICTORY_TRACE_PLACES").unwrap_or_default();
        list.split([';', '/'])
            .filter_map(|p| {
                let (x, y) = p.split_once([',', ':'])?;
                let (x, y) = (x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?);
                ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
            })
            .take(2)
            .collect()
    });
    if places.is_empty() || folder().is_none() {
        return;
    }
    if drew >= 500 {
        let _ = FIRST.compare_exchange(u64::MAX, frame, Relaxed, Relaxed);
    }
    let first = FIRST.load(Relaxed);
    let at = *AT.get_or_init(|| {
        std::env::var("VICTORY_TRACE_WORLD_AT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1500)
    });
    if first == u64::MAX || frame != first.saturating_add(at) || TRACED.load(Relaxed) != u64::MAX {
        return;
    }
    let mut trace = TRACE.lock().unwrap_or_else(|e| e.into_inner());
    let trace = trace.get_or_insert_with(Trace::default);
    trace.places = places.clone();
    // Frames frame+2 and frame+3: what is recorded in them, from the start.
    TRACED.store(frame + 2, Relaxed);
    tracing::info!(frame, traced = frame + 2, ?places, "trace: places armed (VICTORY_TRACE_PLACES)");
}

/// Whether frame `n` is saved.
pub(crate) fn wanted(n: u64) -> bool {
    // Before the world, with `VICTORY_CAPTURE_WORLD`: every 16th frame too
    // (small pictures of menus, loading screens and title cards).
    let before_world = world_on()
        && n.is_multiple_of(16)
        && WORLD.load(std::sync::atomic::Ordering::Relaxed) == u64::MAX;
    // In the world: every 8th frame's picture, a timeline of the opening
    // cutscene (its shots do not fall on the same frame numbers from run to
    // run, so single frames cannot be compared between runs).
    let first = WORLD.load(std::sync::atomic::Ordering::Relaxed);
    let in_world = world_on() && first != u64::MAX && n > first && (n - first).is_multiple_of(8);
    folder().is_some() && (n.is_power_of_two() || listed(n) || before_world || in_world)
}

/// Saves 8-bit RGBA or BGRA rows (`pitch` bytes apart) as frame `n`.
pub(crate) fn save(n: u64, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) {
    save_as(&format!("frame-{n}"), width, height, pitch, bgra, rows);
}

/// Saves 8-bit RGBA or BGRA rows as `<name>.png`, at half size.
fn save_as(name: &str, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) {
    let Some(folder) = folder() else { return };
    let (w, h) = ((width / 2).max(1), (height / 2).max(1));
    // Filter byte 0 per row, then RGB of every other pixel of every other row.
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        let row = &rows[(2 * y).min(height as usize - 1) * pitch..];
        for x in 0..w as usize {
            let p = &row[(2 * x).min(width as usize - 1) * 4..][..3];
            if bgra {
                raw.extend([p[2], p[1], p[0]]);
            } else {
                raw.extend_from_slice(p);
            }
        }
    }
    let png = encode(w, h, &raw);
    let path = folder.join(format!("{name}.png"));
    match std::fs::write(&path, png) {
        Ok(()) => tracing::info!(path = %path.display(), "frame saved"),
        Err(e) => tracing::warn!(error = %e, path = %path.display(), "frame not saved"),
    }
}

/// A PNG of `width * height` pixels of 8-bit RGB.
pub(crate) fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let row = width as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in rgb.chunks_exact(row.max(1)) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    encode(width, height, &raw)
}

/// A PNG of rows of RGB, each behind its filter byte.
fn encode(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, rc) = zlib_rs::compress_slice(&mut compressed, raw, zlib_rs::DeflateConfig::new(3));
    debug_assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let crc = crc32(&png[start..]);
    png.extend(crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Records a copy of `texture` (in the copy-source state) into a
/// readback buffer.
pub(crate) fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    read_back_of(device, list, texture, 0)
}

/// As [`read_back`], of subresource `sub` (the stencil plane of a
/// one-level, one-slice depth-stencil texture is subresource 1).
fn read_back_of(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    sub: u32,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0;
    // SAFETY: a live texture; outputs for one subresource.
    unsafe {
        let desc = texture.GetDesc();
        device.GetCopyableFootprints(
            &desc,
            sub,
            1,
            0,
            Some(&mut footprint),
            None,
            None,
            Some(&mut total),
        );
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: sub,
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        Some((buffer, footprint))
    }
}

/// Saves a frame read back by [`read_back`] (8-bit color only).
pub(crate) fn save_read_back(
    frame: u64,
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) {
    let f = footprint.Footprint;
    let bgra = match f.Format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => false,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => true,
        other => {
            tracing::warn!(format = other.0, "frame not saved: not 8-bit color");
            return;
        }
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished (every submission is waited for); the
    // mapping spans the footprint's rows.
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let len = f.RowPitch as usize * f.Height as usize;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), len);
        save(frame, f.Width, f.Height, f.RowPitch as usize, bgra, rows);
        buffer.Unmap(0, None);
    }
}

/// With `VICTORY_DUMP_TARGETS` set: title textures the frames listed in
/// `VICTORY_CAPTURE_FRAMES` render to or write, in first-use order, saved
/// at that frame's present as `frame-<n>-<i>-<resource>-<w>x<h>-f<format>.png`
/// (what each holds at the end of the frame; formats normalized to show
/// structure: floats scaled by their largest value, depth by its range).
/// The host copies are held: the title may release a target before the
/// frame is presented.
static TARGETS: std::sync::Mutex<Vec<(usize, std::sync::Arc<crate::resource::HostTexture>)>> =
    std::sync::Mutex::new(Vec::new());

fn dump_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| folder().is_some() && crate::switch::on("VICTORY_DUMP_TARGETS"))
}

/// Notes a title texture the frame being built renders to or writes.
pub(crate) fn note_target(resource: crate::object::This) {
    if resource.is_null() || !dump_on() || !listed(crate::queue::presented() + 1) {
        return;
    }
    let mut targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if !targets.iter().any(|&(r, _)| r == resource as usize)
        && let Some(copy) = crate::resource::host_copy(resource)
    {
        targets.push((resource as usize, copy));
    }
}

/// At the present of frame `frame`: saves the noted targets.
pub(crate) fn dump_targets(frame: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let targets = std::mem::take(&mut *TARGETS.lock().unwrap_or_else(|e| e.into_inner()));
    let Some(host) = crate::host::host() else {
        return;
    };
    for (i, (resource, copy)) in targets.iter().enumerate() {
        let texture = &copy.texture;
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        if d.SampleDesc.Count > 1 || d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
            continue;
        }
        // Every submission has run; the dump's list moves it there and back.
        let state = copy.state.load(Relaxed);
        dump_one(
            host,
            texture,
            state,
            frame,
            i,
            *resource as crate::object::This,
            &d,
        );
    }
}

#[cfg(feature = "diagnostics")]
const PROBE_BOX: (u32, u32) = (64, 32);

/// Boxes around the texels of the target last converted by [`to_rgba`]
/// that stand far above the rest or are no number.
#[cfg(feature = "diagnostics")]
static HOT: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());

/// A box of a texture read back, during the traced frames, ahead of a
/// list's first use of it and after every operation that writes it: which
/// operation first puts there a value that is no number, and what its
/// inputs held there.
#[cfg(feature = "diagnostics")]
struct Probe {
    resource: usize,
    place: usize,
    size: (u32, u32),
    format: i32,
    at: (u32, u32),
    footprint: D3D12_SUBRESOURCE_FOOTPRINT,
    slot_bytes: u64,
    slots: usize,
    buffer: ID3D12Resource,
    taken: Vec<(usize, u64)>,
    full: bool,
}

// SAFETY: a free-threaded interface pointer.
#[cfg(feature = "diagnostics")]
unsafe impl Send for Probe {}

#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct Trace {
    /// Where on the screen (0..1) the boxes are.
    places: Vec<(f32, f32)>,
    probes: Vec<Probe>,
    /// A texture's probes (none: not one to probe).
    of: std::collections::HashMap<usize, Vec<usize>>,
    /// How many times each host list was sent (its recordings apart).
    sent: std::collections::HashMap<usize, u64>,
    bytes: u64,
    read: bool,
}

#[cfg(feature = "diagnostics")]
static TRACE: std::sync::Mutex<Option<Trace>> = std::sync::Mutex::new(None);
/// The first of the two traced frames.
#[cfg(feature = "diagnostics")]
static TRACED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
#[cfg(feature = "diagnostics")]
const TRACE_BYTES: u64 = 640 << 20;

/// Whether frame `n`'s operations are listed for the trace (its two
/// frames and the two after, for what was recorded in them to be sent).
#[cfg(feature = "diagnostics")]
fn trace_lists(n: u64) -> bool {
    let first = TRACED.load(std::sync::atomic::Ordering::Relaxed);
    first != u64::MAX && n.wrapping_sub(first) <= 3
}

/// Whether what is recorded now is traced.
#[cfg(feature = "diagnostics")]
pub(crate) fn traced_now() -> bool {
    let first = TRACED.load(std::sync::atomic::Ordering::Relaxed);
    first != u64::MAX && (crate::queue::presented() + 1).wrapping_sub(first) <= 1
}

/// At the dump of the third frame after `go`: where the main picture
/// (`i`'s, if it is) holds what is no number or stands far above the rest
/// is traced in the sixth and seventh.
#[cfg(feature = "diagnostics")]
fn probe_arm(frame: u64, i: usize, resource: crate::object::This, f: &D3D12_SUBRESOURCE_FOOTPRINT) {
    use std::sync::atomic::Ordering::Relaxed;
    let hot = std::mem::take(&mut *HOT.lock().unwrap_or_else(|e| e.into_inner()));
    let asked = ASKED.load(Relaxed);
    if hot.is_empty()
        || asked == u64::MAX
        || frame.wrapping_sub(asked) != 3
        || !matches!(f.Format.0, 9 | 10 | 26)
        || f.Width < 1280
    {
        return;
    }
    let mut trace = TRACE.lock().unwrap_or_else(|e| e.into_inner());
    let trace = trace.get_or_insert_with(Trace::default);
    for (x, y) in hot {
        let place = (
            (x as f32 + PROBE_BOX.0 as f32 / 2.0) / f.Width as f32,
            (y as f32 + PROBE_BOX.1 as f32 / 2.0) / f.Height as f32,
        );
        if trace.places.len() >= 2
            || trace
                .places
                .iter()
                .any(|p| (p.0 - place.0).abs() < 0.06 && (p.1 - place.1).abs() < 0.08)
        {
            continue;
        }
        tracing::info!(target = i, ?resource, x, y, ?place, "trace: a place followed through the frame");
        trace.places.push(place);
    }
    if !trace.places.is_empty() {
        TRACED.store(asked + 6, Relaxed);
    }
}

#[cfg(feature = "diagnostics")]
fn read_back_buffer(device: &ID3D12Device, bytes: u64) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
    }
    buffer
}

/// The probes of title texture `resource`, made at its first use in the
/// traced frames: one per place, if it is a one-sample 2D texture of a
/// float format in the screen's shape.
#[cfg(feature = "diagnostics")]
fn probes_of(trace: &mut Trace, resource: usize) -> Vec<usize> {
    if let Some(known) = trace.of.get(&resource) {
        return known.clone();
    }
    let mut made = Vec::new();
    let texture = crate::resource::host_made(resource as crate::object::This);
    let host = crate::host::host();
    if let (Some(texture), Some(host)) = (texture, host) {
        // SAFETY: a live texture.
        let d = unsafe { texture.GetDesc() };
        let texel: u32 = match d.Format.0 {
            1 | 2 => 16,
            9 | 10 | 15 | 16 => 8,
            // (8- and 10-bit colour too: the ghost hunt's frozen picture
            // may be held in any of them.)
            24 | 27 | 28 | 29 | 87 | 91 => 4,
            26 | 33 | 34 | 39 | 41 => 4,
            53 | 54 => 2,
            _ => 0,
        };
        let (w, h) = (d.Width as u32, d.Height);
        let shaped = h > 0 && (w as f32 / h as f32 - 16.0 / 9.0).abs() < 0.03;
        if texel != 0
            && shaped
            && w >= 60
            && d.SampleDesc.Count == 1
            && d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
            && !d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
        {
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            // SAFETY: a description of a live texture; one output.
            unsafe {
                host.device
                    .GetCopyableFootprints(&d, 0, 1, 0, Some(&mut footprint), None, None, None);
            }
            let main = matches!(d.Format.0, 9 | 10) && w >= 1280;
            let (bw, bh) = (PROBE_BOX.0.min(w), if main { PROBE_BOX.1 } else { 16 }.min(h));
            let slots: usize = if main { 1024 } else { 384 };
            let pitch = (bw * texel).next_multiple_of(256);
            let slot_bytes = u64::from(pitch * bh).next_multiple_of(512);
            for place in 0..trace.places.len() {
                let (px, py) = trace.places[place];
                let at = (
                    ((px * w as f32) as u32).saturating_sub(bw / 2).min(w - bw),
                    ((py * h as f32) as u32).saturating_sub(bh / 2).min(h - bh),
                );
                let bytes = slot_bytes * slots as u64;
                if trace.bytes + bytes > TRACE_BYTES {
                    tracing::warn!(resource = format_args!("{resource:#x}"), "trace: no memory left for more boxes");
                    break;
                }
                let Some(buffer) = read_back_buffer(&host.device, bytes) else {
                    break;
                };
                trace.bytes += bytes;
                made.push(trace.probes.len());
                trace.probes.push(Probe {
                    resource,
                    place,
                    size: (w, h),
                    format: d.Format.0,
                    at,
                    footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: footprint.Footprint.Format,
                        Width: bw,
                        Height: bh,
                        Depth: 1,
                        RowPitch: pitch,
                    },
                    slot_bytes,
                    slots,
                    buffer,
                    taken: Vec::new(),
                    full: false,
                });
            }
        }
    }
    trace.of.insert(resource, made.clone());
    made
}

/// Around an operation of `list` in the traced frames. `when` "before":
/// the boxes of the textures it writes (`written`) and reads (`read`) go
/// to their next slots, if this recording of the list took none of them
/// yet (what earlier lists left there). Any other `when`, after the
/// operation: the boxes of `written` go to their next slots.
#[cfg(feature = "diagnostics")]
pub(crate) fn trace(list: &crate::host::HostList, written: &[usize], read: &[usize], when: &str) {
    if !traced_now() {
        return;
    }
    let id = std::ptr::from_ref(list) as usize;
    let before = when == "before";
    let (mut taken, mut seen) = (Vec::new(), Vec::new());
    {
        let mut guard = TRACE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(trace) = guard.as_mut() else { return };
        if trace.read {
            return;
        }
        let recording = (id, trace.sent.get(&id).copied().unwrap_or(0));
        let mut uses: Vec<(usize, bool)> = Vec::new();
        for &resource in written {
            if resource != 0 && !uses.contains(&(resource, false)) {
                uses.push((resource, false));
            }
        }
        if before {
            for &resource in read {
                if resource != 0 && !uses.iter().any(|u| u.0 == resource) {
                    uses.push((resource, true));
                }
            }
        }
        for (resource, reading) in uses {
            for index in probes_of(trace, resource) {
                let p = &mut trace.probes[index];
                if before && p.taken.contains(&recording) {
                    continue;
                }
                if p.taken.len() >= p.slots {
                    p.full = true;
                    continue;
                }
                let Some((texture, state)) = list.state_now(resource as crate::object::This) else {
                    continue;
                };
                let state = D3D12_RESOURCE_STATES(state as i32);
                let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
                let slot = p.taken.len();
                // SAFETY: an open list, a live texture the list's states
                // hold, a buffer the probe holds; borrowed pointers in the
                // locations.
                unsafe {
                    if state != copy {
                        list.list
                            .ResourceBarrier(&[crate::host::transition(texture, state, copy)]);
                    }
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&p.buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: slot as u64 * p.slot_bytes,
                                Footprint: p.footprint,
                            },
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    let area = D3D12_BOX {
                        left: p.at.0,
                        top: p.at.1,
                        front: 0,
                        right: p.at.0 + p.footprint.Width,
                        bottom: p.at.1 + p.footprint.Height,
                        back: 1,
                    };
                    list.list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&area));
                    if state != copy {
                        list.list
                            .ResourceBarrier(&[crate::host::transition(texture, copy, state)]);
                    }
                }
                p.taken.push(recording);
                if reading {
                    seen.push(format!("{index}:{slot}"));
                } else {
                    taken.push(format!("{index}:{slot}"));
                }
            }
        }
    }
    if !taken.is_empty() {
        op(id, || format!("PROBE {when} {}", taken.join(" ")));
    }
    if !seen.is_empty() {
        op(id, || format!("PROBE seen {}", seen.join(" ")));
    }
}

/// The host lists `lists` go to the card now, in this order.
#[cfg(feature = "diagnostics")]
pub(crate) fn sent(lists: impl Iterator<Item = usize>) {
    if !trace_lists(crate::queue::presented() + 1) {
        return;
    }
    let lists: Vec<usize> = lists.collect();
    let mut guard = TRACE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(trace) = guard.as_mut() else { return };
    for &l in &lists {
        *trace.sent.entry(l).or_default() += 1;
    }
    let read = trace.read;
    let text: Vec<String> = lists.iter().map(|l| format!("{l:#x}")).collect();
    op(0, || format!("EXEC{} {}", if read { " late" } else { "" }, text.join(" ")));
}

/// Whether [`trace_read`] is due at the present of `frame`.
#[cfg(feature = "diagnostics")]
pub(crate) fn trace_reads(frame: u64) -> bool {
    let first = TRACED.load(std::sync::atomic::Ordering::Relaxed);
    first != u64::MAX && frame.wrapping_sub(first) == 2
}

/// At the present of the frame after the two traced, with every
/// submission run: every box's slots go to `trace-probe-<index>.bin`, and
/// what each is to `trace-probe.txt`. The buffers stay: lists recorded in
/// those frames and not sent yet still copy into them.
#[cfg(feature = "diagnostics")]
pub(crate) fn trace_read(frame: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let first = TRACED.load(Relaxed);
    if first == u64::MAX || frame.wrapping_sub(first) != 2 {
        return;
    }
    let Some(folder) = folder() else { return };
    let mut guard = TRACE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(trace) = guard.as_mut() else { return };
    if trace.read {
        return;
    }
    trace.read = true;
    let mut text = String::new();
    for (i, (x, y)) in trace.places.iter().enumerate() {
        text.push_str(&format!("place {i} {x} {y}\n"));
    }
    for (index, p) in trace.probes.iter().enumerate() {
        let bytes = p.taken.len() * p.slot_bytes as usize;
        let mut data = std::ptr::null_mut();
        // SAFETY: every submission has run; the mapping spans the buffer.
        unsafe {
            if p.buffer.Map(0, None, Some(&mut data)).is_err() {
                continue;
            }
            let all = std::slice::from_raw_parts(data.cast::<u8>(), bytes);
            let _ = std::fs::write(folder.join(format!("trace-probe-{index}.bin")), all);
            p.buffer.Unmap(0, None);
        }
        text.push_str(&format!(
            "probe {index} resource {:#x} format {} size {} {} place {} at {} {} box {} {} pitch {} slot_bytes {} slots {} full {}\n",
            p.resource,
            p.format,
            p.size.0,
            p.size.1,
            p.place,
            p.at.0,
            p.at.1,
            p.footprint.Width,
            p.footprint.Height,
            p.footprint.RowPitch,
            p.slot_bytes,
            p.taken.len(),
            p.full
        ));
    }
    // What each probed texture is to the title and to us: where its title
    // memory is, its description's flags (0: the title fills it), whether a
    // host copy or resolve wrote it (then it is never uploaded again).
    let mut seen = std::collections::HashSet::new();
    for p in &trace.probes {
        if !seen.insert(p.resource) {
            continue;
        }
        let this = p.resource as crate::object::This;
        let (at, flags) = crate::resource::texture_memory(this).map_or((0, u32::MAX), |(at, d)| {
            // SAFETY: 56 bytes in the description's layout (word 12: flags).
            let words = unsafe { std::ptr::from_ref(&d).cast::<[u32; 14]>().read_unaligned() };
            (at as u64, words[12])
        });
        text.push_str(&format!(
            "resource {:#x} memory {at:#x} flags {flags:#x} title_fills {} host_wrote {}\n",
            p.resource,
            crate::resource::title_fills(this),
            crate::texture::host_wrote(p.resource),
        ));
    }
    for (resource, probes) in &trace.of {
        if probes.is_empty() {
            let d = crate::resource::host_made(*resource as crate::object::This)
                // SAFETY: a live texture.
                .map(|t| unsafe { t.GetDesc() });
            text.push_str(&match d {
                Some(d) => format!("unprobed {resource:#x} {}x{} f{}\n", d.Width, d.Height, d.Format.0),
                None => format!("unprobed {resource:#x} no texture\n"),
            });
        }
    }
    let _ = std::fs::write(folder.join("trace-probe.txt"), text);
    let boxes = trace.probes.len();
    let megabytes = trace.bytes >> 20;
    drop(guard);
    op(0, || "PROBE READ".into());
    tracing::info!(frame, boxes, megabytes, "trace: read");
}

fn dump_one(
    host: &crate::host::Host,
    texture: &ID3D12Resource,
    state: u32,
    frame: u64,
    i: usize,
    resource: crate::object::This,
    d: &D3D12_RESOURCE_DESC,
) {
    let Ok(list) = host.new_list() else { return };
    let state = D3D12_RESOURCE_STATES(crate::host::legal_state(texture, state) as i32);
    let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
    // SAFETY: an open list of ours and a live texture.
    let read = unsafe {
        if state != copy {
            list.list
                .ResourceBarrier(&[crate::host::transition(texture, state, copy)]);
        }
        let read = read_back(&host.device, &list.list, texture);
        // The stencil plane of a depth-stencil target, which the title's
        // lighting reads (material class in the low bits; 0x08 "inside a
        // room", which the lamps of a room are multiplied by): the plane
        // after the depth plane of a one-level, one-slice texture.
        let stencil = (matches!(d.Format.0, 19..=22 | 44..=47)
            && d.MipLevels == 1
            && d.DepthOrArraySize == 1)
            .then(|| read_back_of(&host.device, &list.list, texture, 1))
            .flatten();
        if state != copy {
            list.list
                .ResourceBarrier(&[crate::host::transition(texture, copy, state)]);
        }
        (read, stencil)
    };
    let (read, stencil) = read;
    list.close();
    host.execute(&[&list]);
    if let Some((buffer, footprint)) = stencil {
        stencil_values(&buffer, &footprint, frame, resource);
    }
    let Some((buffer, footprint)) = read else {
        return;
    };
    let f = footprint.Footprint;
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished; the mapping spans the footprint's rows.
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let pitch = f.RowPitch as usize;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * f.Height as usize);
        // A 24-bit depth plane comes back as 32-bit words: which depth values
        // (low 24 bits) and which top bytes it holds, the most common first.
        if matches!(d.Format.0, 44..=47) {
            let mut depths = std::collections::HashMap::<u32, u32>::new();
            let mut tops = std::collections::HashMap::<u32, u32>::new();
            for y in 0..f.Height as usize {
                for x in 0..f.Width as usize {
                    let at = y * pitch + x * 4;
                    let w = u32::from_le_bytes(rows[at..at + 4].try_into().unwrap_or([0; 4]));
                    *depths.entry(w & 0xff_ffff).or_default() += 1;
                    *tops.entry(w >> 24).or_default() += 1;
                }
            }
            let most = |m: std::collections::HashMap<u32, u32>| {
                let mut v: Vec<(u32, u32)> = m.into_iter().collect();
                v.sort_by_key(|e| std::cmp::Reverse(e.1));
                (v.len(), v.into_iter().take(12).collect::<Vec<_>>())
            };
            tracing::info!(?resource, depths = ?most(depths), top_bytes = ?most(tops), "24-bit depth plane values (value, texels)");
        }
        tracing::info!(frame, i, ?resource, width = d.Width, height = d.Height, "target");
        if let Some(rgba) = to_rgba(
            f.Format.0 as u32,
            f.Width as usize,
            f.Height as usize,
            pitch,
            rows,
        ) {
            let name = format!(
                "frame-{frame}-{i:02}-{resource:?}-{}x{}-f{}",
                d.Width, d.Height, d.Format.0
            );
            save_as(&name, f.Width, f.Height, f.Width as usize * 4, false, &rgba);
            #[cfg(feature = "diagnostics")]
            probe_arm(frame, i, resource, &f);
        } else {
            tracing::info!(format = f.Format.0, ?resource, "target not dumped: format");
        }
        buffer.Unmap(0, None);
    }
}

/// Logs which values a stencil plane read back by [`read_back_of`] holds
/// (the most common first), how many texels have each of its bits, and the
/// box of the texels with bit 3 (0x08).
fn stencil_values(
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    frame: u64,
    resource: crate::object::This,
) {
    let f = footprint.Footprint;
    let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished; the mapping spans the footprint's rows of
    // one byte a texel, the last row without its padding.
    unsafe {
        if h == 0 || w == 0 || buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * (h - 1) + w);
        let mut values = [0u32; 256];
        let mut bits = [0u32; 8];
        // Left, top, right, bottom of the texels with bit 3.
        let mut inside = [u32::MAX, u32::MAX, 0, 0];
        for y in 0..h {
            for (x, &v) in rows[y * pitch..y * pitch + w].iter().enumerate() {
                values[usize::from(v)] += 1;
                for (bit, count) in bits.iter_mut().enumerate() {
                    *count += u32::from(v >> bit & 1);
                }
                if v & 8 != 0 {
                    inside = [
                        inside[0].min(x as u32),
                        inside[1].min(y as u32),
                        inside[2].max(x as u32),
                        inside[3].max(y as u32),
                    ];
                }
            }
        }
        let mut most: Vec<(usize, u32)> = values
            .iter()
            .copied()
            .enumerate()
            .filter(|v| v.1 != 0)
            .collect();
        most.sort_by_key(|v| std::cmp::Reverse(v.1));
        most.truncate(16);
        tracing::info!(
            frame,
            ?resource,
            width = w,
            height = h,
            values = ?most,
            texels_with_bit = ?bits,
            bit3_box = ?inside,
            "stencil plane values (value, texels)"
        );
        buffer.Unmap(0, None);
    }
}

fn half(h: u16) -> f32 {
    let (sign, exp, man) = (
        (h >> 15) as u32,
        ((h >> 10) & 0x1f) as i32,
        (h & 0x3ff) as f32,
    );
    let v = match exp {
        0 => man * 2f32.powi(-24),
        31 => f32::INFINITY,
        e => (1.0 + man / 1024.0) * 2f32.powi(e - 15),
    };
    if sign == 1 { -v } else { v }
}

/// A float packed in `bits` with a 5-bit exponent and `man` mantissa bits
/// (the 11- and 10-bit floats of R11G11B10).
fn small_float(bits: u32, man: u32) -> f32 {
    let (exp, m) = ((bits >> man) & 0x1f, (bits & ((1 << man) - 1)) as f32);
    match exp {
        0 => m / (1 << man) as f32 * 2f32.powi(-14),
        31 => f32::INFINITY,
        e => (1.0 + m / (1 << man) as f32) * 2f32.powi(e as i32 - 15),
    }
}

/// Converts host-format rows to opaque 8-bit RGBA for the RGB dump. Byte
/// colors and packed 16-bit BGR use their full channel range. Other formats
/// scale to the highest finite value, with single channels shown in grey
/// from their lowest to highest value. Returns `None` for unhandled formats.
fn to_rgba(format: u32, w: usize, h: usize, pitch: usize, rows: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(w * h * 4);
    let px = |x: usize, y: usize, n: usize| &rows[y * pitch + x * n..][..n];
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
    let u32_at =
        |b: &[u8], i: usize| u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap_or([0; 4]));
    // Channel values as floats, then scaled.
    type Decode = Box<dyn Fn(&[u8]) -> [f32; 3]>;
    let (n, decode): (usize, Decode) = match format {
        27..=32 => {
            for y in 0..h {
                for x in 0..w {
                    let p = px(x, y, 4);
                    out.extend([p[0], p[1], p[2], 255]);
                }
            }
            return Some(out);
        }
        // B8G8R8A8 and B8G8R8X8 (89 is R10G10B10_XR_BIAS_A2, below).
        87 | 88 | 90..=93 => {
            for y in 0..h {
                for x in 0..w {
                    let p = px(x, y, 4);
                    out.extend([p[2], p[1], p[0], 255]);
                }
            }
            return Some(out);
        }
        // B5G6R5, B5G5R5A1 and B4G4R4A4 store blue in the low bits.
        85 | 86 | 115 => {
            let (rb_bits, green_bits) = match format {
                85 => (5, 6),
                86 => (5, 5),
                _ => (4, 4),
            };
            let unorm8 = |value: u16, bits: u32| {
                let max = (1u16 << bits) - 1;
                (((value & max) * 255 + max / 2) / max) as u8
            };
            for y in 0..h {
                for x in 0..w {
                    let word = u16_at(px(x, y, 2), 0);
                    out.extend([
                        unorm8(word >> (rb_bits + green_bits), rb_bits),
                        unorm8(word >> rb_bits, green_bits),
                        unorm8(word, rb_bits),
                        255,
                    ]);
                }
            }
            return Some(out);
        }
        23..=25 | 89 => (
            4,
            Box::new(move |b| {
                let v = u32_at(b, 0);
                [
                    (v & 0x3ff) as f32,
                    (v >> 10 & 0x3ff) as f32,
                    (v >> 20 & 0x3ff) as f32,
                ]
            }),
        ),
        26 => (
            4,
            Box::new(move |b| {
                let v = u32_at(b, 0);
                [
                    small_float(v & 0x7ff, 6),
                    small_float(v >> 11 & 0x7ff, 6),
                    small_float(v >> 22, 5),
                ]
            }),
        ),
        9..=10 => (
            8,
            Box::new(move |b| [half(u16_at(b, 0)), half(u16_at(b, 1)), half(u16_at(b, 2))]),
        ),
        11..=14 => (
            8,
            Box::new(move |b| [0, 1, 2].map(|i| f32::from(u16_at(b, i)))),
        ),
        33..=34 => (
            4,
            Box::new(move |b| [half(u16_at(b, 0)), half(u16_at(b, 1)), 0.0]),
        ),
        1..=2 => (
            16,
            Box::new(move |b| [0, 1, 2].map(|i| f32::from_bits(u32_at(b, i)))),
        ),
        15..=16 => (
            8,
            Box::new(move |b| {
                [
                    f32::from_bits(u32_at(b, 0)),
                    f32::from_bits(u32_at(b, 1)),
                    0.0,
                ]
            }),
        ),
        35..=38 => (
            4,
            Box::new(move |b| [f32::from(u16_at(b, 0)), f32::from(u16_at(b, 1)), 0.0]),
        ),
        48..=52 => (
            2,
            Box::new(move |b| [f32::from(b[0]), f32::from(b[1]), 0.0]),
        ),
        // Single channels (and depth planes): shown as grey.
        39..=43 => (4, Box::new(move |b| [f32::from_bits(u32_at(b, 0)); 3])),
        19..=22 => (8, Box::new(move |b| [f32::from_bits(u32_at(b, 0)); 3])),
        44..=47 => (4, Box::new(move |b| [(u32_at(b, 0) & 0xff_ffff) as f32; 3])),
        53..=54 => (2, Box::new(move |b| [half(u16_at(b, 0)); 3])),
        55..=59 => (2, Box::new(move |b| [f32::from(u16_at(b, 0)); 3])),
        60..=65 => (1, Box::new(move |b| [f32::from(b[0]); 3])),
        _ => return None,
    };
    let values: Vec<[f32; 3]> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| decode(px(x, y, n)))
        .collect();
    let grey = matches!(format, 19..=22 | 39..=47 | 53..=65);
    let finite = values.iter().flatten().copied().filter(|v| v.is_finite());
    let (low, high) = if grey {
        finite.fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(v), h.max(v)))
    } else {
        (0.0, finite.fold(0.0f32, f32::max))
    };
    let range = (high - low).max(1e-20);
    // How much of the target holds anything: a lit scene and one bright
    // lamp on black have the same highest value.
    let above = values
        .iter()
        .filter(|v| v.iter().any(|c| c.is_finite() && *c > low))
        .count();
    let nonzero_percent = above as f32 * 100.0 / values.len().max(1) as f32;
    // Where the highest value is, how far it stands above the rest (the
    // value 999 of 1000 texels stay under), and what is no number at all:
    // one texel of a huge value is a point the title's bloom turns into a
    // ball of light.
    let top = |v: &[f32; 3]| v.iter().copied().filter(|c| c.is_finite()).fold(f32::MIN, f32::max);
    let highest_at = values
        .iter()
        .enumerate()
        .max_by(|a, b| top(a.1).total_cmp(&top(b.1)))
        .map(|(i, v)| (i % w.max(1), i / w.max(1), *v));
    let mut tops: Vec<f32> = values.iter().map(top).collect();
    tops.sort_unstable_by(f32::total_cmp);
    let p999 = tops.get(tops.len().saturating_sub(1) * 999 / 1000).copied().unwrap_or(0.0);
    let lowest = values.iter().flatten().copied().filter(|v| v.is_finite()).fold(f32::MAX, f32::min);
    let not_numbers = values.iter().filter(|v| v.iter().any(|c| !c.is_finite())).count();
    tracing::info!(format, low, high, nonzero_percent, lowest, p999, not_numbers, ?highest_at, "target values");
    #[cfg(feature = "diagnostics")]
    {
        let mut hot: Vec<(usize, usize)> = Vec::new();
        let (bw, bh) = (PROBE_BOX.0 as usize, PROBE_BOX.1 as usize);
        if matches!(format, 1..=2 | 9..=10 | 26)
            && w >= 256
            && h >= 128
            && (not_numbers > 0 || high > 1000.0 && high > 100.0 * p999)
        {
            let floor = (high * 0.25).max(100.0 * p999).max(1000.0);
            let mut over: Vec<(usize, f32)> = values
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let marked = (32768.0..=40928.0).contains(&v[2])
                        && v[2] % 32.0 == 0.0
                        && v[0].fract() == 0.0
                        && v[1].fract() == 0.0
                        && (0.0..=2047.0).contains(&v[0])
                        && (0.0..=2047.0).contains(&v[1]);
                    let worth = if marked {
                        f32::INFINITY
                    } else if v.iter().any(|c| !c.is_finite()) {
                        f32::MAX
                    } else {
                        top(v)
                    };
                    (i, worth)
                })
                .filter(|e| e.1 >= floor)
                .collect();
            over.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (i, _) in over {
                let (x, y) = (i % w, i / w);
                if hot
                    .iter()
                    .any(|&(bx, by)| (bx..bx + bw).contains(&x) && (by..by + bh).contains(&y))
                {
                    continue;
                }
                hot.push((
                    x.saturating_sub(bw / 2).min(w - bw),
                    y.saturating_sub(bh / 2).min(h - bh),
                ));
                if hot.len() == 6 {
                    break;
                }
            }
        }
        *HOT.lock().unwrap_or_else(|e| e.into_inner()) = hot;
    }
    // Small float colour targets (the 1x1 luminance and exposure targets):
    // every texel's four channels as numbers. The picture has no alpha and
    // eight bits a channel.
    if matches!(format, 1..=2 | 9..=10) && w * h <= 16 {
        for y in 0..h {
            for x in 0..w {
                let b = px(x, y, n);
                let texel: [f32; 4] = if n == 16 {
                    [0, 1, 2, 3].map(|i| f32::from_bits(u32_at(b, i)))
                } else {
                    [0, 1, 2, 3].map(|i| half(u16_at(b, i)))
                };
                tracing::info!(format, x, y, ?texel, "target texel");
            }
        }
    }
    // R32_UINT targets hold packed light (the title reads them back as
    // R9G9B9E5): as floats their low, high and share above the lowest say
    // nothing. How many texels hold any bit, and the highest channel value
    // of the packed reading.
    if format == 42 {
        let (mut set, mut packed_high) = (0usize, 0f32);
        for y in 0..h {
            for x in 0..w {
                let v = u32_at(px(x, y, 4), 0);
                set += usize::from(v != 0);
                let scale = 2f32.powi((v >> 27) as i32 - 24);
                for k in 0..3 {
                    packed_high = packed_high.max((v >> (9 * k) & 0x1ff) as f32 * scale);
                }
            }
        }
        let nonzero_bits_percent = set as f32 * 100.0 / (w * h).max(1) as f32;
        tracing::info!(
            format,
            nonzero_bits_percent,
            packed_high,
            "target values as packed light"
        );
        // The same words as plain numbers, by class. Tables of indices and
        // masks say nothing as floats or as packed light: in the title's
        // shadow-mask table 0 is a block in full shadow, a word up to 255
        // one value for the block, above that a block of the atlas, and all
        // ones a texel never written.
        let mut classes = [0usize; 6];
        let mut highest_below_ones = 0u32;
        for y in 0..h {
            for x in 0..w {
                let v = u32_at(px(x, y, 4), 0);
                classes[match v {
                    0 => 0,
                    1..=15 => 1,
                    16..=255 => 2,
                    256..=0x00ff_ffff => 3,
                    u32::MAX => 5,
                    _ => 4,
                }] += 1;
                if v != u32::MAX {
                    highest_below_ones = highest_below_ones.max(v);
                }
            }
        }
        tracing::info!(
            format,
            width = w,
            height = h,
            zero = classes[0],
            one_to_15 = classes[1],
            to_255 = classes[2],
            to_24_bits = classes[3],
            larger = classes[4],
            all_ones = classes[5],
            highest_below_ones,
            "target values as words"
        );
    }
    // Float colours (scene light) go through a cube root: scaled linearly,
    // a night scene under one lamp of 50 units came out all black.
    let curved = matches!(format, 1..=2 | 9..=10 | 26);
    for v in values {
        let c = v.map(|c| {
            let t = ((c - low) / range).clamp(0.0, 1.0);
            ((if curved { t.cbrt() } else { t }) * 255.0) as u8
        });
        out.extend([c[0], c[1], c[2], 255]);
    }
    Some(out)
}

/// Pixels per side of the grid [`probe`] reads.
const GRID: u32 = 4;
/// Bytes between the grid's pixels in the readback buffer (placement
/// alignment).
const SLOT: u64 = 512;

/// Records copies of a grid of pixels of `texture` (8-bit color, in the
/// copy-source state) into a readback buffer, to tell black frames.
pub(crate) fn probe(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<ID3D12Resource> {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    if !matches!(d.Format.0, 27..=29 | 87 | 90 | 91) {
        return None;
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: SLOT * u64::from(GRID * GRID),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        for i in 0..GRID * GRID {
            let (x, y) = (
                (2 * (i % GRID) + 1) * d.Width as u32 / (2 * GRID),
                (2 * (i / GRID) + 1) * d.Height / (2 * GRID),
            );
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffer),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: SLOT * u64::from(i),
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: d.Format,
                            Width: 1,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let pixel = D3D12_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + 1,
                bottom: y + 1,
                back: 1,
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&pixel));
        }
        Some(buffer)
    }
}

/// Whether every pixel [`probe`] read is (near) black.
pub(crate) fn black(buffer: &ID3D12Resource) -> bool {
    let mut data = std::ptr::null_mut();
    // SAFETY: the copies finished (every submission is waited for).
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return false;
        }
        let bytes =
            std::slice::from_raw_parts(data.cast::<u8>(), (SLOT * u64::from(GRID * GRID)) as usize);
        let level = bytes
            .chunks(SLOT as usize)
            .flat_map(|pixel| pixel[..3].iter().copied())
            .max()
            .unwrap_or(0);
        buffer.Unmap(0, None);
        let mut levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
        if levels.len() == 12 {
            levels.pop_front();
        }
        levels.push_back(level);
        level < 8
    }
}

/// The brightest probed channel of the last frames, oldest first: a fade
/// darkens over several, a glitch drops at once.
static LEVELS: std::sync::Mutex<std::collections::VecDeque<u8>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

pub(crate) fn recent_levels() -> Vec<u8> {
    let levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    levels.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn crc_matches_the_png_check_value() {
        assert_eq!(super::crc32(b"IEND"), 0xae42_6082);
    }

    #[test]
    fn packed_bgr_targets_preserve_color_and_skip_row_padding() {
        // Each 2x2 target has red, green, blue and a mixed color. The first
        // row has a padding word, and alpha bits do not affect the RGB dump.
        for (format, words, mixed) in [
            (85, [0xf800u16, 0x07e0, 0x001f, 0x8408], [132, 130, 66, 255]),
            (86, [0x7c00, 0x03e0, 0x801f, 0xc208], [132, 132, 66, 255]),
            (115, [0x0f00, 0x00f0, 0xf00f, 0xf841], [136, 68, 17, 255]),
        ] {
            let [red, green, blue, blend] = words;
            let rows = [red, green, 0xcafe, blue, blend]
                .map(u16::to_le_bytes)
                .concat();
            let expected = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], mixed].concat();
            assert_eq!(
                super::to_rgba(format, 2, 2, 6, &rows),
                Some(expected),
                "format {format}"
            );
        }
    }

    /// R16G16B16A16_UNORM is integers, not half floats; 89 is 10:10:10:2,
    /// not B8G8R8A8.
    #[test]
    fn unorm16_and_xr_bias_targets_decode_as_their_formats() {
        // Red 0x8000 (a half-float -0), green 0x4000, blue 0.
        let unorm16 = [0x00, 0x80, 0x00, 0x40, 0, 0, 0xff, 0xff];
        assert_eq!(
            super::to_rgba(11, 1, 1, 8, &unorm16),
            Some(vec![255, 127, 0, 255])
        );
        // Red 0x3ff, green 0x1ff, blue 0, alpha 3.
        let xr = (0x3ffu32 | 0x1ff << 10 | 3 << 30).to_le_bytes();
        assert_eq!(
            super::to_rgba(89, 1, 1, 4, &xr),
            Some(vec![255, 127, 0, 255])
        );
        // B8G8R8A8 still swaps to RGBA.
        assert_eq!(
            super::to_rgba(87, 1, 1, 4, &[1, 2, 3, 4]),
            Some(vec![3, 2, 1, 255])
        );
    }
}
