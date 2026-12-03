# tools/bpf: frame-outlier tracer

`frame-outliers.sh` attaches eBPF probes (bpftrace) to the running game and
writes one CSV line per frame (present to present), a detailed block for every
slow frame, and the game's VRAM/GTT placement once per second.  Use it to find
out what the frames behind the 1% lows have in common: GPU ring idle, waits
for page-table jobs, VA ioctls, buffer evictions, preemption, sleeps.

## Running it during a drive

Start the game, get into play, then in another terminal:

    tools/bpf/frame-outliers.sh --seconds 300

It finds the game (the `main` process with a `victory-submit` thread), checks
which probes the running kernel supports, and traces until Ctrl-C, `--seconds`
or game exit.  Output goes to `local/scratch/bpf/<timestamp>/` of the main
checkout:

| file | what |
|---|---|
| `frames.csv` | one row per frame (columns below) |
| `slow.txt` | a block per slow frame (also printed live) |
| `fdinfo.csv` | the game's memory placement from DRM fdinfo, once per second |
| `summary.txt` | `frame-outliers-summary.py` on the above |
| `meta.txt` | pid, Mesa library, options, which sections ran, kernel |
| `frame-outliers.bt` | the exact script that ran |

Useful options: `--factor 1.6` / `--abs-ms 45` (what counts as slow),
`--no-stacks` (cheaper; no kernel stack for the longest sleep),
`--mode typed|text` (force a probe set), `--no-va`, `--pingpong-frames 30`,
`--big-evict-mb 256`, `--no-fdinfo`, `--print-script` (print the script for
running bpftrace by hand).  Re-summarize later with
`python3 -I tools/bpf/frame-outliers-summary.py DIR/frames.csv [--skip N]`.

Needs bpftrace and `sudo -n`.  bpftrace runs pinned to CPUs 8-15,24-30 (off
the game's CCD and off CPU 31).  Measured cost (bpf_stats, kwin traced while
the benchmark ran): about 27 ms of CPU per second system-wide, most of it the
scheduler probes (`sched_switch` ~140k/s at ~90 ns, wakeups ~70k/s at ~60 ns);
the GPU job probes see ~4.5k jobs/s at 90-430 ns each (~4 ms/s).  Tracing the
game itself adds an estimated 15-25 ms/s (its ~57k switches/s take the full
path, ~1-2 us per key-thread switch-out with stacks on): roughly 0.1-0.15% of
the machine, none of it on the game's CCD.  The fdinfo sampler
costs ~1-2 ms of CPU per second and takes no locks the game's submissions use.

## Kernel support (picked automatically)

- **typed** (default where it loads): fentry on `drm_sched_entity_push_job`,
  `amdgpu_job_run`, `drm_sched_fence_finished`, `amdgpu_bo_move_notify`, and the
  raw tracepoint `drm_sched_job_add_dep` (job and fence pointers).  Gives the
  ring by scheduler pointer, the kernel's own submit time, ring credits, whether
  a dependency had already signaled, and the owner of a moved buffer.
- **text** (fallback, e.g. an LTO kernel where a function is inlined or the BTF
  probes don't pass the verifier): the `gpu_scheduler:drm_sched_job_*` and
  `amdgpu:amdgpu_bo_move` format tracepoints.  Same columns; the typed-only
  ones (`gq_ahead`, `cred_gated`, `dep_sig`, `dep_pend`, `job_err`) stay 0,
  and buffer moves are only those made by game threads.
- **VA** (only on the VA2 test kernel): `amdgpu_gem_va2`,
  `amdgpu_gem_va_legacy`, `amdgpu_vm_unmap_sync`.  Without them the VA columns
  stay 0.

The wrapper dry-runs (compile + verifier) the candidates in the order typed+VA,
typed, text+VA, text and uses the first that loads; `meta.txt` and the CSV's
`feat` column (1 typed, 2 VA) say which one ran.

## Key columns

All times in microseconds, sizes in KiB unless named otherwise; counts are per
frame.  "Game" jobs are those pushed by game threads plus page-table (PT)
updates of the game's VM.

| columns | meaning |
|---|---|
| `iv_us`, `med_us`, `slow` | frame interval, rolling median, slow flag |
| `cs_n/us`, `va_n/us`, `sw_n/us` | CS ioctls, legacy GEM_VA ioctls, syncobj waits in game threads |
| `q_/r_/d_<kind>`, `ex_<kind>_us` | game jobs queued/run/done and GPU time, kind = gfx, comp, pt (page tables), ttm (buffer copies/clears), oth |
| `jw_us`, `jw_max_us` | game gfx/compute job wait from push to run (dependencies + VMID + ring credits) |
| `dep_pt/game/other` | dependencies of game jobs on game PT/TTM jobs, on game gfx/compute jobs, other; `dep_sig`/`dep_pend` split "other" into already signaled / still pending (typed) |
| `pt_clear` | PT jobs that waited for in-flight game GPU work (an implicitly synced unmap/replace) |
| `ptg_n/us/max_us` | PT-gated starts: game gfx/compute jobs whose wait ended when a game PT/TTM job finished, and the time waited for it |
| `ptg_imp_n/us`, `ptg_exp_n/us` | the same where that PT job came from an implicit / explicit unmap (VA); the rest is map/update PT or TTM work |
| `gidle_us/n/max_us`, `gi_pt/cpu/dep/foreign_us` | gfx ring idle within the frame, by what ended the gap: pt-gated, cpu-late (the game pushed after the ring drained), dep-wait, foreign (another process) |
| `gq_ahead` | sum over the frame's game gfx jobs of the jobs already in the ring when each started (divide by `r_gfx` for the average depth; typed) |
| `cred_gated` | game gfx jobs that started right after a job finished with the ring otherwise full: they waited for an `amdgpu.sched_hw_submission` credit (typed, estimate) |
| `vmflush`, `pte_upd`, `ptes`, `bomap/bounmap` | VM flushes on game jobs, page-table updates of the game VM, map/unmap in game threads |
| `va2_*` | GEM_VA2 calls and mappings by op, calls with explicit unmap, time (VA) |
| `val_*` | legacy GEM_VA calls by op (map, unmap, clear, replace) and time (VA) |
| `us_imp_n/pages/deps`, `us_exp_n/pages`, `us_delayed` | unmaps that were synchronized implicitly (waiting on `deps` fences of all the VM's work) or explicitly, and delayed frees (VA) |
| `pt_imp`, `pt_exp` | PT jobs pushed for implicit / explicit unmaps (VA) |
| `mv_ev/rs/oth_n/kb` | the game's buffers moved out of VRAM (eviction), into VRAM (restore) or between GTT and system |
| `mv_ev_byoth_n/kb` | of the evictions, those done by another process (memory pressure from e.g. the compositor or streaming host) |
| `o_ev/rs/oth_n/kb` | other processes' buffers moved (typed only) |
| `alloc_n/kb` | first placement of new game buffers (not counted as moves) |
| `pp_n/kb`, `pp_o_n` | ping-pong: a buffer moved out of VRAM and back (or back and out again) within `--pingpong-frames` frames; game / others |
| `mv_max_kb`, `big_evict` | largest single move; 1 if the frame's evictions (all processes) exceeded `--big-evict-mb` (e.g. a scanout buffer being placed) |
| `sub_/rel_/list_/late_/vq_/pres_on/off/rq_us` | key threads' on-CPU, off-CPU and longest run-queue wait |
| `maxoff_*`, `rqmax_*`, `invol`, `ccd1_ins`, `migr` | longest key-thread sleep / run-queue wait and who, involuntary switches, switch-ins on CCD1, migrations |

`fdinfo.csv` (per second, summed over the game's DRM clients):
`vram_kib`/`gtt_kib` resident, `evicted_kib` = **amd-evicted-vram** (buffers
that want VRAM but sit elsewhere: if this rises and never falls back, buffers
spilled to GTT are not coming back), `req_vram_kib`/`req_gtt_kib` requested,
`dev_vram_mib`/`dev_gtt_mib` device-wide use, `dmem_mib` the game cgroup's
dmem charge.  `mono_ns` matches `frames.csv` `mono_ns`; the summary lists
the placement at the slowest frames.

## Testing without the game

`FO_FRAME_FUNC=LIB:FUNC` replaces the present uprobe with any function of the
traced process, e.g. kwin as a stand-in GPU client:

    FO_FRAME_FUNC=/usr/lib/libkwin.so.6:_ZN4KWin10Compositor9compositeEPNS_10RenderLoopE \
        tools/bpf/frame-outliers.sh --pid $(pgrep -x kwin_wayland) --seconds 10
