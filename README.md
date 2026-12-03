# VIctory xmem

[VIctory](https://github.com/Marvisak/VIctory) on Linux with an AMD card.
A patched RADV maps the title's memory straight into the GPU, the way the
console shares it, so nothing is copied back and forth every frame.

No game files in here. Bring your own dump.

## Status (2026-11-27)

About 44 fps at 1080p (Series X profile, ray tracing off) on the one machine
tested: Ryzen 9 5950X, 32 GB, RX 9070 XT, Arch, Wine 11.22.

## Run

```sh
./setup.sh
# The first run asks for your game folder and writes run.conf (or write GAME=/path/to/your/dump in it)
./run.sh shaders
./run.sh play
```

`setup.sh` fetches and builds Mesa, vkd3d-proton, a wineserver for your Wine,
the Windows SDK and VIctory itself. It names any tool it misses. Fetching the
SDK asks you to accept Microsoft's license (`XWIN_ACCEPT_LICENSE=1 ./setup.sh`
accepts it unattended).
Saves, caches and logs stay in `local/`.

The first `play` prepares every pipeline from your dump before the game opens:
several minutes and about 6 GiB of cache. If you interrupt it, run `play` again
and it resumes. With `VICTORY_WARM=0` the game opens at once
instead and each pipeline is made the first time it is drawn: missing
geometry and stutter at first, less each run as the cache fills.

Settings go after the mode, or in `run.conf`:

| Setting | Effect |
|---------|--------|
| `CONSOLE=series-s` | Series S profile |
| `VICTORY_OUTPUT=2560x1440` | Output size: 1280x720, 1664x936, 1920x1080, 2560x1440 or 3840x2160. 2560x1440 by default; with FSR 4, 3840x2160 unless set |
| `VICTORY_FULLSCREEN=1` | Borderless full screen |
| `VICTORY_FULLSCREEN_RES=2560x1440` | Its size, if not the screen's |
| `VICTORY_BVH_BUILDER=0` | No ray tracing |
| `VICTORY_BVH_HARDWARE=0` | Ray tracing without the card's own node test |
| `VICTORY_UNIFORM_FIRST_LANE=1` | A console first-lane read under a guard stays scalar on the host, so the ray-tracing walkers read nodes, instances and their stacks with scalar loads instead of a directory lookup and a loop over the lanes' views per dword. Off by default; changes the translations, so shaders are prepared again once (`./run.sh shaders` and a warm) |
| `VICTORY_UNIFORM_MEMORY=1` | Reads of title memory by address go through one view the same in every lane: a scalar read (`s_load` by address) through the first lane's, a per-lane read of several dwords in turns by view, instead of the host compiler's loop over the lanes' views around every dword. Off by default; changes the translations, so shaders are prepared again once (`./run.sh shaders` and a warm) |
| `VICTORY_BVH_CARD_READS=1` | Experimental. The ray-tracing walkers (the programs that run the node test) read title memory by address at the card's own addresses, where the card's node test reads the nodes: one load a read, no directory look, no loop over the lanes' views, no fault notes. Needs the node test on the card and the Mesa and vkd3d-proton built with the `RADV.bvh64` loads (`patches/`); a probe process checks the driver, and without it the switch stays off. Off by default; the shader cache keys on it |
| `VICTORY_PAGES=0` | Title memory stays where it starts, RAM or card |
| `VICTORY_PAGE_PASS_MS`, `VICTORY_PAGE_MOVE_MB` | Paging interval and pass budget, default 400 ms and 32 MiB |
| `VICTORY_PAGE_ADAPTIVE=1` | Adjust the discretionary page budget using migration time and render-thread present intervals |
| `VICTORY_PAGE_SAMPLE=1`, `VICTORY_LOOP_PROBE=<shader hash prefix>` | Sample pages visited by a selected BVH traversal shader in a diagnostics build |
| `VICTORY_POOL_MOVE=1` | Drain occupied texture blocks under VRAM pressure |
| `VICTORY_CARD_PULL=0` | The CPU reads title memory on the card itself (about 100 MB/s) instead of by the card's copies |
| `VICTORY_PAGES_SEEN=1` | Also move to the card title pages it was only shown, never read hot (off: they filled VRAM at 8 MB/s) |
| `KEEP_FREE=4096` | MiB of RAM left to the rest of the system (default 8192); the game gets what is available less this, and stutters under 12 GiB |
| `VICTORY_FSR_4K=performance` | FSR 4 (quality, balanced or performance) to `VICTORY_OUTPUT`, 4K unless set, after `./setup.sh fsr4` |
| `VICTORY_FIDELITYFX_FRAMEGEN=1` | AMD frame generation (FSR 3.1) on top of `VICTORY_FSR_4K`. An interface the title presents on a plane of its own stays sharp; otherwise it is interpolated with the scene |
| `VICTORY_UI_PLANE=3840x2160` | Separate HUD plane of that size, including with host FSR (at the FSR output size). At a 1920x1080 output a 4K HUD plane is on by default; `VICTORY_UI_PLANE=0` turns it off |
| `VICTORY_FSR_HOST=1` | FSR 4 for the title's own upscaling at its own sizes (Series S: 720p to 1080p), after `./setup.sh fsr4`. Series X picks its own upscaler instead, so there it needs `VICTORY_UPSCALER=7` too |
| `VICTORY_PRESENT_TIMING=1` | Log time spent in Present, successful render presents, SDK-generated frames and DXGI display timestamps where available |
| `VICTORY_SKIP_BINK=1` | Skip the title's movies that play once (logos, intro); `all` skips the looping menu backgrounds too (they stay dark). Off by default |
| `VICTORY_SKIP_INTRO=1` | Skip only the intro movie, straight to the menu (the other movies play) |
| `VICTORY_WARM=0` | Open the game without preparing pipelines first; they are made at first use |
| `VICTORY_PLACED_COPIED=1` | Share GPU-written mips with compatible placed views, including views made after a copy. Off by default |
| `VICTORY_KEEP_GPU_WRITTEN=1` | Preserve individual GPU-written mips through deferred title uploads. Enabled by `VICTORY_PLACED_COPIED=1` unless explicitly set to `0` |
| `VICTORY_MESH_ONE_DIM=1` | Indirect mesh records `(n, 0, 0)` run as `(n, 1, 1)` (black beach terrain fix). Off by default: reported to make character meshes explode on RDNA3 |
| `VICTORY_INDIRECT_TRUST=1` | Indirect executions read the title's argument records directly instead of through a clamping copy pass (+2.2% fps, 1% lows +7% on RX 9070 XT). Drops only safety caps; mesh records stay clamped while `VICTORY_MESH_ONE_DIM=1` is on. `=2` widens the title's own barriers instead; `VICTORY_INDIRECT_TRUST_CHECK=N` checks one execution in N against the clamp |
| `VICTORY_HID_PADS=0` | Don't read PlayStation or other HID pads XInput doesn't list (XInput pads only) |
| `VICTORY_PANEL=full` | Performance panel: `full` (everything), `compact` (graph and a summary line), `fps` (just the frame rate) or `off`. `F3` hides it, `Shift+F3` steps through the modes; the in-game menu changes it at once |
| `VICTORY_MENU=1` | In-game settings menu on `F1` (off by default): Up/Down select, Left/Right change, Del clear. It edits the settings in this table and saves the ones you change at once to `local/menu.conf` (read after `run.conf`; values that come from `run.conf` are shown but never copied there), and they apply at the next start (the menu's "Save and restart game" row restarts for you, "Quit game" closes it). Every setting, with its description and default, is listed in `run.conf.default`: add a switch there and it appears in the menu |
| `VICTORY_AUTO_START=1` | For testing: presses A every 2 s from 5 s after launch, with or without focus, until the title draws a world (at least 1000 draws a frame; `=<n>` for another threshold), so a run gets past the start screen on its own. Gives up after 10 minutes |
| `VICTORY_IN_PLACE_ALONE=dispatch` | Clamp in-place indirect dispatches (`all`: every kind) alone, outside any batch, against pop-in from records written later in the frame. Off by default: it cost about a third of the frame rate in testing (22 vs 15 fps) with nothing visibly missing |
| `VICTORY_RECORD_PLACES=1` | Shaders find a texture's view at the places its record in the title's heap carries instead of hashing its key every wave (`2`: typed buffers too). Off by default; changes the translations, so shaders are prepared again once (`./run.sh shaders` and a warm) |
| `VICTORY_RECORD_RANGES=1` | Shaders read a buffer they read as raw bytes (constant buffers among them) by its record in the title's heap alone: a constant buffer by the address and size its record names, any other buffer by the range the host writes into its record, instead of looking it up in the host's table (one load less in the chain before the data, some 15 scalar instructions less per buffer). Typed buffers then hash their places at any `VICTORY_RECORD_PLACES` level. Off by default; changes the translations, so shaders are prepared again once |
| `VICTORY_KEEP_HOST_BUFFERS=1` | Host lists' and preludes' command allocators are kept instead of made anew every 60 s, and idle host lists are not let go for age, while the card's memory is within its budget: the driver's command memory (command and upload blocks, in the card's memory) stays at the largest a list recorded instead of being freed and grown back block by block, each free an unmap whose page-table update waits for all queued work. Off by default; the per-second "host command allocators a second" line counts what is made and let go |
| `VICTORY_DRV_KEEP_BOS=1` | The driver keeps its own freed buffers (command buffers' IBs, upload buffers, fences; up to 8 MiB each) mapped and hands them out again for the same size and kind, instead of unmapping them: each unmap makes the kernel clear page-table entries, wait for the card's work in flight and flush its TLB before the next submission. Held up to `VICTORY_DRV_KEEP_BOS_MB` MiB (default 256), oldest dropped first; memory the title allocates is never kept. Off by default; needs the Mesa built from `patches/` |
| `VICTORY_DRV_VA2=1` | The driver changes page tables through `AMDGPU_GEM_VA2`, a proposed kernel ioctl (Natalie Vock's "Rework VM update ops for batching and explicit sync" v2, not merged; KMS 3.67): updates of its own buffers, the unified-memory copies and sparse binds go out many in one call and no longer wait for all work in flight. Every submission waits for the updates made before it; freed buffers are unmapped once the submissions made before the free are done, by a driver thread that waits for them (`VICTORY_DRV_VA2_REAPER=0`: checked after every submission on the submitting thread instead; `=2`: at once, as the kernel allows; work still running on them would fault). Only always-valid buffers can be unmapped without that wait, so the driver's own buffers (command buffers, upload buffers, descriptors, scratch) are made always valid too, as `RADV_PERFTEST=localbos` does (`VICTORY_DRV_VA2_LOCAL=0`: keep RADV's choice; then only the title's memory and unified memory use VA2). Mappings of exported or imported buffers keep the old ioctl. `VICTORY_DRV_VA2_CSWAIT=0` drops the submissions' own wait (the kernel still waits for page-table updates), `VICTORY_DRV_VA2_MINOR=<n>` sets the KMS minor to look for. Prints counts every 10 s and when the device goes away or the process exits. Off by default; on an older kernel it says so once and uses the old ioctl. Can be combined with `VICTORY_DRV_KEEP_BOS=1`; needs the Mesa built from `patches/` |
| `MUTE=1` | No sound |

The residency log includes the duration of the last pass and the number of
pages demoted after a CPU access within two seconds of promotion. Use
`VICTORY_RT_STAMPS=1` in a diagnostics build to compare GPU dispatch timings
between runs. The BVH page samples locate shader accesses and report residency
at readback time. Compare runs with fixed paging settings to measure benefit.

Present timing reports successful render-thread calls and the SDK's generated
count for the current generator. DXGI timestamps are optional and one sample
can cover several display presents. Compare at the same save, output size and
refresh rate. At 60 Hz with one generated frame per rendered frame, the target
render interval is about 33.3 ms.

With `VICTORY_NATIVE_GRAPHICS=1`, native 0x1c8 pipelines cache variants by
bound target formats, depth, sample count and topology. The NGG translator
accepts fixed, directly drawn procedural triangles with a three-vertex,
one-primitive allocation and literal connectivity (0, 1, 2).

To compare raw SRV load reuse across branches, use `VICTORY_SHADER_OPT=63`
for the default passes and `VICTORY_SHADER_OPT=191` to add the experimental
pass. The shader cache keys include this setting. Compare the same capture
with warm pipelines and check both the resulting image and GPU frame time.

### Compare an Xbox frame with a Victory recording

The diagnostics build can compare the images in a completed `VICTORY_RECORD`
capture with SDR PNGs from the console. Match the game build, scene, camera,
output dimensions, SDR color space and frame order before comparing. For one
present, pass one opaque 8-bit RGB PNG. For a sequence captured with
`VICTORY_RECORD_FRAMES=N`, pass a directory containing `frame-1.png` through
`frame-N.png`, one Xbox reference per recorded present.

```sh
victory replay compare-xbox capture-1 xbox-frames --out comparison
```

Open `comparison/index.html` to see the Xbox reference, recorded Victory
image and difference mask for each present. By default any RGB difference
counts. `--threshold 3` highlights a pixel when any channel differs by more
than three 8-bit values. The report directory must be new.

The replay traces up to six regional peak differences per frame. Click an
image for coordinates, or select exact output pixels on a new run with
`--pixel 640,360 --pixel 900,500`. The table shows the last observed change
at each probe. The command log records list and command indices, pipeline
names where available, and raw texel values before and after each change.
These probes observe the presented texture. A final copy can lead back to an
intermediate texture through the ordinary `replay --pixel` tool. Writes of
identical values have no observable change. Each traced present reports
whether its replay reproduced the recorded RGB image. Image comparison also
works when GPU replay is unavailable. The comparison uses the capture and
reference PNGs independently of a game installation.

## Patches

`patches/` holds what changes in Mesa, vkd3d-proton and Wine
(`<name>.<submodule>.patch`: in a submodule of it). Edit under
`deps/<name>`, rebuild with `./setup.sh <name>`, save with
`tools/patch.sh <name>`.

## Credits

[VIctory](https://github.com/Marvisak/VIctory) by Marvisak and contributors,
through [avatarmanz](https://github.com/avatarmanz/VIctory-7900XTX),
[fxceless](https://github.com/fxceless/victory-fork),
[DexNom](https://github.com/DexNom/VIctory),
[Belobug](https://github.com/Belobug/VIctory-Belobug-AMD),
[FQY55kai](https://github.com/FQY55kai/ZJOU-VICTORY),
[myokex](https://github.com/myokex/victory-amd),
[triippywhale](https://github.com/triippywhale/VIctory-7900XTX),
[trustno1-coder](https://github.com/trustno1-coder/VIctory-NVIDIA),
[PastiiJay](https://github.com/PastiiJay/klbf-lab), Geckomacabre,
cxy0072019-sketch and [gassy](https://codeberg.org/erry/coasting/src/branch/sex) for being a larper

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
