//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator's
//! version ([`victory_shader::TRANSLATOR_VERSION`]) and by its settings.
//! A rebuild that leaves the version keeps every translation: the store
//! grows by the shaders a change made translate, not by a whole new set
//! each build (16 GB of sets of earlier builds had piled up when the key
//! was the translator's source). Entries go through `victory-pipeline`'s
//! content-addressed cache, which writes them atomically; an entry that
//! does not read back is translated again.
//!
//! Each entry also names the build of the translator that made it (the BLAKE3
//! of its sources, `build.rs`). One of an earlier build is served as it is, and
//! counted; `victory shaders` ([`precompile`]) translates it again, keeps the
//! new one and says how many came out different (then the version should have
//! been bumped).
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too, and [`FORMAT`] bumped.
//! (The ray queries of a translation, `VICTORY_HW_RT=1`, follow as an
//! optional last section, there only when the translation has some: entries
//! without the switch are unchanged, so no bump.)

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The encoding of entries ([`encode`]), part of the key.
const FORMAT: u32 = 3;

use victory_pipeline::{Cache, Converter};
use victory_shader::emit::{HostShader, RayQueries, StaticSampler, UserData};

/// A translated shader and what became of its ray queries (`VICTORY_HW_RT=1`;
/// empty without it): the root slots of its host structures are bound from
/// that ([`crate::hwrt`]).
pub(crate) type Translation = (HostShader, RayQueries);

/// The translator on `container`, with the ray queries it noted for it (on
/// this thread, right after).
fn translate_now(container: &[u8]) -> Result<Translation, String> {
    let shader = victory_shader::emit::translate(container).map_err(|e| e.to_string());
    let ray_queries = victory_shader::emit::take_ray_queries();
    shader.map(|s| (s, ray_queries))
}
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
/// Hits on entries an earlier build of the translator made, which are
/// translated again; those translated again; of them,
/// how many came out different.
static STALE: AtomicU64 = AtomicU64::new(0);
static REFRESHED: AtomicU64 = AtomicU64::new(0);
static CHANGED: AtomicU64 = AtomicU64::new(0);

/// The build of the translator.
pub(crate) const SOURCE: &str = victory_shader::emit::SOURCE;

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// Since the start: entries of an earlier build of the translator met,
/// those of them translated again, and those that came out different.
pub fn stale_counts() -> (u64, u64, u64) {
    (
        STALE.load(Ordering::Relaxed),
        REFRESHED.load(Ordering::Relaxed),
        CHANGED.load(Ordering::Relaxed),
    )
}

/// What identifies a translation beside its container: the translator's
/// version, the form of entries, the settings it runs with, and what it was
/// told of the host. Not our executable: a rebuild of anything else used to
/// translate every shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut bytes = format!("version {}", victory_shader::TRANSLATOR_VERSION).into_bytes();
        bytes.extend_from_slice(&FORMAT.to_le_bytes());
        bytes.extend_from_slice(&limit.to_le_bytes());
        // So are the switches of the ray tracing structures.
        for name in [
            "VICTORY_BVH_FENCES",
            "VICTORY_BVH_BOUNDS",
            "VICTORY_PACK16",
            "VICTORY_ASSUME_DESCRIPTOR_STRIDE",
            "VICTORY_NAN_GUARD",
            "VICTORY_D1_LOOSE",
            "VICTORY_NULL_VIEW",
            "VICTORY_NULL_GUARD_PROOF",
            "VICTORY_DEAD_DESCRIPTOR_JOINS",
            "VICTORY_DEAD_MARKERS",
            "VICTORY_PARTIAL_IMAGE_STORES",
            "VICTORY_GATHER_LEVEL_CONST",
            "VICTORY_FRONT_FACE_FLOAT",
            "VICTORY_VIEW_IDENTITY",
        ] {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(b'=');
            if let Some(value) = std::env::var_os(name) {
                bytes.extend_from_slice(value.as_encoded_bytes());
            }
            bytes.push(0);
        }
        // Textures found at the places their records carry
        // (`VICTORY_RECORD_PLACES`): only when on, so that the translations
        // made without it stay valid.
        let carried = victory_shader::emit::records_carry_places();
        if carried != 0 {
            bytes.extend_from_slice(b"record places carried\0");
            bytes.extend_from_slice(&carried.to_le_bytes());
        }
        // Buffers read by the ranges their records carry
        // (`VICTORY_RECORD_RANGES`): likewise only when on.
        if victory_shader::emit::records_carry_ranges() {
            bytes.extend_from_slice(b"record ranges carried\0");
        }
        // First-lane reads the host compiler sees as scalar
        // (`VICTORY_UNIFORM_FIRST_LANE`): only when on, so that the
        // translations made without it stay valid.
        if victory_shader::emit::uniform_first_lane() {
            bytes.extend_from_slice(b"uniform first lane\0");
        }
        // Reads of title memory by address in turns by view
        // (`VICTORY_UNIFORM_MEMORY`): only when on, likewise.
        if victory_shader::emit::uniform_memory() {
            bytes.extend_from_slice(b"uniform memory\0");
        }
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&victory_shader::emit::shader_opt().to_le_bytes());
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    for value in victory_shader::emit::host_settings() {
        hash.update(&value.to_le_bytes());
    }
    // Hardware ray tracing (`VICTORY_HW_RT=1`): only when on, so the caches
    // made without it stay valid. ("rq": entries made with it before their
    // ray queries were kept in them would bind no structures.)
    if victory_shader::emit::hw_rt() {
        hash.update(b"hw_rt rq");
        hash.update(&[u8::from(victory_shader::emit::hw_rt_lift())]);
    }
    let records = victory_shader::emit::records();
    if records != 0 {
        hash.update(b"records");
        hash.update(&records.to_le_bytes());
        hash.update(&victory_shader::emit::RECORDS_REVISION.to_le_bytes());
        hash.update(&victory_shader::emit::record_twins().to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Puts the translation of `container` into the cache before any title asks
/// for it (`victory shaders`): whether it was there already, or why it does
/// not translate. The host is opened first, as a run does: what the card
/// can do decides the form of some programs.
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let _ = crate::host::host();
    let misses = MISSES.load(Ordering::Relaxed);
    match CACHE.get() {
        Some(cache) => cached(cache, &build(), container, translate_now)?,
        None => translate_now(container)?,
    };
    // (Counts other threads' misses too: the caller only adds them up.)
    Ok(MISSES.load(Ordering::Relaxed) == misses)
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<Translation, String> {
    match CACHE.get() {
        Some(cache) => cached(cache, &build(), container, translate_now),
        None => translate_now(container),
    }
}

/// The cache entry's converter: the build and the container in, the
/// encoded translation out. `ran` tells a miss from a hit.
struct Translate<'a, F> {
    translate: F,
    /// The build of the translator, written into the entry.
    source: &'a str,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<Translation, String> + Send + Sync> Converter for Translate<'_, F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[32..]).map_err(anyhow::Error::msg)?;
        Ok(encode(&shader, self.source))
    }
}

/// The ray-query section's tag ([`encode`]).
const RAY_QUERIES: &[u8; 4] = b"RQ01";

/// The ray queries' words, if there are any to keep.
fn encode_ray_queries(out: &mut Vec<u8>, q: &RayQueries) {
    if *q == RayQueries::default() {
        return;
    }
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    out.extend(RAY_QUERIES);
    word(out, q.tlas_srvs.len() as u32);
    for &(tlas, table, dword) in &q.tlas_srvs {
        word(out, u32::from(tlas));
        word(out, u32::from(table));
        word(out, dword);
    }
    for v in [q.found[0], q.found[1], q.lifted[0], q.lifted[1]] {
        word(out, u32::from(v));
    }
    let why = q.why.as_deref().map_or(&[][..], str::as_bytes);
    word(out, u32::from(q.why.is_some()));
    word(out, why.len() as u32);
    out.extend(why);
}

fn shader_input(build: &[u8; 32], container: &[u8]) -> Vec<u8> {
    let mut key = *build;
    if victory_shader::emit::shadow_mask::applies_to(container) {
        key = blake3::derive_key(victory_shader::emit::shadow_mask::REVISION, build);
    }
    if victory_shader::emit::write_pages::applies_to(container) {
        key = blake3::derive_key(victory_shader::emit::write_pages::REVISION, build);
    }
    if victory_shader::emit::ray_probe::applies_to(container) {
        key = blake3::derive_key(victory_shader::emit::ray_probe::REVISION, build);
    }
    if victory_shader::emit::loop_probe::tags() {
        key = blake3::derive_key("victory fault tags 2", build);
    }
    if victory_shader::emit::loop_probe::applies_to(container) {
        key = blake3::derive_key(&victory_shader::emit::loop_probe::revision(), build);
    }
    if victory_shader::emit::sick::applies_to(container) {
        key = blake3::derive_key(&victory_shader::emit::sick::revision(), build);
    }
    [&key[..], container].concat()
}

/// The key of `container`'s entry.
fn entry_key(build: &[u8; 32], container: &[u8]) -> victory_pipeline::CacheKey {
    let key = Translate {
        translate: |_: &[u8]| Err(String::new()),
        source: SOURCE,
        ran: AtomicBool::new(false),
    };
    victory_pipeline::CacheKey::new(&key, &shader_input(build, container))
}

pub(crate) fn on_disk(build: &[u8; 32], container: &[u8]) -> bool {
    let Some(cache) = CACHE.get() else {
        return false;
    };
    let path = cache.path_for(&entry_key(build, container));
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    const END: usize = 8 + SOURCE.len();
    let mut header = [0; END + 8];
    if file.read_exact(&mut header).is_err()
        || &header[..4] != MAGIC
        || u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize != SOURCE.len()
        || header[8..END] != *SOURCE.as_bytes()
    {
        return false;
    }
    let code = u32::from_le_bytes(header[END + 4..].try_into().unwrap()) as u64;
    code != 0
        && file
            .metadata()
            .is_ok_and(|m| m.len() >= (END + 8) as u64 + code)
}

/// Names the set of translations found [`on_disk`] when it was last looked
/// for whole: the keys of its entries, in order, and the translator's build.
const PRESENT: &str = "present-entries";

/// That every one of a set of translations was [`on_disk`] once, kept in the
/// cache. While the set, the translator and its settings stay the same, the
/// entries need not be looked for one by one again (`known::repair_shaders`
/// before each run: under Wine each look is requests to its server, which
/// serves them one at a time, 1.6 s for the title's 25,761 shaders on 8
/// threads). Replacing an entry ([`cached_by`]) forgets it. An entry lost
/// otherwise is translated when a pipeline wants it, as without the record.
pub(crate) struct Present {
    file: PathBuf,
    stamp: String,
}

impl Present {
    /// For `containers`; `None` without a cache.
    pub(crate) fn of(build: &[u8; 32], containers: &[&[u8]]) -> Option<Self> {
        Self::of_in(CACHE.get()?, build, containers)
    }

    fn of_in(cache: &Cache, build: &[u8; 32], containers: &[&[u8]]) -> Option<Self> {
        let jobs = std::thread::available_parallelism().map_or(1, |n| n.get());
        let per = containers.len().div_ceil(jobs).max(1);
        let keys: Vec<Vec<[u8; 32]>> = std::thread::scope(|s| {
            let parts: Vec<_> = containers
                .chunks(per)
                .map(|part| {
                    s.spawn(move || {
                        part.iter()
                            .map(|c| *entry_key(build, c).as_bytes())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            parts
                .into_iter()
                .map(|p| p.join())
                .collect::<Result<_, _>>()
        })
        .ok()?;
        let mut hash = blake3::Hasher::new();
        hash.update(SOURCE.as_bytes());
        hash.update(&(containers.len() as u64).to_le_bytes());
        for key in keys.iter().flatten() {
            hash.update(key);
        }
        Some(Present {
            file: cache.root().join(PRESENT),
            stamp: hash.finalize().to_hex().to_string(),
        })
    }

    /// Whether the set was found whole, and nothing replaced since.
    pub(crate) fn recorded(&self) -> bool {
        std::fs::read(&self.file).is_ok_and(|b| b == self.stamp.as_bytes())
    }

    /// The set was just found whole.
    pub(crate) fn record(&self) {
        let tmp = self
            .file
            .with_extension(format!("{}.tmp", std::process::id()));
        let written =
            std::fs::write(&tmp, &self.stamp).and_then(|()| std::fs::rename(&tmp, &self.file));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(error = %e, "translations found, not recorded");
        }
    }
}

/// An entry is replaced: the set [`Present`] names may no longer be whole.
fn forget_present(cache: &Cache) {
    let _ = std::fs::remove_file(cache.root().join(PRESENT));
}

/// The translation of `container`, from the cache if it holds one. An entry
/// an earlier build of the translator made is translated again, and replaced.
fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<Translation, String> + Send + Sync,
) -> Result<Translation, String> {
    cached_by(cache, build, SOURCE, container, translate)
}

/// [`cached`] with the build of the translator given (`source`).
fn cached_by(
    cache: &Cache,
    build: &[u8; 32],
    source: &str,
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<Translation, String> + Send + Sync,
) -> Result<Translation, String> {
    let input = shader_input(build, container);
    let converter = Translate {
        translate,
        source,
        ran: AtomicBool::new(false),
    };
    let mut old: Option<Translation> = None;
    for _ in 0..3 {
        let path = cache
            .get_or_convert(&converter, &input)
            .map_err(|e| format!("{e:#}"))?;
        if let Some((shader, made_by)) = std::fs::read(&path).ok().and_then(|b| decode(&b)) {
            let ran = converter.ran.load(Ordering::Relaxed);
            if !ran && made_by != source.as_bytes() {
                STALE.fetch_add(1, Ordering::Relaxed);
                if old.is_none() {
                    // Translated again in its place; what came out before
                    // is what the new one is compared with.
                    tracing::debug!(path = %path.display(), "shader cache entry of an earlier translator; translating again");
                    old = Some(shader);
                    forget_present(cache);
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
            }
            if let Some(old) = old.take() {
                REFRESHED.fetch_add(1, Ordering::Relaxed);
                if old != shader {
                    CHANGED.fetch_add(1, Ordering::Relaxed);
                }
            }
            let (counter, what) = if ran {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(path = %path.display(), "shader {what}");
            return Ok(shader);
        }
        tracing::debug!(path = %path.display(), "unreadable shader cache entry; translating again");
        forget_present(cache);
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container)
}

const MAGIC: &[u8; 4] = b"VSH2";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

const VERTEX_TABLE_CODE: u32 = 0xFFFF_0001;
const VERTEX_OFFSET_CODE: u32 = 0xFFFF_0002;

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::VertexBufferTable => VERTEX_TABLE_CODE,
        RootType::VertexOffset => VERTEX_OFFSET_CODE,
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        VERTEX_TABLE_CODE => RootType::VertexBufferTable,
        VERTEX_OFFSET_CODE => RootType::VertexOffset,
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists, after the build of the
/// translator that made the entry (`source`, length-prefixed).
fn encode((s, ray_queries): &Translation, source: &str) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    word(&mut out, source.len() as u32);
    out.extend(source.as_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    encode_ray_queries(&mut out, ray_queries);
    out
}

/// The shader and the build of the translator that made it.
fn decode(bytes: &[u8]) -> Option<(Translation, Vec<u8>)> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let made_by = r.list()?;
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let mut ray_queries = RayQueries::default();
    if !r.0.is_empty() {
        if r.take(4)? != RAY_QUERIES {
            return None;
        }
        let n = r.word()? as usize;
        let mut tlas_srvs = Vec::with_capacity(n.min(16));
        for _ in 0..n {
            let tlas = u8::try_from(r.word()?).ok()?;
            let table = u8::try_from(r.word()?).ok()?;
            tlas_srvs.push((tlas, table, r.word()?));
        }
        let mut counts = [0u16; 4];
        for c in &mut counts {
            *c = u16::try_from(r.word()?).ok()?;
        }
        let has_why = r.word()? != 0;
        let why = String::from_utf8(r.list()?).ok()?;
        ray_queries = RayQueries {
            tlas_srvs,
            found: [counts[0], counts[1]],
            lifted: [counts[2], counts[3]],
            why: has_why.then_some(why),
        };
        // (An empty record is never written.)
        if ray_queries == RayQueries::default() {
            return None;
        }
    }
    r.0.is_empty().then_some((
        (HostShader {
            stage,
            dxil,
            user_data,
            samplers,
            static_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            root_indexed_views,
            half_views,
        }, ray_queries),
        made_by,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shader() -> Translation {
        (host(), RayQueries::default())
    }

    fn host() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: b"DXBC and the rest".to_vec(),
            user_data: vec![UserData {
                index: 8,
                slot: 1,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
            static_samplers: vec![StaticSampler::from_words([
                0x400,
                0xc0_0000,
                0x18f0_0000,
                0,
            ])],
            root_cbvs: vec![2],
            root_srvs: vec![0, 3],
            root_uavs: vec![1],
            root_indexed_views: vec![RootIndexedView {
                table_slot: 1,
                constant_slot: 2,
                constant_dword: 3,
                byte_offset: 32,
                shift: 5,
            }],
            half_views: vec![(0, 8), (4, 0)],
        }
    }

    #[test]
    fn a_set_found_whole_is_forgotten_when_an_entry_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let containers = [b"one container".as_slice(), b"another".as_slice()];
        let translate = |_: &[u8]| Ok(shader());
        let present = Present::of_in(&cache, &build, &containers).unwrap();
        assert!(!present.recorded());
        present.record();
        assert!(present.recorded());
        assert_eq!(
            Present::of_in(&cache, &build, &containers).unwrap().stamp,
            present.stamp
        );
        // Another set, or the same under another build, is not the one found.
        assert!(
            !Present::of_in(&cache, &build, &containers[..1])
                .unwrap()
                .recorded()
        );
        assert!(
            !Present::of_in(&cache, &[8; 32], &containers)
                .unwrap()
                .recorded()
        );

        // A new entry leaves it whole.
        assert_eq!(
            cached(&cache, &build, containers[0], translate),
            Ok(shader())
        );
        assert!(present.recorded());
        // One of an earlier translator, translated again in its place, does not.
        assert_eq!(
            cached_by(&cache, &build, "an earlier build", containers[1], translate),
            Ok(shader())
        );
        assert!(present.recorded());
        assert_eq!(
            cached(&cache, &build, containers[1], translate),
            Ok(shader())
        );
        assert!(!present.recorded());
    }

    #[test]
    fn translations_come_back_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

        // Another build translates again.
        assert_eq!(cached(&cache, &[8; 32], container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        // A damaged entry is a miss, translated and stored again.
        for e in walk(dir.path()) {
            std::fs::write(e, b"VSH2 broken").unwrap();
        }
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);

        // Failures are not stored.
        let fail = |_: &[u8]| Err::<Translation, _>("unsupported".to_owned());
        assert!(cached(&cache, &build, b"other", fail).is_err());
    }

    fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                files.extend(walk(&e.path()));
            } else {
                files.push(e.path());
            }
        }
        files
    }

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let bytes = encode(&shader(), "made by");
        assert_eq!(decode(&bytes), Some((shader(), b"made by".to_vec())));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(b"VSH0"), None);
        // Entries of the encoding before the translator's build was in them.
        let mut v1 = bytes.clone();
        v1[3] = b'1';
        assert_eq!(decode(&v1), None);
    }

    /// A translation's ray queries come back with it; one without any is
    /// encoded as before they were kept.
    #[test]
    fn ray_queries_round_trip_only_when_there_are_some() {
        let plain = encode(&shader(), "made by");
        let traced = (
            host(),
            RayQueries {
                tlas_srvs: vec![(230, 4, 12), (231, 4, 20)],
                found: [5, 1],
                lifted: [4, 1],
                why: Some("unrecognized live-out value".to_owned()),
            },
        );
        let bytes = encode(&traced, "made by");
        assert_eq!(&bytes[..plain.len()], plain.as_slice());
        assert_eq!(decode(&bytes), Some((traced.clone(), b"made by".to_vec())));
        // No reason given, counts only.
        let counted = (
            host(),
            RayQueries {
                found: [2, 0],
                ..RayQueries::default()
            },
        );
        let counted_bytes = encode(&counted, "made by");
        assert_eq!(decode(&counted_bytes), Some((counted, b"made by".to_vec())));
        // Damage in the section: refused.
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        let mut tag = bytes.clone();
        tag[plain.len()] = b'X';
        assert_eq!(decode(&tag), None);
    }

    /// An entry an earlier build of the translator made, under the same
    /// version, is translated again in its place, and a different result
    /// counted.
    #[test]
    fn entries_of_an_earlier_translator_are_translated_again() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [9u8; 32];
        let container = b"a container of an earlier build".as_slice();
        let runs = AtomicU64::new(0);
        let old = || {
            let mut s = shader();
            s.0.dxil = b"the old translation".to_vec();
            s
        };
        let first = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(old())
        };
        assert_eq!(
            cached_by(&cache, &build, "build a", container, first),
            Ok(old())
        );
        let now = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        let (stale, refreshed, changed) = stale_counts();
        // The next build, same version: translated again and kept.
        assert_eq!(
            cached_by(&cache, &build, "build b", container, now),
            Ok(shader())
        );
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        // Now the entry is this build's: served.
        assert_eq!(
            cached_by(&cache, &build, "build b", container, now),
            Ok(shader())
        );
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        // (Other tests count too; these at least.)
        let (s, r, c) = stale_counts();
        assert!(s > stale && r > refreshed && c > changed, "{s} {r} {c}");
    }
}
