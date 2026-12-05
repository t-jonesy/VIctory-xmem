//! Textures sampled while their host copy is blank (lod-black D2): a
//! texture whose upload read all-zero title memory is shown black (a zero
//! normal-map texel gives a NaN, which the NaN guard writes as 0) until a
//! later look finds it filled. Said once per texture (its address and
//! shape), with what may tell why its memory reads zero: whether the host
//! GPU wrote it by a copy (the bytes are only on the card), whether its
//! first page is still pending (never touched), whether the card holds its
//! pages, and how much of it is mapped; and once more if the third look
//! after the upload still finds it blank. At most [`FIRST_LINES`] and
//! [`STILL_LINES`] lines a session; the counters go on past them.
//!
//! In release builds: it is reached only when an upload or a look found
//! the memory blank (some 18,000 times in 40 minutes of play), and a
//! texture said is looked up in a set of at most [`FIRST_LINES`].

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::descriptor::View;

/// Lines for textures found blank the first time, and for those still
/// blank at the third look.
const FIRST_LINES: u64 = 150;
const STILL_LINES: u64 = 50;

/// Since the start: uploads or detiles that found a sampled texture's
/// memory blank; textures said so (first lines); textures still blank at
/// the third look after their upload (all, said or not); of those, said.
pub(crate) static BLANK_SEEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A texture: its address, width, height and levels.
type Key = (u64, u32, u32, u32);

/// The textures said, and whether their "still blank" line was said.
static SAID: Mutex<Option<std::collections::HashMap<Key, bool>>> = Mutex::new(None);

/// What is said of a blank texture.
struct Blank {
    source: &'static str,
    address: u64,
    width: u32,
    height: u32,
    /// Array layers (or depth) and levels.
    layers: u32,
    levels: u32,
    /// The DXGI format, or 0 where only the layout is known.
    format: u32,
    /// Bytes per element and texels per element side, where the format is
    /// not known (0 else).
    element: (u32, u32),
    first: u32,
    slot: Option<u32>,
    /// Bytes of title memory read for it (from its first level viewed).
    len: u64,
    /// Whether the host GPU wrote it by a copy (`crate::texture::host_wrote`,
    /// a copy origin there, or in the memory of a texture the host copied
    /// into): its bytes are then on the card only.
    copied: bool,
}

/// The texture of `view` (a slot's view): its address, resource
/// description words, and the first level viewed; `None` for buffers.
fn texture_of(view: &View) -> Option<(u64, [u32; 14], u32, bool)> {
    match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let copied = crate::texture::has_copy_origin(address, resource)
                || crate::texture::host_written_at(address);
            Some((address, *resource, crate::resource::first_mip(desc), copied))
        }
        View::Shader(object, desc) => {
            let this = *object as crate::object::This;
            let (at, words) = crate::resource::texture_memory(this)?;
            // SAFETY: 56 bytes in the description's layout.
            let words = unsafe {
                std::ptr::from_ref(&words)
                    .cast::<[u32; 14]>()
                    .read_unaligned()
            };
            let copied =
                crate::texture::host_wrote(*object) || crate::texture::host_written_at(at as u64);
            Some((
                at as u64,
                words,
                desc.map_or(0, |d| crate::resource::first_mip(&d)),
                copied,
            ))
        }
        _ => None,
    }
}

/// An upload for slot `slot` (holding `view`) of a texture picked by index
/// read its memory `[at, at + len)` all zero (`crate::draw`, where
/// `HEAP_TEXTURES_BLANK` counts it).
pub(crate) fn uploaded_blank(view: Option<&View>, slot: u32, at: u64, len: u64) {
    BLANK_SEEN[0].fetch_add(1, Relaxed);
    if BLANK_SEEN[1].load(Relaxed) >= FIRST_LINES {
        return;
    }
    let Some((address, words, first, copied)) = view.and_then(texture_of) else {
        return;
    };
    say(Blank {
        source: "upload of a texture picked by index",
        address: if address == 0 { at } else { address },
        width: words[4],
        height: words[6],
        layers: words[7] & 0xffff,
        levels: words[7] >> 16,
        format: words[8],
        element: (0, 0),
        first,
        slot: Some(slot),
        len,
        copied,
    });
}

/// A staging buffer was detiled from memory that read all zero
/// (`crate::texture`, its `detile`): a texture sampled through a table or
/// picked by index.
pub(crate) fn detiled_blank(
    memory: *const u8,
    desc: &victory_formats::texture::Desc,
    first: u32,
    len: usize,
) {
    BLANK_SEEN[0].fetch_add(1, Relaxed);
    if BLANK_SEEN[1].load(Relaxed) >= FIRST_LINES {
        return;
    }
    let address = memory as u64;
    say(Blank {
        source: "detile of a sampled texture",
        address,
        width: desc.width,
        height: desc.height,
        layers: desc.depth,
        levels: desc.mips,
        format: 0,
        element: (desc.element_bytes, desc.block),
        first,
        slot: None,
        len: len as u64,
        copied: crate::texture::host_written_at(address),
    });
}

/// Says `blank` if its texture was not said before.
fn say(blank: Blank) {
    let key = (blank.address, blank.width, blank.height, blank.levels);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        let said = said.get_or_insert_with(Default::default);
        if said.contains_key(&key) || BLANK_SEEN[1].load(Relaxed) >= FIRST_LINES {
            return;
        }
        said.insert(key, false);
        BLANK_SEEN[1].fetch_add(1, Relaxed);
    }
    let at = blank.address as usize;
    let mapped = crate::texture::mapped_bytes(at as *const u8, blank.len as usize);
    let pending = crate::um::lazy::pending(at);
    let on_card = crate::um::touches_card(at, blank.len as usize);
    tracing::info!(
        source = blank.source,
        address = format_args!("{:#x}", blank.address),
        size = format_args!("{}x{}", blank.width, blank.height),
        layers = blank.layers,
        format = blank.format,
        element_bytes = blank.element.0,
        block = blank.element.1,
        levels = blank.levels,
        first_level = blank.first,
        slot = blank.slot.map_or(-1, i64::from),
        bytes = blank.len,
        mapped_bytes = mapped,
        gpu_copied = blank.copied,
        first_page_pending = pending,
        on_card,
        "lod-black: a texture is sampled while its host copy is blank (its memory read all zero)"
    );
}

/// The look number `looks` after the upload of slot `slot`'s texture
/// (holding `view`), `[at, at + len)`, found its memory blank still. At the
/// third: counted, and said once for a texture said blank before.
pub(crate) fn still_blank(view: Option<&View>, slot: u32, looks: u8, at: u64, len: u64) {
    if looks != 3 {
        return;
    }
    BLANK_SEEN[2].fetch_add(1, Relaxed);
    if BLANK_SEEN[3].load(Relaxed) >= STILL_LINES {
        return;
    }
    let Some((address, words, first, copied)) = view.and_then(texture_of) else {
        return;
    };
    let address = if address == 0 { at } else { address };
    let key = (address, words[4], words[6], words[7] >> 16);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        match said.as_mut().and_then(|said| said.get_mut(&key)) {
            Some(still) if !*still => *still = true,
            _ => return,
        }
        BLANK_SEEN[3].fetch_add(1, Relaxed);
    }
    let mapped = crate::texture::mapped_bytes(at as *const u8, len as usize);
    tracing::info!(
        address = format_args!("{address:#x}"),
        size = format_args!("{}x{}", words[4], words[6]),
        format = words[8],
        levels = words[7] >> 16,
        first_level = first,
        slot,
        looks,
        bytes = len,
        mapped_bytes = mapped,
        gpu_copied = copied,
        first_page_pending = crate::um::lazy::pending(address as usize),
        on_card = crate::um::touches_card(address as usize, len as usize),
        "lod-black: a texture is still blank after 3 rechecks"
    );
}

/// Lines of [`filled_after_blank`] a session.
const FILLED_LINES: u64 = 200;

/// A look at slot `slot`'s texture (holding `view`), `[at, at + len)`,
/// whose memory read blank when it was uploaded or looked at last, found it
/// changed at `frame` (`notified`: told by the memory's watch, not read).
/// Said for R8 textures (the lod-black ring slots that stayed blank in the
/// ghost runs, ghost-1204l) and textures said blank before, once each, at
/// most [`FILLED_LINES`] a session; counted in the alias line.
pub(crate) fn filled_after_blank(
    view: Option<&View>,
    slot: u32,
    looks: u8,
    (at, len): (u64, u64),
    frame: u64,
    notified: bool,
) {
    static LINES: AtomicU64 = AtomicU64::new(0);
    if LINES.load(Relaxed) >= FILLED_LINES {
        return;
    }
    let Some((address, words, first, copied)) = view.and_then(texture_of) else {
        return;
    };
    let address = if address == 0 { at } else { address };
    // DXGI R8_TYPELESS to R8_SINT, A8_UNORM.
    let r8 = (60..=65).contains(&words[8]);
    let key = (address, words[4], words[6], words[7] >> 16);
    let said_blank = SAID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|said| said.contains_key(&key));
    if !r8 && !said_blank {
        return;
    }
    static SAID_FILLED: Mutex<Option<std::collections::HashSet<Key>>> = Mutex::new(None);
    if !SAID_FILLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert(key)
    {
        return;
    }
    LINES.fetch_add(1, Relaxed);
    #[cfg(windows)]
    crate::resource::ALIAS_COUNTS[6].fetch_add(1, Relaxed);
    tracing::info!(
        address = format_args!("{address:#x}"),
        size = format_args!("{}x{}", words[4], words[6]),
        format = words[8],
        levels = words[7] >> 16,
        first_level = first,
        slot,
        looks,
        frame,
        notified,
        bytes = len,
        gpu_copied = copied,
        r8,
        "lod-black: a slot whose texture read blank found it filled"
    );
}
