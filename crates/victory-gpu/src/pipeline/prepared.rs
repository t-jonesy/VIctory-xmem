use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use windows::Win32::Graphics::Direct3D12::{D3D12_CACHED_PIPELINE_STATE, ID3D12PipelineState};

thread_local! { static KEY: RefCell<Option<String>> = const { RefCell::new(None) }; }

thread_local! { static LIVE: Cell<bool> = const { Cell::new(false) }; }

static NATIVE: OnceLock<String> = OnceLock::new();
static RESTORED: AtomicU64 = AtomicU64::new(0);

pub(super) fn with<T>(key: &str, f: impl FnOnce() -> T) -> T {
    let old = KEY.with_borrow_mut(|k| k.replace(key.to_owned()));
    let result = f();
    KEY.with_borrow_mut(|k| *k = old);
    result
}

pub(super) fn restoring<T>(key: &str, f: impl FnOnce() -> T) -> T {
    let old = LIVE.replace(true);
    let result = with(key, f);
    LIVE.set(old);
    result
}

pub(super) fn active() -> bool {
    KEY.with_borrow(Option::is_some)
}

fn root(dir: &Path) -> PathBuf {
    dir.join(NATIVE.get_or_init(|| {
        let name = |key| format!("native-{}-{key}", super::known::SHADOW_REVISION);
        name(super::known::fingerprint())
    }))
}

fn path(dir: &Path, key: &str) -> PathBuf {
    root(dir).join(&key[..2]).join(format!("{key}.pso"))
}

pub(super) fn inventory(dir: &Path) -> HashSet<String> {
    let mut found = HashSet::new();
    for sub in std::fs::read_dir(root(dir)).into_iter().flatten().flatten() {
        for e in std::fs::read_dir(sub.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let filename = e.file_name();
            if let Some(key) = filename.to_str().and_then(|n| n.strip_suffix(".pso"))
                && key.len() == 32
                && key.bytes().all(|c| c.is_ascii_hexdigit())
                && e.metadata().is_ok_and(|m| m.is_file() && m.len() > 64)
            {
                found.insert(key.to_owned());
            }
        }
    }
    found
}

/// Writes `blob` under `path` (its name and hash first, checked when it is
/// read back: a file cut short or left empty by a crash is refused and the
/// pipeline made again). Never flushed to the disk.
///
/// Not by `victory warm` either: there a flush (Wine's `FlushFileBuffers`,
/// an `fsync`) cost 6.6 ms a file with one writer and 10.8 ms with ten
/// (btrfs on NVMe), against a median of 10.3 ms for making a pipeline (a
/// warm of 89,159). A warm process that ends does not lose what it wrote;
/// only the machine going down does, and then a file not yet on the disk
/// is missing or empty, made again by the next warm, or cut short, which
/// the hash refuses at first use, where it is made again and saved.
///
/// While the title plays nothing is written on the
/// worker that made the pipeline ([`save_later`]). With the cache on a
/// rotating disk that the title's streaming keeps busy (io pressure 50 to
/// 60 %), each flush forced a journal commit that waited
/// seconds behind the title's reads: the pipeline workers sat in
/// `jbd2_log_wait_commit` for 60 s of 100 sampled, and a draw that waited for
/// its first-use pipeline waited for the disk (a 2.7 KB mesh shader with a
/// 1.7 KB pixel shader took 10.5 s, past the 10 s budget of a pass over the
/// screen). Worse, Wine's server, one thread that opens, renames and closes
/// files for every thread of the process, then waited for the same journal
/// (`do_get_write_access`) or for room in the disk's queue
/// (`blk_mq_get_tag`), and every thread that asked it anything stood still
/// with it: the log fell silent for up to 7 s, with the title's present
/// taking 4 to 5 s.
fn save(path: &Path, name: &str, blob: &[u8]) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}-{n}.tmp", std::process::id()));
    std::fs::create_dir_all(path.parent().unwrap())?;
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(name.as_bytes())?;
        f.write_all(blake3::hash(blob).as_bytes())?;
        f.write_all(blob)?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

/// A file for [`save_later`]'s thread, or a request to say when all those
/// before it are written.
enum Job {
    Save(PathBuf, String, Vec<u8>),
    Flush(mpsc::Sender<()>),
}

/// Files made during play that were not written because the thread's queue
/// was full (the pipeline is used all the same; the next run makes it again).
static NOT_SAVED: AtomicU64 = AtomicU64::new(0);

fn store() -> Option<&'static SyncSender<Job>> {
    static STORE: OnceLock<Option<SyncSender<Job>>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Job>(1024);
            std::thread::Builder::new()
                .name("victory-pipeline-store".into())
                .spawn(move || {
                    for job in rx {
                        match job {
                            Job::Save(path, name, bytes) => {
                                if let Err(e) = save(&path, &name, &bytes) {
                                    tracing::warn!(%e, file = %path.display(), "native pipeline not saved");
                                }
                            }
                            Job::Flush(done) => {
                                let _ = done.send(());
                            }
                        }
                    }
                })
                .inspect_err(|e| tracing::warn!(error = %e, "no thread to save native pipelines"))
                .ok()?;
            Some(tx)
        })
        .as_ref()
}

/// Saves `bytes` under `path` on a thread of its own, unflushed (see
/// [`save`]): the worker that made the pipeline hands it to the draw that
/// waits for it at once. A pipeline asked for again before its file is
/// written is made again, as it was before it was first saved.
fn save_later(path: PathBuf, name: &str, bytes: Vec<u8>) {
    let Some(store) = store() else {
        if let Err(e) = save(&path, name, &bytes) {
            tracing::warn!(%e, file = %path.display(), "native pipeline not saved");
        }
        return;
    };
    if store.try_send(Job::Save(path, name.to_owned(), bytes)).is_err() {
        let n = NOT_SAVED.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::warn!(n, "native pipelines not saved: their writer is behind");
        }
    }
}

/// Waits (at most `most`) for the files handed to [`save_later`] so far to
/// be written: at the end of a run.
pub(super) fn flush(most: std::time::Duration) {
    let Some(store) = store() else { return };
    if let Err(error) = super::flush::queue(store, Job::Flush, most) {
        tracing::warn!(%error, "native pipeline cache flush incomplete");
    }
}

pub(super) fn rectangle(vs: &[u8], ps: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let emit = || victory_shader::emit::rect_list_gs(vs, ps).map_err(|e| e.to_string());
    let Some(dir) = super::library::folder() else {
        return emit();
    };
    let mut hash = blake3::Hasher::new();
    hash.update(crate::shader_cache::SOURCE.as_bytes());
    for code in [vs, ps.unwrap_or_default()] {
        hash.update(&(code.len() as u64).to_le_bytes());
        hash.update(code);
    }
    let key = hash.finalize().to_hex();
    let name = &key[..32];
    let path = dir
        .join("rectangle-stages")
        .join(&key[..2])
        .join(format!("{key}.gs"));
    if let Ok(data) = std::fs::read(&path)
        && data.len() > 64
        && &data[..32] == name.as_bytes()
        && data[32..64] == *blake3::hash(&data[64..]).as_bytes()
    {
        return match data[64] {
            1 => Ok(data[65..].to_vec()),
            _ => Err(String::from_utf8_lossy(&data[65..]).into_owned()),
        };
    }
    let made = emit();
    let mut bytes = vec![u8::from(made.is_ok())];
    bytes.extend_from_slice(match &made {
        Ok(code) => code,
        Err(err) => err.as_bytes(),
    });
    // During play: written later, by another thread (see `save`).
    if LIVE.get() {
        save_later(path, name, bytes);
        return made;
    }
    if let Err(e) = save(&path, name, &bytes) {
        eprintln!(
            "Could not save generated geometry shader {}: {e}. Rerun play to resume.",
            path.display()
        );
        std::process::exit(2);
    }
    made
}

pub(super) fn pipeline(
    name: &str,
    create: impl Fn(D3D12_CACHED_PIPELINE_STATE) -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    let dir = super::library::folder().ok_or_else(windows::core::Error::empty)?;
    let key = KEY.with_borrow(|k| k.as_deref().unwrap().to_owned());
    let path = path(&dir, &key);
    static OTHER: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let load = |file: &[u8]| {
        if file.len() <= 64 || file[..32] != *name.as_bytes() {
            return None;
        }
        let bytes = &file[64..];
        if file[32..64] != *blake3::hash(bytes).as_bytes() {
            return None;
        }
        create(D3D12_CACHED_PIPELINE_STATE {
            pCachedBlob: bytes.as_ptr().cast(),
            CachedBlobSizeInBytes: bytes.len(),
        })
        .ok()
    };
    if let Ok(file) = std::fs::read(&path) {
        if let Some(pso) = load(&file) {
            let n = RESTORED.fetch_add(1, Ordering::Relaxed) + 1;
            super::library::LOADED.fetch_add(1, Ordering::Relaxed);
            if n.is_power_of_two() {
                tracing::info!(n, "native pipelines restored");
            }
            return Ok(pso);
        }
        tracing::warn!(name, "native pipeline rejected; rebuilding");
    }
    let others = OTHER.get_or_init(|| {
        let current = root(&dir);
        let mut old: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|s| s.starts_with("native-"))
                    && e.path() != current
                    && e.file_type().is_ok_and(|t| t.is_dir())
            })
            .collect();
        old.sort_by_key(|e| std::cmp::Reverse(e.metadata().ok().and_then(|m| m.modified().ok())));
        old.into_iter().map(|e| e.path()).collect()
    });
    for other in others {
        let old = other.join(&key[..2]).join(path.file_name().unwrap());
        let Ok(file) = std::fs::read(&old) else {
            continue;
        };
        let Some(pso) = load(&file) else {
            continue;
        };
        std::fs::create_dir_all(path.parent().unwrap())
            .and_then(|_| {
                std::fs::hard_link(&old, &path).or_else(|_| save(&path, name, &file[64..]))
            })
            .map_err(|e| {
                tracing::error!(%e, file = %path.display(), "native pipeline not saved");
                windows::core::Error::empty()
            })?;
        super::library::LOADED.fetch_add(1, Ordering::Relaxed);
        return Ok(pso);
    }
    if LIVE.get() {
        tracing::warn!(name, file = %path.display(), "native pipeline missed at first use");
    }
    let pso = create(Default::default())?;
    let blob = unsafe { pso.GetCachedBlob()? };
    let len = unsafe { blob.GetBufferSize() };
    if len == 0 {
        return Err(windows::core::Error::empty());
    }
    let data = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), len) };
    // A first use during play: the draw waiting for this pipeline gets it
    // now; its file is written by another thread, unflushed (see `save`).
    if LIVE.get() {
        save_later(path, name, data.to_vec());
        super::library::MADE.fetch_add(1, Ordering::Relaxed);
        return Ok(pso);
    }
    save(&path, name, data).map_err(|err| {
        tracing::error!(%err, file = %path.display(), "native pipeline not saved");
        windows::core::Error::empty()
    })?;
    super::library::MADE.fetch_add(1, Ordering::Relaxed);
    Ok(pso)
}

/// Processes that make the pipelines before the game: two thirds of the
/// logical processors, as `victory warm` takes by itself, at most 16 and as
/// many as the memory takes (768 MiB each beside 8 GiB). Half of them, at
/// most 10, left a 24-thread i7-13700K 38% idle for the half hour a new
/// translator takes (2026-12-02: 7,000 of 94,839 in 170 s, workers at 100%).
pub(super) fn jobs() -> usize {
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    let memory = crate::host::available_physical_ram()
        .map_or(4, |n| (n.saturating_sub(8 << 30) / (768 << 20)) as usize);
    memory.min(cpus * 2 / 3).clamp(1, 16)
}

pub(super) fn warm() -> io::Result<()> {
    let jobs = jobs();
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["warm", "--jobs", &jobs.to_string()])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "pipeline preparation failed ({status}); rerun play to resume"
        )))
    }
}
