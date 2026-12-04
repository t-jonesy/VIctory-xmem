//! Page residency's brake (`VICTORY_RESIDENCY_BRAKE=1`, off by default).
//!
//! Why. In drive-1203-2105 (17 min) about 11.7 of the ~13.3 buffer moves a
//! frame were page residency's own 64 KiB promotions and demotions (448k
//! pages), 170k of them "down when the processor touched them". In the RT-off
//! drive 93% of the promotions were undone by a touch of the processor's
//! (121k of 131k in 12 min), mostly in pool 15, the title's general heap. The
//! pass ran every ~430 ms, and the next CS ioctl of any thread moved its pages
//! under the VM's root reservation at ~120 us a page: the 430 ms comb of CS
//! stalls (57 of loop 3's worst-1% frames, 7 of the 10 worst-0.1% in the
//! RT-off drive). Mesa's `VICTORY_DRV_UM_KICK_PAGES=32` only moved that stall
//! into page-table waits.
//!
//! What it does, all on the page residency thread (no lock or table of the
//! title's threads or of the submitting thread is added; the per-page history
//! is read and written by that thread alone):
//! - (a) no promotion of pages the processor keeps touching. A promoted page a
//!   touch brings down within `BOUNCE_MS` of its promotion is a bounce. Each
//!   bounce doubles the page's cool-down (`COOL_MS`, 8 s, 16 s, ... up to
//!   `COOL_MAX_MS`), and the run of `REGION_PAGES` pages around it gets the
//!   same, capped at `REGION_MAX_MS` (its neighbours are written by the same
//!   code, as a rule). A level is forgiven for every `DECAY_MS` the page stays
//!   out of trouble after its cool-down ends. A pool whose recent bounces
//!   exceed `POOL_PERCENT` of its recent promotions sends only `PROBE_PAGES`
//!   (its hottest) a pass, which keep its rate measured, until the rate falls
//!   under half of that again;
//! - (b) bounded batches. A pass promotes at most `UP_PAGES`, takes down at
//!   most `DOWN_PAGES` the processor touched (the rest wait for the next pass,
//!   still marked) and `ROOM_PAGES` for room. Promotions run on a pass of
//!   their own interval: doubled after a pass whose recent bounce rate is over
//!   `HIGH_PERCENT` or whose card free is under `FREE_MB`, one tick shorter
//!   after a calm one (rate under `LOW_PERCENT`, `FREE_MB` + 512 free), from
//!   the base wave (`VICTORY_PAGE_PASS_MS`, 400 ms) to `MAX_PASS_MS`. Pages
//!   the processor touched on the card still go down at the base wave: the
//!   processor reads the card's memory through the BAR at ~100 MB/s;
//! - (c) a pass's moves are placed `BATCH_PAGES` at a time, each batch kicked
//!   on the residency thread's own submission (the kick waits for the moves)
//!   with `GAP_MS` between batches, so no CS of the title's validates more
//!   than one batch. `BATCH_PAGES` defaults to 32, or to Mesa's
//!   `VICTORY_DRV_UM_KICK_PAGES` if that is set and smaller, so Mesa's own
//!   no-wait kicks (every n pages placed) never land inside a batch.
//!
//! Knobs: `VICTORY_RESIDENCY_BRAKE_<name>` for each name above.
//!
//! A line every 10 s: `grep 'page residency brake'`.

use std::sync::OnceLock;

/// Bits of a cool-down word below the level: the time of the last bounce in
/// tenths of a second since the start, plus one (0: never).
const STAMP: u32 = (1 << 28) - 1;
const LEVEL: u32 = 28;
const MOST_LEVEL: u32 = 15;
/// Free card memory above `FREE_MB` that makes a pass calm.
const CALM_MB: u64 = 512;
/// Promotions (decayed) before a rate counts.
const MIN_UPS: f32 = 32.0;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::um) struct Knobs {
    pub bounce_ms: u64,
    pub cool_ms: u64,
    pub cool_max_ms: u64,
    pub decay_ms: u64,
    pub region: usize,
    pub region_max_ms: u64,
    pub pool_percent: u32,
    pub probe: usize,
    pub up: usize,
    pub down: usize,
    pub room: usize,
    pub max_pass_ms: u64,
    pub high_percent: u32,
    pub low_percent: u32,
    pub free_mb: u64,
    pub batch: usize,
    pub gap_ms: u64,
    pub half_life_ms: u64,
}

impl Default for Knobs {
    fn default() -> Self {
        Knobs {
            bounce_ms: 10_000,
            cool_ms: 4_000,
            cool_max_ms: 600_000,
            decay_ms: 120_000,
            region: 16,
            region_max_ms: 60_000,
            pool_percent: 50,
            probe: 8,
            up: 64,
            down: 128,
            room: 256,
            max_pass_ms: 3_200,
            high_percent: 30,
            low_percent: 10,
            free_mb: 1_024,
            batch: 32,
            gap_ms: 4,
            half_life_ms: 30_000,
        }
    }
}

impl Knobs {
    /// The knobs from `var` (a name's value, if set and a number).
    fn from_vars(var: impl Fn(&str) -> Option<u64>) -> Self {
        let d = Knobs::default();
        let get = |name: &str, default: u64, lo: u64, hi: u64| {
            var(&format!("VICTORY_RESIDENCY_BRAKE_{name}")).map_or(default, |v| v.clamp(lo, hi))
        };
        // Mesa's chunk: a batch no larger, so its no-wait kick (every n
        // pages placed) does not split one of ours.
        let kick = var("VICTORY_DRV_UM_KICK_PAGES").filter(|&n| n != 0);
        let batch = get("BATCH_PAGES", d.batch as u64, 0, 4096);
        Knobs {
            bounce_ms: get("BOUNCE_MS", d.bounce_ms, 100, 600_000),
            cool_ms: get("COOL_MS", d.cool_ms, 0, 600_000),
            cool_max_ms: get("COOL_MAX_MS", d.cool_max_ms, 0, 3_600_000),
            decay_ms: get("DECAY_MS", d.decay_ms, 1_000, 3_600_000),
            region: get("REGION_PAGES", d.region as u64, 0, 4096) as usize,
            region_max_ms: get("REGION_MAX_MS", d.region_max_ms, 0, 3_600_000),
            pool_percent: get("POOL_PERCENT", u64::from(d.pool_percent), 0, 101) as u32,
            probe: get("PROBE_PAGES", d.probe as u64, 0, 4096) as usize,
            up: get("UP_PAGES", d.up as u64, 0, 16_384) as usize,
            down: get("DOWN_PAGES", d.down as u64, 1, 16_384) as usize,
            room: get("ROOM_PAGES", d.room as u64, 1, 16_384) as usize,
            max_pass_ms: get("MAX_PASS_MS", d.max_pass_ms, 200, 30_000),
            high_percent: get("HIGH_PERCENT", u64::from(d.high_percent), 0, 100) as u32,
            low_percent: get("LOW_PERCENT", u64::from(d.low_percent), 0, 100) as u32,
            free_mb: get("FREE_MB", d.free_mb, 0, 65_536),
            batch: match kick {
                Some(n) if batch == 0 || n < batch => n.min(4096) as usize,
                _ => batch as usize,
            },
            gap_ms: get("GAP_MS", d.gap_ms, 0, 100),
            half_life_ms: get("HALF_LIFE_MS", d.half_life_ms, 1_000, 600_000),
        }
    }

    fn cool_of(&self, level: u32, most: u64) -> u64 {
        if level == 0 {
            0
        } else {
            self.cool_ms
                .saturating_mul(1 << (level - 1).min(20))
                .min(most)
        }
    }

    /// A cool-down word's level at `now_ms`: a level is forgiven for every
    /// `decay_ms` after its cool-down (to `most`) ended.
    pub fn level(&self, word: u32, now_ms: u64, most: u64) -> u32 {
        let level = word >> LEVEL;
        if level == 0 {
            return 0;
        }
        let since = now_ms.saturating_sub(stamp_ms(word));
        let quiet = since.saturating_sub(self.cool_of(level, most));
        level.saturating_sub((quiet / self.decay_ms.max(1)).min(u64::from(MOST_LEVEL)) as u32)
    }

    /// The word after a bounce at `now_ms`: one level up from what is left.
    pub fn bounced(&self, word: u32, now_ms: u64, most: u64) -> u32 {
        (self.level(word, now_ms, most) + 1).min(MOST_LEVEL) << LEVEL | stamp_of(now_ms)
    }

    /// Whether a page (or run) with this word may not go up at `now_ms`.
    pub fn cooling(&self, word: u32, now_ms: u64, most: u64) -> bool {
        let level = word >> LEVEL;
        level != 0 && now_ms.saturating_sub(stamp_ms(word)) < self.cool_of(level, most)
    }

    /// Why a page with these words may not go up now, if it may not.
    pub fn blocked(&self, page: u32, run: Option<u32>, now_ms: u64) -> Option<Blocked> {
        if self.cooling(page, now_ms, self.cool_max_ms) {
            Some(Blocked::Page)
        } else if run.is_some_and(|run| self.cooling(run, now_ms, self.region_max_ms)) {
            Some(Blocked::Run)
        } else {
            None
        }
    }

    /// Whether a pool is held to probes, given whether it was and its rate.
    pub fn excluded(&self, was: bool, percent: Option<f32>) -> bool {
        if self.pool_percent > 100 {
            return false;
        }
        let limit = self.pool_percent as f32;
        match percent {
            None => was,
            Some(p) if was => p >= limit / 2.0,
            Some(p) => p > limit,
        }
    }

    /// Ticks to the next promotion pass after one: doubled when bounces or
    /// the card's free memory say slow, one shorter when calm (`min`: the
    /// base wave; `tick_ms`: a tick).
    pub fn next_interval(
        &self,
        interval: u64,
        min: u64,
        tick_ms: u64,
        percent: Option<f32>,
        free_mb: u64,
    ) -> u64 {
        let max = (self.max_pass_ms / tick_ms.max(1)).max(min);
        let p = percent.unwrap_or(0.0);
        if p > self.high_percent as f32 || free_mb < self.free_mb {
            interval.saturating_mul(2).clamp(min, max)
        } else if p < self.low_percent as f32 && free_mb >= self.free_mb + CALM_MB {
            interval.saturating_sub(1).clamp(min, max)
        } else {
            interval.clamp(min, max)
        }
    }

    /// Rates' decay over `ms`.
    pub fn decay(&self, ms: u64) -> f32 {
        0.5f32.powf(ms as f32 / self.half_life_ms.max(1) as f32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::um) enum Blocked {
    Page,
    Run,
}

fn stamp_of(now_ms: u64) -> u32 {
    (now_ms / 100).min(u64::from(STAMP) - 1) as u32 + 1
}

fn stamp_ms(word: u32) -> u64 {
    u64::from(word & STAMP).saturating_sub(1) * 100
}

/// The knobs, if the brake is on.
pub(in crate::um) fn knobs() -> Option<&'static Knobs> {
    static ON: OnceLock<Option<Knobs>> = OnceLock::new();
    ON.get_or_init(|| {
        crate::switch::on("VICTORY_RESIDENCY_BRAKE").then(|| {
            Knobs::from_vars(|name| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
        })
    })
    .as_ref()
}

/// Recent promotions and bounces, decayed.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::um) struct Rate {
    ups: f32,
    bounces: f32,
}

impl Rate {
    pub fn decay(&mut self, factor: f32) {
        self.ups *= factor;
        self.bounces *= factor;
    }

    pub fn up(&mut self, n: u64) {
        self.ups += n as f32;
    }

    pub fn bounce(&mut self, n: u64) {
        self.bounces += n as f32;
    }

    /// Bounces in percent of promotions, once there were enough of them.
    pub fn percent(&self) -> Option<f32> {
        (self.ups >= MIN_UPS).then(|| (self.bounces * 100.0 / self.ups).min(100.0))
    }
}

/// Splits `runs` (tag, first page, pages; in order) into batches of at most
/// `batch` pages, splitting a run where a batch fills. `batch` 0: one batch.
pub(in crate::um) fn batches<T: Copy>(runs: &[(T, usize, usize)], batch: usize) -> Vec<Vec<(T, usize, usize)>> {
    if batch == 0 {
        return if runs.is_empty() { Vec::new() } else { vec![runs.to_vec()] };
    }
    let mut out: Vec<Vec<(T, usize, usize)>> = Vec::new();
    let mut room = 0;
    for &(tag, mut first, mut n) in runs {
        while n != 0 {
            if room == 0 {
                out.push(Vec::new());
                room = batch;
            }
            let take = n.min(room);
            if let Some(last) = out.last_mut() {
                last.push((tag, first, take));
            }
            room -= take;
            first += take;
            n -= take;
        }
    }
    out
}

/// What a pool's history says.
#[derive(Default)]
pub(in crate::um) struct Pool {
    key: usize,
    pub rate: Rate,
    pub excluded: bool,
}

/// Counts since the last line.
#[derive(Default)]
pub(in crate::um) struct Window {
    pub up: u64,
    pub probes: u64,
    pub down_touched: u64,
    pub deferred: u64,
    pub down_cold: u64,
    pub down_room: u64,
    pub bounces: u64,
    pub blocked_page: u64,
    pub blocked_run: u64,
    pub blocked_pool: u64,
    pub passes: u64,
    pub promotion_passes: u64,
    pub batches: u64,
    pub largest_batch: u64,
    pub largest_pass: u64,
    pub kicks: u64,
    pub interval_lo: u64,
    pub interval_hi: u64,
}

/// The brake's state, kept by the page residency thread.
pub(in crate::um) struct State {
    pub k: &'static Knobs,
    /// Ticks between promotion passes.
    pub interval: u64,
    pub last_promotion: u64,
    pools: Vec<Pool>,
    pub all: Rate,
    pub w: Window,
    /// Last pass's blocked candidates: page cool-down, run cool-down, held
    /// back in excluded pools.
    pub last_blocked: [u64; 3],
    bounces: u64,
    ups: u64,
    logged_ms: u64,
}

impl State {
    pub fn new(k: &'static Knobs, interval: u64) -> Self {
        State {
            k,
            interval,
            last_promotion: 0,
            pools: Vec::new(),
            all: Rate::default(),
            w: Window::default(),
            last_blocked: [0; 3],
            bounces: 0,
            ups: 0,
            logged_ms: 0,
        }
    }

    /// Pool `id`'s history, started over if `key` (the pool's identity) is
    /// not the one it was kept for.
    pub fn pool(&mut self, id: usize, key: usize) -> &mut Pool {
        if self.pools.len() <= id {
            self.pools.resize_with(id + 1, Pool::default);
        }
        let pool = &mut self.pools[id];
        if pool.key != key {
            *pool = Pool {
                key,
                ..Pool::default()
            };
        }
        pool
    }

    pub fn decay(&mut self, ms: u64) {
        let factor = self.k.decay(ms);
        self.all.decay(factor);
        for pool in &mut self.pools {
            pool.rate.decay(factor);
        }
    }

    pub fn due(&self, ticks: u64, min: u64) -> bool {
        ticks.saturating_sub(self.last_promotion) >= self.interval.max(min)
    }

    pub fn up(&mut self, id: usize, key: usize, n: u64) {
        self.pool(id, key).rate.up(n);
        self.all.up(n);
        self.w.up += n;
        self.ups += n;
    }

    pub fn bounce(&mut self, id: usize, key: usize) {
        self.pool(id, key).rate.bounce(1);
        self.all.bounce(1);
        self.w.bounces += 1;
        self.bounces += 1;
    }

    /// After a promotion pass at tick `ticks`.
    pub fn promoted(&mut self, ticks: u64, min: u64, tick_ms: u64, free_mb: u64) {
        self.last_promotion = ticks;
        self.w.promotion_passes += 1;
        self.interval = self
            .k
            .next_interval(self.interval, min, tick_ms, self.all.percent(), free_mb);
        self.w.interval_lo = if self.w.interval_lo == 0 {
            self.interval
        } else {
            self.w.interval_lo.min(self.interval)
        };
        self.w.interval_hi = self.w.interval_hi.max(self.interval);
    }

    /// The line, every 10 s.
    pub fn line(&mut self, now_ms: u64, tick_ms: u64, min: u64, free_mb: u64) -> Option<String> {
        use std::fmt::Write;
        if self.logged_ms == 0 {
            self.logged_ms = now_ms;
        }
        let span = now_ms.saturating_sub(self.logged_ms);
        if span < 10_000 {
            return None;
        }
        self.logged_ms = now_ms;
        let w = std::mem::take(&mut self.w);
        let mut pools = String::new();
        for (id, pool) in self.pools.iter().enumerate() {
            if pool.excluded {
                let _ = write!(pools, " {id} ({:.0}%)", pool.rate.percent().unwrap_or(0.0));
            }
        }
        if pools.is_empty() {
            pools.push_str(" none");
        }
        let k = self.k;
        let percent = |part: u64, all: u64| part as f64 * 100.0 / all.max(1) as f64;
        Some(format!(
            "page residency brake, last {:.1} s: {} pages up ({} probe candidates in excluded pools), down {} for a touch ({} left for a later pass by the cap of {}), {} cold, {} for room; {} bounces (down for a touch within {} s of going up: {:.0}% of the ups; since the start {} of {}, {:.0}%); kept from going up (page-passes): {} by the page's cool-down, {} by its run's, {} in excluded pools (last promotion pass {}/{}/{}); promotion pass every {} ms now ({}-{} ms in the window, base {} ms, at most {} ms), {} passes ({} promoting) of at most {} up / {} down / {} for room, {} batches of at most {} pages (largest {}, largest pass {} pages, {} kicks, gap {} ms); recent bounce rate {}; card free {} MB; pools held to {} probes a pass (over {}% bounced):{pools}",
            span as f64 / 1e3,
            w.up,
            w.probes,
            w.down_touched,
            w.deferred,
            k.down,
            w.down_cold,
            w.down_room,
            w.bounces,
            k.bounce_ms / 1000,
            percent(w.bounces, w.up),
            self.bounces,
            self.ups,
            percent(self.bounces, self.ups),
            w.blocked_page,
            w.blocked_run,
            w.blocked_pool,
            self.last_blocked[0],
            self.last_blocked[1],
            self.last_blocked[2],
            self.interval.max(min) * tick_ms,
            w.interval_lo.max(min) * tick_ms,
            w.interval_hi.max(min) * tick_ms,
            min * tick_ms,
            (k.max_pass_ms / tick_ms.max(1)).max(min) * tick_ms,
            w.passes,
            w.promotion_passes,
            k.up,
            k.down,
            k.room,
            w.batches,
            k.batch,
            w.largest_batch,
            w.largest_pass,
            w.kicks,
            k.gap_ms,
            self.all
                .percent()
                .map_or_else(|| "unknown (few ups)".to_string(), |p| format!("{p:.0}%")),
            free_mb,
            k.probe,
            k.pool_percent,
        ))
    }

    /// Recomputes pool `id`'s exclusion (at a promotion pass).
    pub fn refresh(&mut self, id: usize, key: usize) -> bool {
        let k = self.k;
        let pool = self.pool(id, key);
        pool.excluded = k.excluded(pool.excluded, pool.rate.percent());
        pool.excluded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k() -> Knobs {
        Knobs::default()
    }

    #[test]
    fn a_bounce_doubles_the_cool_down() {
        let k = k();
        let most = k.cool_max_ms;
        let t = 1_000_000;
        let w1 = k.bounced(0, t, most);
        assert_eq!(w1 >> LEVEL, 1);
        assert!(k.cooling(w1, t + 3_900, most));
        assert!(!k.cooling(w1, t + 4_000, most));
        // Bounced again as soon as it could go up: 8 s.
        let w2 = k.bounced(w1, t + 4_000, most);
        assert_eq!(w2 >> LEVEL, 2);
        assert!(k.cooling(w2, t + 4_000 + 7_900, most));
        assert!(!k.cooling(w2, t + 4_000 + 8_000, most));
        let w3 = k.bounced(w2, t + 12_000, most);
        assert_eq!(w3 >> LEVEL, 3);
        assert!(k.cooling(w3, t + 12_000 + 15_900, most));
        // Never cooling, never blocked.
        assert!(!k.cooling(0, t, most));
        assert_eq!(k.blocked(0, Some(0), t), None);
    }

    #[test]
    fn the_cool_down_stops_at_its_cap() {
        let k = k();
        let mut w = 0;
        let mut t = 10_000;
        for _ in 0..15 {
            w = k.bounced(w, t, k.cool_max_ms);
            t += 1_000;
        }
        assert_eq!(w >> LEVEL, MOST_LEVEL);
        let at = t - 1_000;
        assert!(k.cooling(w, at + k.cool_max_ms - 100, k.cool_max_ms));
        assert!(!k.cooling(w, at + k.cool_max_ms + 100, k.cool_max_ms));
        // A run's cap is its own.
        assert!(!k.cooling(w, at + k.region_max_ms + 100, k.region_max_ms));
    }

    #[test]
    fn levels_are_forgiven_slowly_after_the_cool_down() {
        let k = k();
        let most = k.cool_max_ms;
        let t = 50_000;
        let mut w = 0;
        for i in 0..3 {
            w = k.bounced(w, t, most);
            assert_eq!(k.level(w, t, most), i + 1);
        }
        // Level 3: 16 s cool-down, then one level each 120 s.
        assert_eq!(k.level(w, t + 16_000 + 119_000, most), 3);
        assert_eq!(k.level(w, t + 16_000 + 121_000, most), 2);
        assert_eq!(k.level(w, t + 16_000 + 241_000, most), 1);
        assert_eq!(k.level(w, t + 16_000 + 400_000, most), 0);
        // A bounce after a quiet spell climbs from what is left.
        let later = t + 16_000 + 130_000;
        assert_eq!(k.bounced(w, later, most) >> LEVEL, 3);
        assert_eq!(k.bounced(w, t + 16_000 + 400_000, most) >> LEVEL, 1);
    }

    #[test]
    fn a_run_cools_its_neighbours_but_the_page_wins() {
        let k = k();
        let t = 100_000;
        let run = k.bounced(0, t, k.region_max_ms);
        assert_eq!(k.blocked(0, Some(run), t + 1_000), Some(Blocked::Run));
        assert_eq!(k.blocked(0, None, t + 1_000), None);
        let page = k.bounced(0, t, k.cool_max_ms);
        assert_eq!(k.blocked(page, Some(run), t + 1_000), Some(Blocked::Page));
        assert_eq!(k.blocked(page, Some(run), t + 5_000), None);
    }

    #[test]
    fn rates_need_enough_ups_and_decay() {
        let mut r = Rate::default();
        r.up(10);
        r.bounce(9);
        assert_eq!(r.percent(), None);
        r.up(90);
        r.bounce(81);
        assert_eq!(r.percent(), Some(90.0));
        let k = k();
        let half = k.decay(k.half_life_ms);
        assert!((half - 0.5).abs() < 1e-6);
        r.decay(half);
        assert_eq!(r.percent(), Some(90.0));
        r.decay(half);
        r.decay(half);
        // 12.5 ups left: too few to say.
        assert_eq!(r.percent(), None);
        // Late bounces never say more than all.
        let mut r = Rate::default();
        r.up(40);
        r.bounce(80);
        assert_eq!(r.percent(), Some(100.0));
    }

    #[test]
    fn pools_are_excluded_with_hysteresis() {
        let k = k();
        assert!(!k.excluded(false, None));
        assert!(k.excluded(true, None));
        assert!(!k.excluded(false, Some(50.0)));
        assert!(k.excluded(false, Some(51.0)));
        assert!(k.excluded(true, Some(30.0)));
        assert!(k.excluded(true, Some(25.0)));
        assert!(!k.excluded(true, Some(24.0)));
        let off = Knobs {
            pool_percent: 101,
            ..k
        };
        assert!(!off.excluded(true, Some(100.0)));
    }

    #[test]
    fn the_pass_slows_fast_and_speeds_up_slowly() {
        let k = k();
        // Ticks of 200 ms, base wave 2 ticks, at most 3.2 s = 16 ticks.
        let next = |i, p, free| k.next_interval(i, 2, 200, p, free);
        assert_eq!(next(2, Some(80.0), 4_000), 4);
        assert_eq!(next(4, Some(80.0), 4_000), 8);
        assert_eq!(next(8, Some(80.0), 4_000), 16);
        assert_eq!(next(16, Some(80.0), 4_000), 16);
        // Low card free alone slows it.
        assert_eq!(next(2, Some(0.0), 900), 4);
        assert_eq!(next(2, None, 900), 4);
        // In between: held.
        assert_eq!(next(8, Some(20.0), 4_000), 8);
        assert_eq!(next(8, Some(5.0), 1_200), 8);
        // Calm: one tick at a time, not under the base wave.
        assert_eq!(next(8, Some(5.0), 4_000), 7);
        assert_eq!(next(8, None, 4_000), 7);
        assert_eq!(next(2, Some(0.0), 4_000), 2);
        // A base wave set above the most wins.
        assert_eq!(k.next_interval(2, 20, 200, Some(90.0), 100), 20);
    }

    #[test]
    fn batches_are_bounded_and_keep_order() {
        let runs = [(0u8, 0, 16), (1, 100, 16), (2, 300, 5), (3, 400, 16)];
        let b = batches(&runs, 20);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0], vec![(0, 0, 16), (1, 100, 4)]);
        assert_eq!(b[1], vec![(1, 104, 12), (2, 300, 5), (3, 400, 3)]);
        assert_eq!(b[2], vec![(3, 403, 13)]);
        for batch in &b {
            assert!(batch.iter().map(|r| r.2).sum::<usize>() <= 20);
        }
        let all: usize = b.iter().flatten().map(|r| r.2).sum();
        assert_eq!(all, 53);
        assert_eq!(batches(&runs, 0), vec![runs.to_vec()]);
        assert!(batches::<u8>(&[], 32).is_empty());
        assert_eq!(batches(&runs, 1).len(), 53);
    }

    #[test]
    fn knobs_read_their_names_and_follow_mesa_s_chunk() {
        let none = Knobs::from_vars(|_| None);
        assert_eq!(none, Knobs::default());
        let set = Knobs::from_vars(|name| match name {
            "VICTORY_RESIDENCY_BRAKE_UP_PAGES" => Some(16),
            "VICTORY_RESIDENCY_BRAKE_POOL_PERCENT" => Some(500),
            "VICTORY_DRV_UM_KICK_PAGES" => Some(8),
            _ => None,
        });
        assert_eq!(set.up, 16);
        assert_eq!(set.pool_percent, 101);
        assert_eq!(set.batch, 8);
        // Mesa's chunk only ever makes a batch smaller.
        let big = Knobs::from_vars(|name| (name == "VICTORY_DRV_UM_KICK_PAGES").then_some(64));
        assert_eq!(big.batch, 32);
        let unbatched = Knobs::from_vars(|name| match name {
            "VICTORY_RESIDENCY_BRAKE_BATCH_PAGES" => Some(0),
            "VICTORY_DRV_UM_KICK_PAGES" => Some(0),
            _ => None,
        });
        assert_eq!(unbatched.batch, 0);
    }

    #[test]
    fn a_pool_reopened_under_its_id_starts_over() {
        static K: OnceLock<Knobs> = OnceLock::new();
        let mut s = State::new(K.get_or_init(Knobs::default), 2);
        s.up(15, 0xa0, 100);
        for _ in 0..90 {
            s.bounce(15, 0xa0);
        }
        assert!(s.refresh(15, 0xa0));
        assert!(!s.refresh(15, 0xb0));
        assert_eq!(s.pool(15, 0xb0).rate.percent(), None);
        // The whole keeps it.
        assert_eq!(s.all.percent(), Some(90.0));
        // Promotion passes follow the interval.
        assert!(s.due(2, 2));
        s.promoted(2, 2, 200, 4_000);
        assert_eq!(s.interval, 4);
        assert!(!s.due(5, 2));
        assert!(s.due(6, 2));
    }

    #[test]
    fn the_line_comes_every_ten_seconds() {
        static K: OnceLock<Knobs> = OnceLock::new();
        let mut s = State::new(K.get_or_init(Knobs::default), 2);
        assert!(s.line(1_000, 200, 2, 900).is_none());
        s.up(15, 1, 40);
        s.bounce(15, 1);
        assert!(s.line(5_000, 200, 2, 900).is_none());
        let line = s.line(11_000, 200, 2, 900).unwrap();
        assert!(line.starts_with("page residency brake, last 10.0 s: 40 pages up"), "{line}");
        assert!(line.contains("1 bounces"), "{line}");
        assert!(s.line(12_000, 200, 2, 900).is_none());
        let next = s.line(21_000, 200, 2, 900).unwrap();
        assert!(next.contains(": 0 pages up"), "{next}");
    }
}
