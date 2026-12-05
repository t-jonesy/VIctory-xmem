//! Live controls: tunables that change while the title runs, for measuring
//! one thing against another in the same scene. Nothing here does anything
//! unless `VICTORY_LIVE=<file>` names a file, which is read again five times
//! a second. It holds lines of `key=value` (`#` starts a comment); a key left
//! out goes back to what it was without the file.
//!
//! - the knobs of [`KNOBS`], whole numbers;
//! - `turn`, `throttle`: percent of the first pad's right stick sideways and
//!   right trigger, held down;
//! - `skip=<prefix>,<prefix>..`: draws and dispatches whose programs' names
//!   start so are left out (the names of the title's own programs, as their
//!   containers hold them);
//! - `census=<anything>`: when its value changes, what ran since the last
//!   census is written to `<file>.census`, by name;
//! - `texture_room_percent`, `texture_room_cap_percent` (50 to 97) and
//!   `slot_keep_old` (0, 1, 2): the texture room lines and what a slot shows
//!   while its new texture uploads; `slot_debug_colors` (0, 1): stand-ins
//!   magenta, unmade slots cyan; each change is logged;
//! - `rest_keep`, `rest_grace`, `waiting_first`, `gone_keep_ms`,
//!   `record_keep_freed`, `record_fence`, `told_retry`: the records slots'
//!   rest and free and the slots that show nothing of their record
//!   (`crate::descriptor::host::rest_keep`, `crate::records`);
//! - `told_lawful`, `told_queued_lawful` (0, 1):
//!   `crate::descriptor::host::told_lawful` and `told_queued_lawful`; these
//!   and the records' knobs are logged when changed;
//! - `skip_addr0_spans`, `canon_oldest_first` (0, 1):
//!   `crate::descriptor::host::skip_addr0_spans` and
//!   `crate::records::canon_oldest_first`, logged when changed;
//! - `ab=<seconds>;<key>=<a>|<b>;..`: by turns of so many seconds, every key
//!   named has its value `a`, then `b`, and so on. Each turn's frame times,
//!   its first second left out, go to `<file>.out`.
//!
//! The turns and their line are after the A/B of ProjectLeonida/mandy
//! (`ab.rs`), written anew for values given by a file.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// A whole number a switch of the layer goes by, if the file gives one.
pub(crate) struct Knob {
    name: &'static str,
    value: AtomicI64,
}

const UNSET: i64 = i64::MIN;

impl Knob {
    const fn new(name: &'static str) -> Knob {
        Knob {
            name,
            value: AtomicI64::new(UNSET),
        }
    }

    pub(crate) fn get(&self) -> Option<i64> {
        match self.value.load(Relaxed) {
            UNSET => None,
            v => Some(v),
        }
    }

    /// As a switch, else `or`.
    pub(crate) fn on(&self, or: impl FnOnce() -> bool) -> bool {
        self.get().map_or_else(or, |v| v != 0)
    }
}

macro_rules! knobs {
    ($($ident:ident $name:literal,)*) => {
        $(pub(crate) static $ident: Knob = Knob::new($name);)*
        static KNOBS: &[&Knob] = &[$(&$ident),*];
    };
}

knobs! {
    CARD_PULL "card_pull",
    PAGES "pages",
    PAGES_SEEN "pages_seen",
    PAGE_PASS_MS "page_pass_ms",
    PAGE_MOVE_MB "page_move_mb",
    PAGE_ADAPTIVE "page_adaptive",
    ROOM_MB "room_mb",
    WARM "warm",
    POOL_MOVE "pool_move",
    POOL_MOVE_MB "pool_move_mb",
    LATE_MOST "late_most",
    AHEAD_MB "ahead_mb",
    EARLY_MS "early_ms",
    TURN "turn",
    THROTTLE "throttle",
    // Texture room lines (`crate::resource::room_percent`,
    // `room_cap_percent`): each overrides its `VICTORY_TEXTURE_ROOM_*`
    // percent while set (50 to 97), from the next tenth of a second.
    TEXTURE_ROOM_PERCENT "texture_room_percent",
    TEXTURE_ROOM_CAP_PERCENT "texture_room_cap_percent",
    // What a slot shows while its new texture uploads
    // (`crate::descriptor::host::slot_keep_old`, `VICTORY_SLOT_KEEP_OLD`):
    // 0, 1 or 2.
    SLOT_KEEP_OLD "slot_keep_old",
    // Stand-ins magenta, slots not made yet cyan
    // (`crate::descriptor::host::slot_debug_colors`,
    // `VICTORY_SLOT_DEBUG_COLORS`): 0 or 1.
    SLOT_DEBUG_COLORS "slot_debug_colors",
    // The records slots' rest and free, and the slots that show nothing of
    // their record (best1204l; `crate::descriptor::host::rest_keep` and the
    // others, `crate::records`): each overrides its `VICTORY_*` switch.
    REST_KEEP "rest_keep",
    REST_GRACE "rest_grace",
    WAITING_FIRST "waiting_first",
    GONE_KEEP_MS "gone_keep_ms",
    RECORD_KEEP_FREED "record_keep_freed",
    RECORD_FENCE "record_fence",
    TOLD_RETRY "told_retry",
    // `crate::descriptor::host::told_lawful`, 0 or 1.
    TOLD_LAWFUL "told_lawful",
    // `crate::descriptor::host::told_queued_lawful`, 0 or 1.
    TOLD_QUEUED_LAWFUL "told_queued_lawful",
    // `crate::descriptor::host::skip_addr0_spans` (after the upstream
    // branch rdna2-3's 6f22413), 0 or 1.
    SKIP_ADDR0_SPANS "skip_addr0_spans",
    // `crate::records::canon_oldest_first` (after rdna2-3's 6b70334), 0 or 1.
    CANON_OLDEST_FIRST "canon_oldest_first",
}

/// Knobs whose changes are logged ("live: <key> = v").
const LOGGED: [&str; 11] = [
    "rest_keep",
    "rest_grace",
    "waiting_first",
    "gone_keep_ms",
    "record_keep_freed",
    "record_fence",
    "told_retry",
    "told_lawful",
    "told_queued_lawful",
    "skip_addr0_spans",
    "canon_oldest_first",
];

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether a file was named at all.
pub(crate) fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

/// A program of the title's by its name: how often it ran and whether it is
/// left out, as of the list of that number.
pub(crate) struct Named {
    name: String,
    runs: AtomicU64,
    /// `generation << 1 | left out`.
    skip: AtomicU32,
}

static NAMES: Mutex<Option<HashMap<String, Arc<Named>>>> = Mutex::new(None);
static SKIPS: RwLock<Vec<String>> = RwLock::new(Vec::new());
static GENERATION: AtomicU32 = AtomicU32::new(1);

/// The name a container's program goes by: the text before `_Wrapped`,
/// without its hash.
fn name_in(container: &[u8]) -> Option<String> {
    const END: &[u8] = b"_Wrapped";
    let at = container.windows(END.len()).position(|w| w == END)?;
    let from = container[..at]
        .iter()
        .rposition(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
        .map_or(0, |i| i + 1);
    let name = std::str::from_utf8(&container[from..at]).ok()?;
    let name = match name.rsplit_once('_') {
        Some((name, hash)) if hash.len() == 8 && hash.bytes().all(|c| c.is_ascii_hexdigit()) => {
            name
        }
        _ => name,
    };
    (!name.is_empty()).then(|| name.to_string())
}

/// What stands for the program of `container` (of `stage` and `hash`), one
/// for each name. `None` unless live controls are on.
pub(crate) fn named(stage: &str, hash: &str, container: &[u8]) -> Option<Arc<Named>> {
    if !enabled() {
        return None;
    }
    let name = name_in(container).unwrap_or_else(|| format!("{stage}:{hash}"));
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let names = names.get_or_insert_default();
    Some(
        names
            .entry(name.clone())
            .or_insert_with(|| {
                Arc::new(Named {
                    name,
                    runs: AtomicU64::new(0),
                    skip: AtomicU32::new(0),
                })
            })
            .clone(),
    )
}

impl Named {
    /// It is about to run: counted, and whether it is left out.
    pub(crate) fn left_out(&self) -> bool {
        self.runs.fetch_add(1, Relaxed);
        let generation = GENERATION.load(Relaxed);
        let seen = self.skip.load(Relaxed);
        if seen >> 1 == generation {
            return seen & 1 != 0;
        }
        let skips = SKIPS.read().unwrap_or_else(|e| e.into_inner());
        let out = skips.iter().any(|p| self.name.starts_with(p.as_str()));
        self.skip.store(generation << 1 | u32::from(out), Relaxed);
        out
    }
}

fn set_skips(list: &str) {
    let new: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let mut skips = SKIPS.write().unwrap_or_else(|e| e.into_inner());
    if *skips != new {
        *skips = new;
        GENERATION.store((GENERATION.load(Relaxed) + 1) & (u32::MAX >> 1), Relaxed);
    }
}

/// What the live controls hold on the first pad: the right stick sideways
/// (`turn`, percent: the camera goes round) and the right trigger
/// (`throttle`, percent).
pub fn held() -> (Option<f32>, Option<f32>) {
    let part = |knob: &Knob, least: i64| knob.get().map(|v| v.clamp(least, 100) as f32 / 100.0);
    (part(&TURN, -100), part(&THROTTLE, 0))
}

/// Gives `key` the value, or takes it back.
fn set(key: &str, value: Option<&str>) {
    if key == "skip" {
        return set_skips(value.unwrap_or(""));
    }
    match KNOBS.iter().find(|k| k.name == key) {
        Some(k) => {
            let now = value.and_then(|v| v.parse::<i64>().ok()).unwrap_or(UNSET);
            let was = k.value.swap(now, Relaxed);
            // (The texture room lines and what slots show meanwhile: logged.)
            if was != now
                && (k.name.starts_with("texture_room")
                    || k.name.starts_with("slot_")
                    || LOGGED.contains(&k.name))
            {
                tracing::info!(
                    "live: {} = {}",
                    k.name,
                    k.get().map_or_else(
                        || "unset (back to the launch's value)".to_string(),
                        |v| v.to_string()
                    )
                );
            }
        }
        None => tracing::warn!(key, "live: no such control"),
    }
}

/// A turn: each key and its two values.
#[derive(Debug, Clone, PartialEq)]
struct Turns {
    seconds: f64,
    keys: Vec<(String, [String; 2])>,
}

fn turns(spec: &str) -> Option<Turns> {
    let mut parts = spec.split(';').map(str::trim);
    let seconds = parts.next()?.parse::<f64>().ok().filter(|s| *s > 1.5)?;
    let keys = parts
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (key, values) = p.split_once('=')?;
            let (a, b) = values.split_once('|')?;
            Some((
                key.trim().to_string(),
                [a.trim().to_string(), b.trim().to_string()],
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    (!keys.is_empty()).then_some(Turns { seconds, keys })
}

/// What a turn has seen.
struct Phase {
    turns: Turns,
    number: u64,
    began: std::time::Instant,
    last: std::time::Instant,
    frames: Vec<f32>,
    /// At the first counted frame: draws, card idle microseconds, the
    /// submitting thread's worked microseconds.
    from: Option<[u64; 3]>,
}

static PHASE: Mutex<Option<Phase>> = Mutex::new(None);
static TURNING: AtomicBool = AtomicBool::new(false);

/// Microseconds the card has stood with nothing to do, since the start.
pub(crate) static CARD_IDLE_US: AtomicU64 = AtomicU64::new(0);

fn totals() -> [u64; 3] {
    [
        crate::draw::drawn(),
        CARD_IDLE_US.load(Relaxed),
        crate::host::worked(),
    ]
}

fn give(turns: &Turns, arm: usize) {
    for (key, values) in &turns.keys {
        let v = values[arm].as_str();
        set(key, (!v.is_empty()).then_some(v));
    }
}

/// The title presents.
pub(crate) fn presented() {
    if !TURNING.load(Relaxed) {
        return;
    }
    let now = std::time::Instant::now();
    let mut phase = PHASE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(p) = phase.as_mut() else { return };
    let into = (now - p.began).as_secs_f64();
    if into > 1.0 {
        // The first present past the second only starts the count.
        match p.from {
            None => p.from = Some(totals()),
            Some(_) => p.frames.push((now - p.last).as_secs_f32() * 1000.0),
        }
    }
    p.last = now;
    if into < p.turns.seconds {
        return;
    }
    let arm = (p.number % 2) as usize;
    if let (Some(from), false) = (p.from, p.frames.is_empty()) {
        let n = p.frames.len() as f64;
        let [draws, idle, worked] = {
            let to = totals();
            [0, 1, 2].map(|i| to[i].saturating_sub(from[i]) as f64 / n)
        };
        let mean = p.frames.iter().sum::<f32>() / p.frames.len() as f32;
        p.frames.sort_by(f32::total_cmp);
        let at = |q: usize| p.frames[(p.frames.len() * q / 100).min(p.frames.len() - 1)];
        out(
            "out",
            &format!(
                "{} {} {} {mean:.2} {:.2} {:.2} {draws:.0} {:.2} {:.2}",
                p.number,
                ["a", "b"][arm],
                p.frames.len(),
                at(50),
                at(90),
                idle / 1000.0,
                worked / 1000.0
            ),
            true,
        );
    }
    p.number += 1;
    give(&p.turns, (p.number % 2) as usize);
    (p.began, p.from) = (now, None);
    p.frames.clear();
}

fn file() -> Option<&'static PathBuf> {
    static FILE: OnceLock<Option<PathBuf>> = OnceLock::new();
    FILE.get_or_init(|| {
        std::env::var_os("VICTORY_LIVE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
    .as_ref()
}

fn out(what: &str, text: &str, append: bool) {
    let Some(file) = file() else { return };
    let mut path = file.as_os_str().to_owned();
    path.push(".");
    path.push(what);
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(path);
    if let Ok(mut f) = opened {
        let _ = writeln!(f, "{text}");
    }
}

fn census() {
    static FROM: AtomicU64 = AtomicU64::new(0);
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(FROM.swap(frame, Relaxed)).max(1) as f64;
    let mut all: Vec<(u64, String)> = {
        let names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        names
            .iter()
            .flat_map(|names| names.values())
            .map(|n| (n.runs.swap(0, Relaxed), n.name.clone()))
            .filter(|(runs, _)| *runs != 0)
            .collect()
    };
    all.sort_by(|a, b| b.cmp(a));
    let lines: Vec<String> = all
        .iter()
        .map(|(runs, name)| format!("{:.2} {name}", *runs as f64 / frames))
        .collect();
    out(
        "census",
        &format!("frames {frames}\n{}", lines.join("\n")),
        false,
    );
}

fn parse(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn apply(was: &HashMap<String, String>, now: &HashMap<String, String>) {
    for key in was.keys().filter(|k| !now.contains_key(*k)) {
        if !matches!(key.as_str(), "ab" | "census") {
            set(key, None);
        }
    }
    for (key, value) in now {
        if was.get(key) != Some(value) && !matches!(key.as_str(), "ab" | "census") {
            set(key, Some(value));
        }
    }
    if now.get("census") != was.get("census") && now.contains_key("census") {
        census();
    }
    if now.get("ab") != was.get("ab") {
        let mut phase = PHASE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = phase.take() {
            // Back to what the file says of the keys that turned.
            for (key, _) in &p.turns.keys {
                set(key, now.get(key).map(String::as_str));
            }
        }
        let asked = now.get("ab").and_then(|spec| turns(spec));
        TURNING.store(asked.is_some(), Relaxed);
        if let Some(t) = asked {
            out("out", &format!("# {}", now["ab"]), true);
            give(&t, 0);
            let at = std::time::Instant::now();
            *phase = Some(Phase {
                turns: t,
                number: 0,
                began: at,
                last: at,
                frames: Vec::new(),
                from: None,
            });
        }
    }
    tracing::info!(?now, "live: controls read");
}

/// Starts reading the file, if one was named.
pub fn start() {
    let Some(file) = file() else { return };
    ENABLED.store(true, Relaxed);
    tracing::info!(file = %file.display(), "live: controls are read from this file while the title runs");
    let _ = std::thread::Builder::new()
        .name("victory-live".into())
        .spawn(move || {
            let mut text = String::new();
            let mut was = HashMap::new();
            loop {
                // (A file that cannot be read right now leaves all as it is.)
                if let Ok(now) = std::fs::read_to_string(file)
                    && now != text
                {
                    let keys = parse(&now);
                    apply(&was, &keys);
                    (text, was) = (now, keys);
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_and_turns_are_read() {
        let keys = parse("# all\n pages = 0 # off\nskip=CS_A,CS_B\n\nbad\n");
        assert_eq!(keys.len(), 2);
        assert_eq!(
            (keys["pages"].as_str(), keys["skip"].as_str()),
            ("0", "CS_A,CS_B")
        );
        let t = turns("6;skip=|CS_A,CS_B;pages=1|0").unwrap();
        assert_eq!(t.seconds, 6.0);
        assert_eq!(
            t.keys[0],
            ("skip".into(), [String::new(), "CS_A,CS_B".into()])
        );
        assert_eq!(t.keys[1].1, ["1".to_string(), "0".to_string()]);
        for bad in ["", "6", "1;a=0|1", "6;a=0", "6;a"] {
            assert_eq!(turns(bad), None, "{bad}");
        }
    }

    /// The texture room lines follow the file while it gives them, held
    /// to 50 to 97, and go back to the launch's when it no longer does.
    #[cfg(windows)]
    #[test]
    fn texture_room_lines_follow_the_file() {
        use crate::resource::{room_cap_percent, room_percent};
        let launched = (room_percent(), room_cap_percent());
        set("texture_room_percent", Some("97"));
        set("texture_room_cap_percent", Some("40"));
        assert_eq!((room_percent(), room_cap_percent()), (97, 50));
        set("texture_room_percent", Some("120"));
        set("texture_room_cap_percent", Some("95"));
        assert_eq!((room_percent(), room_cap_percent()), (97, 95));
        set("texture_room_percent", None);
        set("texture_room_cap_percent", None);
        assert_eq!((room_percent(), room_cap_percent()), launched);
        assert_eq!(knob("texture_room_percent"), None);
        assert!(KNOBS.iter().any(|k| k.name == "slot_keep_old"));
        assert!(KNOBS.iter().any(|k| k.name == "slot_debug_colors"));
    }

    #[test]
    fn names_lose_their_hash() {
        assert_eq!(
            name_in(b"..\0CS_RTShadow_1c34db0a_Wrapped\0").as_deref(),
            Some("CS_RTShadow")
        );
        assert_eq!(
            name_in(b"\x01CS_Plain_Wrapped").as_deref(),
            Some("CS_Plain")
        );
        assert_eq!(name_in(b"_Wrapped"), None);
        assert_eq!(name_in(b"nothing"), None);
    }

    #[test]
    fn a_skip_list_is_by_prefix_and_can_change() {
        let n = Named {
            name: "CS_RTShadowTrace".into(),
            runs: AtomicU64::new(0),
            skip: AtomicU32::new(0),
        };
        set_skips("");
        assert!(!n.left_out());
        set_skips("CS_RTShadow, PS_X");
        assert!(n.left_out() && n.left_out());
        set_skips("CS_RTShadowX");
        assert!(!n.left_out());
        set_skips("");
        assert_eq!(n.runs.load(Relaxed), 4);
    }
}
