//! Placed views of the formats the title aliases, as draws sample them: how
//! old what their slot shows is (best1204o, the ghost).
//!
//! The title packs light as R9G9B9E5 into R32_UINT targets its compute
//! shaders write and samples them through R9G9B9E5 views placed at the
//! targets' addresses (`crate::resource::alias_lookup`): on the host each
//! such view has a texture of its own, brought up to date by a copy from the
//! target each list (`crate::texture::alias`). A slot shows one host copy of
//! the view's texture; when that copy is let go or replaced (the texture
//! pool's moves, `VICTORY_POOL_MOVE`), the copies go into the new one and a
//! slot made before goes on showing the old one, frozen, unless something
//! makes it again. Slots the draws read through their tables are made again
//! only when the title writes another record there, which it never does for
//! these: the depth of field's half-size scene, moved under the load-in's
//! memory pressure, showed the load-in's picture for the session (the ghost,
//! and the phone's backdrop blur, which is that layer).
//!
//! For each sample of such a view ([`sampled`]): the host copy its slot
//! shows, and when a copy on the host last brought that one up to date. A
//! five-second line ([`line`]) and a warning once a view
//! (`VICTORY_PLACED_REFRESH` makes such slots again: [`judge`]).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::descriptor::View;
use crate::descriptor::host::HostHeap;
use crate::host::HostList;

/// Formats of placed views an alias copy went into, a bit each (below 128):
/// R11G11B10 (26) and R9G9B9E5 (67) from the start.
static ALIASED: [AtomicU64; 2] = [AtomicU64::new(1 << 26), AtomicU64::new(1 << (67 - 64))];

/// A placed view of `format` was brought up to date by an alias copy.
pub(crate) fn aliased_format(format: u32) {
    if let Some(word) = ALIASED.get(format as usize / 64) {
        let bit = 1u64 << (format % 64);
        if word.load(Relaxed) & bit == 0 {
            word.fetch_or(bit, Relaxed);
        }
    }
}

/// Whether placed views of `format` are looked at ([`ALIASED`]).
pub(crate) fn is_aliased_format(format: u32) -> bool {
    ALIASED
        .get(format as usize / 64)
        .is_some_and(|word| word.load(Relaxed) & 1 << (format % 64) != 0)
}

/// Frames after which what a slot shows counts as stale.
pub(crate) const STALE_FRAMES: u64 = 120;

/// What [`judge`] needs of a placed view's texture (from
/// `crate::resource::PlacedState`). Frames are plus one, 0: never.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    /// The raw host texture its host copy is now.
    pub(crate) current: usize,
    /// When an alias copy last went into that copy.
    pub(crate) refreshed: u64,
    /// When an alias copy last went into the view's texture at all.
    pub(crate) alias_copied: u64,
    /// When its last host copy was let go or replaced, and when an alias
    /// copy had last gone into that one.
    pub(crate) replaced: u64,
    pub(crate) replaced_refreshed: u64,
}

/// What a sample of a placed view found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    /// Alias copies keep it up to date.
    pub(crate) fed: bool,
    /// Its slot shows another host texture than its host copy now (one let
    /// go or replaced, or a stand-in).
    pub(crate) shows_other: bool,
    /// Frames since a copy on the host last brought what the slot shows up
    /// to date (`None`: never).
    pub(crate) age: Option<u64>,
    /// Fed, and what the slot shows is older than [`STALE_FRAMES`] or was
    /// never brought up to date.
    pub(crate) stale: bool,
    /// The slot is to be made again from its record
    /// (`HostHeap::texture_slot_reshow`): with the switch, a fed view whose
    /// slot shows another texture while its host copy now was copied into
    /// this frame or the last.
    pub(crate) reshow: bool,
}

/// What a draw's sample at `frame` of a placed view whose texture is `seen`
/// finds, through a slot that shows the raw host texture `shown` (0:
/// nothing), with `refresh` (`VICTORY_PLACED_REFRESH`) on or off.
pub(crate) fn judge(frame: u64, shown: usize, seen: &Seen, refresh: bool) -> Verdict {
    let now = frame + 1;
    let fed = seen.alias_copied != 0;
    let shows_other = shown != 0 && shown != seen.current;
    let last = if shows_other {
        seen.replaced_refreshed
    } else {
        seen.refreshed
    };
    let age = (last != 0).then(|| now.saturating_sub(last));
    let stale = fed && age.is_none_or(|age| age > STALE_FRAMES);
    let current_fresh = seen.refreshed != 0 && now.saturating_sub(seen.refreshed) <= 1;
    Verdict {
        fed,
        shows_other,
        age,
        stale,
        reshow: refresh && fed && shows_other && current_fresh,
    }
}

/// A view looked at ([`sampled`]): the five-second line it was last
/// counted in, by what, and whether it was said.
#[derive(Default)]
struct Entry {
    window: u64,
    counted: u8,
    warned: bool,
}

/// What [`line`] says of the last five seconds.
#[derive(Default)]
struct Window {
    id: u64,
    sampled: u64,
    fed: u64,
    never: u64,
    stale: u64,
    shows_other: u64,
    asked: u64,
    /// The oldest fed one: age, address, format, width, height.
    oldest: Option<(u64, u64, u32, u64, u32)>,
}

struct Book {
    views: HashMap<usize, Entry>,
    window: Window,
}

static BOOK: Mutex<Option<Book>> = Mutex::new(None);

/// Slots made again ([`reshown`]) since the last line, and warnings since
/// the start.
static RESHOWN: AtomicU64 = AtomicU64::new(0);
static WARNED: AtomicU64 = AtomicU64::new(0);
/// Since the start: stale views found, and slots asked to be made again.
static TOTALS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

const COUNTED_SAMPLED: u8 = 1;
const COUNTED_FED: u8 = 2;
const COUNTED_NEVER: u8 = 4;
const COUNTED_STALE: u8 = 8;
const COUNTED_OTHER: u8 = 16;

/// A draw reads `view` through slot `slot` of `host` in `list` (after the
/// alias copy `crate::draw` records for it): a placed view of a format the
/// title aliases is looked at ([`judge`]), counted for [`line`], said once
/// if stale, and its slot made again if [`judge`] says so.
pub(crate) fn sampled(list: &HostList, host: &HostHeap, slot: u32, view: &View) {
    const BUFFER: u32 = 1;
    let View::Placed(false, words, desc) = view else {
        return;
    };
    if words[0] == BUFFER || !is_aliased_format(words[8]) {
        return;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let Some(placed) = crate::resource::texture_at_made(address, words) else {
        return;
    };
    let this = placed.this();
    let Some(state) = crate::resource::placed_state(this) else {
        return;
    };
    let seen = Seen {
        current: state.current,
        refreshed: state.refreshed,
        alias_copied: state.alias_copied,
        replaced: state.replaced,
        replaced_refreshed: state.replaced_refreshed,
    };
    let shown = host.kept_raw(slot);
    let frame = crate::frame::current();
    let verdict = judge(frame, shown, &seen, crate::resource::placed_refresh());
    let asked = verdict.reshow && host.texture_slot_reshow(list, slot);
    if asked {
        TOTALS[1].fetch_add(1, Relaxed);
    }
    let say = {
        let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        let book = book.get_or_insert_with(|| Book {
            views: HashMap::new(),
            window: Window::default(),
        });
        if book.views.len() >= 1 << 14 {
            book.views.clear();
        }
        let w = &mut book.window;
        w.asked += u64::from(asked);
        let entry = book.views.entry(this as usize).or_default();
        if entry.window != w.id + 1 {
            entry.window = w.id + 1;
            entry.counted = 0;
        }
        let mut count = |bit: u8, n: &mut u64| {
            if entry.counted & bit == 0 {
                entry.counted |= bit;
                *n += 1;
            }
        };
        count(COUNTED_SAMPLED, &mut w.sampled);
        if verdict.fed {
            count(COUNTED_FED, &mut w.fed);
            let age = verdict.age.unwrap_or(frame + 1);
            if w.oldest.is_none_or(|o| age > o.0) {
                w.oldest = Some((age, address, state.format, state.width, state.height));
            }
        } else {
            count(COUNTED_NEVER, &mut w.never);
        }
        if verdict.stale {
            count(COUNTED_STALE, &mut w.stale);
        }
        if verdict.shows_other {
            count(COUNTED_OTHER, &mut w.shows_other);
        }
        let say = verdict.stale && !entry.warned;
        if say {
            entry.warned = true;
        }
        say
    };
    if say {
        TOTALS[0].fetch_add(1, Relaxed);
        if WARNED.fetch_add(1, Relaxed) < 64 {
            let why = match state.replaced_why {
                crate::resource::REPLACED_BY_POOL_MOVE => {
                    "moved out of a texture block (VICTORY_POOL_MOVE)"
                }
                crate::resource::REPLACED_FOR_LEVELS => "replaced by one with more levels",
                crate::resource::REPLACED_AS_IDLE => "let go as idle",
                _ => "never",
            };
            tracing::warn!(
                view = ?this,
                address = format_args!("{address:#x}"),
                size = format_args!("{}x{}", state.width, state.height),
                format = state.format,
                levels = state.levels,
                source = format_args!("{:#x}", state.alias_source),
                source_address = format_args!("{:#x}", state.source_address),
                slot,
                slot_shows_other_copy = verdict.shows_other,
                shown_last_refresh_frame = (if verdict.shows_other {
                    state.replaced_refreshed
                } else {
                    state.refreshed
                })
                .checked_sub(1),
                age_frames = verdict.age,
                current_copy_refresh_frame = state.refreshed.checked_sub(1),
                last_alias_copy_frame = state.alias_copied.checked_sub(1),
                host_copy_replaced_frame = state.replaced.checked_sub(1),
                replaced_why = why,
                copy_destination = state.copy_destination,
                host_wrote = state.host_wrote,
                remake_asked = asked,
                placed_refresh = crate::resource::placed_refresh(),
                frame,
                "stale placed view: a draw samples a view the title aliases through a slot showing a picture no copy has brought up to date for long (the ghost)"
            );
        }
    }
}

/// Slots [`sampled`] asked for were made again (`HostHeap`'s pass).
pub(crate) fn reshown(n: u64) {
    if n != 0 {
        RESHOWN.fetch_add(n, Relaxed);
    }
}

/// The five-second line of [`sampled`]'s counts.
pub(crate) fn line() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 5000
        || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err()
    {
        return;
    }
    let w = {
        let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(book) = book.as_mut() else {
            return;
        };
        let id = book.window.id + 1;
        std::mem::replace(
            &mut book.window,
            Window {
                id,
                ..Window::default()
            },
        )
    };
    let oldest = w.oldest.map_or_else(
        || "-".to_string(),
        |(age, address, format, width, height)| {
            format!("{age} frames ({address:#x} f{format} {width}x{height})")
        },
    );
    tracing::info!(
        "stale placed views (5 s, placed_refresh={}): sampled {}, fed by alias copies {}, never refreshed since load {}, stale (over {STALE_FRAMES} frames) {}, slot showing another copy {}, oldest age {oldest}; slots asked to be made again {}, made {}; since the start stale {} and asked {}",
        u8::from(crate::resource::placed_refresh()),
        w.sampled,
        w.fed,
        w.never,
        w.stale,
        w.shows_other,
        w.asked,
        RESHOWN.swap(0, Relaxed),
        TOTALS[0].load(Relaxed),
        TOTALS[1].load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: usize = 0x1000;
    const NEW: usize = 0x2000;

    /// The ghost: the copy was moved at frame 700 (last copied into at
    /// 699), the copies go into the new one every frame, the slot still
    /// shows the old one at frame 6670.
    fn moved() -> Seen {
        Seen {
            current: NEW,
            refreshed: 6671,
            alias_copied: 6671,
            replaced: 701,
            replaced_refreshed: 700,
        }
    }

    #[test]
    fn a_slot_left_on_a_moved_copy_is_stale_and_made_again_with_the_switch() {
        let v = judge(6670, OLD, &moved(), true);
        assert!(v.fed && v.shows_other && v.stale && v.reshow, "{v:?}");
        assert_eq!(v.age, Some(5971));
        let off = judge(6670, OLD, &moved(), false);
        assert!(
            off.stale && !off.reshow,
            "without the switch it is only said"
        );
    }

    #[test]
    fn a_slot_showing_the_copy_the_alias_copies_go_into_is_fresh() {
        let v = judge(6670, NEW, &moved(), true);
        assert!(v.fed && !v.shows_other && !v.stale && !v.reshow, "{v:?}");
        assert_eq!(v.age, Some(0));
        // A null slot shows nothing old.
        assert!(!judge(6670, 0, &moved(), true).shows_other);
    }

    #[test]
    fn a_slot_is_made_again_only_while_its_copy_now_is_kept_up_to_date() {
        // The copy now was last copied into long ago (its target lost):
        // making the slot from it shows nothing newer.
        let lost = Seen {
            refreshed: 3000,
            alias_copied: 3000,
            ..moved()
        };
        let v = judge(6670, OLD, &lost, true);
        assert!(v.stale && !v.reshow, "{v:?}");
        // Copied into last frame: yes.
        let last = Seen {
            refreshed: 6670,
            ..moved()
        };
        assert!(judge(6670, OLD, &last, true).reshow);
    }

    #[test]
    fn views_the_title_fills_are_counted_never_refreshed_not_stale() {
        let title = Seen {
            current: NEW,
            ..Seen::default()
        };
        let v = judge(6670, NEW, &title, true);
        assert!(!v.fed && !v.stale && !v.reshow && v.age.is_none(), "{v:?}");
        // Fed once, its target gone since: stale, and said.
        let lost = Seen {
            current: NEW,
            refreshed: 100,
            alias_copied: 100,
            ..Seen::default()
        };
        let v = judge(6670, NEW, &lost, true);
        assert!(v.stale && !v.shows_other && v.age == Some(6571), "{v:?}");
        // A copy moved before any alias copy went into it: never refreshed.
        let v = judge(
            6670,
            OLD,
            &Seen {
                replaced: 5,
                replaced_refreshed: 0,
                ..moved()
            },
            false,
        );
        assert!(v.stale && v.age.is_none(), "{v:?}");
    }

    #[test]
    fn the_aliased_formats_start_with_r9g9b9e5_and_r11g11b10_and_grow() {
        assert!(is_aliased_format(67) && is_aliased_format(26));
        assert!(!is_aliased_format(200) && !is_aliased_format(127));
        aliased_format(127);
        assert!(is_aliased_format(127));
        aliased_format(500);
        assert!(!is_aliased_format(500));
    }
}
