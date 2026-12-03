//! The tap on the title's `XboxBvhBuilder.dll` for hardware ray tracing
//! (`VICTORY_HW_RT=1`; without it nothing is wrapped).
//!
//! The title's builder stays loaded and does all its own work: every call
//! goes to it first, so the console structures stay real (the traversal loops
//! the translator could not lift walk them) and prebuild sizes, compaction
//! and validation stay the builder's. Its build, rehydrate and copy calls are
//! then handed, with the same arguments, to `victory_gpu::hwrt`, which builds
//! a host DXR structure for each in the title's list right after the
//! builder's own work. The size it answers before a build is handed on too
//! (the bytes the title gives that build: `hwrt` drops the host structures
//! kept inside them). The other exports (constructor, destructor, Morton
//! codes, the two validations) record nothing and bind to the DLL unchanged.
//!
//! Imports bound by the loader are tapped ([`TapBuilder`]), at startup and
//! for DLLs the title loads later, as `bink::SkipMovies` does; an export
//! looked up with `GetProcAddress` is not (counted calls show it: none of
//! the builder's would reach `hwrt`).
//!
//! The export names are the DLL's whole table (12), from VIctory-NVIDIA PR
//! #3706 (GPL-3.0), which replaced the DLL instead.

use std::sync::atomic::{AtomicUsize, Ordering};

use victory_gpu::hwrt::{XboxBatchedBuildDesc2, XboxBuildDesc, XboxBuildInputs, XboxPostbuildDesc};
use victory_gpu::object::{HRESULT, Object};
use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

type List = *const Object;
type Builder = *mut std::ffi::c_void;

/// The 12 exports of `XboxBvhBuilder.dll` (MSVC x64 names).
const EXPORTS: [&str; 12] = [
    "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z",
    "??1XboxBvhBuilder@@QEAA@XZ",
    "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z",
    PREBUILD_INFO,
    BUILD,
    BUILD_BATCHED2,
    COPY,
    REHYDRATE_BATCHED2,
    REHYDRATE_BATCHED,
    REHYDRATE_CPU,
    "?ValidateRehydrateAccelerationStructureBuildDesc@XboxBvhBuilder@@QEAAJPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
    "?CpuValidateResultX@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
];

const BUILD: &str = "?BuildRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@IPEBUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC@@@Z";
const BUILD_BATCHED2: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
const COPY: &str = "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z";
const REHYDRATE_BATCHED2: &str = "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z";
const REHYDRATE_BATCHED: &str = "?RehydrateRaytracingAccelerationStructureBatchedX@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z";
const REHYDRATE_CPU: &str = "?RehydrateRaytracingAccelerationStructureX@XboxBvhBuilder@@QEAAJPEAUID3D12Device11@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z";

const PREBUILD_INFO: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";

/// The tapped exports, in [`ORIGINALS`]' order.
const TAPPED: [&str; 7] = [
    BUILD,
    BUILD_BATCHED2,
    COPY,
    REHYDRATE_BATCHED2,
    REHYDRATE_BATCHED,
    REHYDRATE_CPU,
    PREBUILD_INFO,
];

/// The title's own export for each of [`TAPPED`], stored before its wrapper
/// is bound.
static ORIGINALS: [AtomicUsize; 7] = [const { AtomicUsize::new(0) }; 7];

/// The title's export `i` of [`TAPPED`] as `F`.
///
/// # Safety
/// `F` must be export `i`'s type, and its wrapper bound (so it is stored).
unsafe fn original<F: Copy>(i: usize) -> F {
    let address = ORIGINALS[i].load(Ordering::Acquire);
    assert_ne!(address, 0, "a builder wrapper without its export");
    assert_eq!(size_of::<F>(), size_of::<usize>());
    // SAFETY: the caller's; an address the loader resolved for this export.
    unsafe { std::mem::transmute_copy::<usize, F>(&address) }
}

type BuildFn = extern "system" fn(Builder, List, *const XboxBuildDesc, u32, *const XboxPostbuildDesc);
type BuildBatched2Fn = extern "system" fn(Builder, List, u32, *const XboxBatchedBuildDesc2);
type CopyFn = extern "system" fn(Builder, List, u64, u64, u32);
type RehydrateBatched2Fn =
    extern "system" fn(Builder, List, u32, *const XboxBuildDesc, *const u64) -> HRESULT;
type RehydrateBatchedFn = extern "system" fn(Builder, List, u32, *const XboxBuildDesc) -> HRESULT;
type RehydrateCpuFn = extern "system" fn(Builder, *const Object, *const XboxBuildDesc) -> HRESULT;

extern "system" fn build(
    this: Builder,
    list: List,
    desc: *const XboxBuildDesc,
    num_postbuild: u32,
    postbuild: *const XboxPostbuildDesc,
) {
    // SAFETY: export 0's type; bound only once stored.
    let title = unsafe { original::<BuildFn>(0) };
    title(this, list, desc, num_postbuild, postbuild);
    victory_gpu::hwrt::build_single(list, desc);
}

extern "system" fn build_batched2(
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBatchedBuildDesc2,
) {
    // SAFETY: as above, export 1.
    let title = unsafe { original::<BuildBatched2Fn>(1) };
    title(this, list, num_descs, descs);
    victory_gpu::hwrt::build_batched2(list, num_descs, descs);
}

extern "system" fn copy(this: Builder, list: List, dest_va: u64, src_va: u64, mode: u32) {
    // SAFETY: as above, export 2.
    let title = unsafe { original::<CopyFn>(2) };
    title(this, list, dest_va, src_va, mode);
    victory_gpu::hwrt::copy_as(list, dest_va, src_va, mode);
}

extern "system" fn rehydrate_batched2(
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBuildDesc,
    src_vas: *const u64,
) -> HRESULT {
    // SAFETY: as above, export 3.
    let hr = unsafe { original::<RehydrateBatched2Fn>(3) }(this, list, num_descs, descs, src_vas);
    if hr >= 0 {
        victory_gpu::hwrt::rehydrate_batched(list, num_descs, descs);
    }
    hr
}

extern "system" fn rehydrate_batched(
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBuildDesc,
) -> HRESULT {
    // SAFETY: as above, export 4.
    let hr = unsafe { original::<RehydrateBatchedFn>(4) }(this, list, num_descs, descs);
    if hr >= 0 {
        victory_gpu::hwrt::rehydrate_batched(list, num_descs, descs);
    }
    hr
}

extern "system" fn rehydrate_cpu(
    this: Builder,
    device: *const Object,
    desc: *const XboxBuildDesc,
) -> HRESULT {
    // SAFETY: as above, export 5.
    let hr = unsafe { original::<RehydrateCpuFn>(5) }(this, device, desc);
    if hr >= 0 {
        victory_gpu::hwrt::rehydrate_on_cpu(desc);
    }
    hr
}

type PrebuildInfoFn =
    extern "system" fn(Builder, *const XboxBuildInputs, *const std::ffi::c_void, *mut u64);

/// The size the title asks before a build: the builder's own answer, then
/// kept by `hwrt`, which takes the bytes of a build as the title's to give
/// (the host structures kept inside them go with the build).
extern "system" fn prebuild_info(
    this: Builder,
    inputs: *const XboxBuildInputs,
    stream: *const std::ffi::c_void,
    info: *mut u64,
) {
    // SAFETY: as above, export 6.
    let title = unsafe { original::<PrebuildInfoFn>(6) };
    title(this, inputs, stream, info);
    victory_gpu::hwrt::title_prebuild(inputs, info);
}

/// The wrappers, in [`TAPPED`]' order.
fn wrappers() -> [usize; 7] {
    [
        build as *const () as usize,
        build_batched2 as *const () as usize,
        copy as *const () as usize,
        rehydrate_batched2 as *const () as usize,
        rehydrate_batched as *const () as usize,
        rehydrate_cpu as *const () as usize,
        prebuild_info as *const () as usize,
    ]
}

/// The address to bind for `dll!name` (resolved to the title's `address`):
/// its wrapper when the import is one of [`TAPPED`] and the switch is on.
pub fn wrap(dll: &str, name: &str, address: usize) -> usize {
    wrap_with(victory_gpu::hwrt::requested(), dll, name, address)
}

fn wrap_with(on: bool, dll: &str, name: &str, address: usize) -> usize {
    if !on || address == 0 || !dll.eq_ignore_ascii_case("XboxBvhBuilder.dll") {
        return address;
    }
    let Some(i) = TAPPED.iter().position(|&n| n == name) else {
        if !EXPORTS.contains(&name) {
            tracing::warn!(name, "an XboxBvhBuilder import not in its known table: bound, not tapped");
        }
        return address;
    };
    // One builder DLL: a second with another address is bound untapped.
    let first = ORIGINALS[i].compare_exchange(0, address, Ordering::AcqRel, Ordering::Acquire);
    if first.is_err_and(|bound| bound != address) {
        tracing::error!(name, "a second XboxBvhBuilder: its builds get no host structures (a bug)");
        return address;
    }
    tracing::info!(name, "XboxBvhBuilder export tapped for hardware ray tracing");
    wrappers()[i]
}

/// Resolves through `inner`, binding the title's builder exports that build,
/// rehydrate or copy to the wrappers above when `VICTORY_HW_RT=1`.
pub struct TapBuilder<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for TapBuilder<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_every_export_once_and_taps_seven_of_them() {
        let mut names = EXPORTS.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 12);
        // Members (`?Name@XboxBvhBuilder@@`), the constructor (`??0`) and the
        // destructor (`??1`).
        assert!(EXPORTS.iter().all(|n| n.contains("@XboxBvhBuilder@@")
            || n.starts_with("??0XboxBvhBuilder@@")
            || n.starts_with("??1XboxBvhBuilder@@")));
        assert!(TAPPED.iter().all(|t| EXPORTS.contains(t)));
        let mut tapped = TAPPED.to_vec();
        tapped.sort_unstable();
        tapped.dedup();
        assert_eq!(tapped.len(), 7);
        // Each wrapper is its own, in the exports' order.
        let mut wrapped = wrappers().to_vec();
        wrapped.sort_unstable();
        wrapped.dedup();
        assert_eq!(wrapped.len(), 7);
        assert_eq!(wrappers()[6], prebuild_info as *const () as usize);
        assert_eq!(TAPPED[6], PREBUILD_INFO);
    }

    static ASKED: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn title_prebuild_info(
        _: Builder,
        _: *const XboxBuildInputs,
        _: *const std::ffi::c_void,
        info: *mut u64,
    ) {
        ASKED.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the test's three words.
        unsafe { info.write(0x4_0000) };
    }

    /// The size wrapper gives the title the builder's own answer (`hwrt` is
    /// off in tests, so only that part shows).
    #[test]
    fn the_size_asked_is_the_builders_own_answer() {
        let w = wrap_with(
            true,
            "XboxBvhBuilder.dll",
            PREBUILD_INFO,
            title_prebuild_info as *const () as usize,
        );
        assert_eq!(w, prebuild_info as *const () as usize);
        let mut info = [0u64; 3];
        prebuild_info(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), info.as_mut_ptr());
        assert_eq!(info[0], 0x4_0000);
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn only_the_builders_tapped_exports_are_wrapped_with_the_switch() {
        let fake = 0x1234_5000;
        // Off: nothing changes.
        assert_eq!(wrap_with(false, "XboxBvhBuilder.dll", BUILD, fake), fake);
        // Another DLL, an untapped export, a missing one: unchanged.
        assert_eq!(wrap_with(true, "Bink2Scarlett.dll", BUILD, fake), fake);
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", EXPORTS[0], fake), fake);
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", BUILD, 0), 0);
        // On: the wrapper, the original kept (any case of the DLL's name).
        let w = wrap_with(true, "xboxbvhbuilder.dll", COPY, fake);
        assert_eq!(w, copy as *const () as usize);
        assert_eq!(ORIGINALS[2].load(Ordering::Acquire), fake);
        // The same DLL again (bound twice): the wrapper again.
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", COPY, fake), w);
        // A second DLL at another address: its own export, untapped.
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", COPY, fake + 16), fake + 16);
    }

    static RAN: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn title_rehydrate(
        _: Builder,
        _: List,
        n: u32,
        _: *const XboxBuildDesc,
    ) -> HRESULT {
        RAN.fetch_add(n as usize, Ordering::Relaxed);
        if n == 7 { -1 } else { 0 }
    }

    /// The wrapper runs the title's export first and returns its result
    /// (`hwrt` is off in tests, so only that part shows).
    #[test]
    fn the_wrapper_calls_the_title_first_and_returns_its_result() {
        let w = wrap_with(
            true,
            "XboxBvhBuilder.dll",
            REHYDRATE_BATCHED,
            title_rehydrate as *const () as usize,
        );
        assert_eq!(w, rehydrate_batched as *const () as usize);
        let null = std::ptr::null_mut();
        assert_eq!(rehydrate_batched(null, std::ptr::null(), 3, std::ptr::null()), 0);
        assert_eq!(rehydrate_batched(null, std::ptr::null(), 7, std::ptr::null()), -1);
        assert_eq!(RAN.load(Ordering::Relaxed), 10);
    }
}
