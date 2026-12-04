# Settings reference

[Back to README](../README.md)

"Unset" means no value is defined by default. The "Values" column lists menu
choices or the accepted range.

### Display and performance

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_PANEL` | `full` | full, compact, fps, off | Performance panel: everything, graph and summary line, frame rate only, or off. `F3` hides it; `Shift+F3` steps through modes |
| `VICTORY_LOG` | `info` | info, warn, error, off | Log level (stderr and run log). Also accepts a filter such as `victory_gpu=warn,info` |
| `VICTORY_PRESET` | unset | potato, low, medium, high, ultra | Preset base (see [Presets](../README.md#presets)) |
| `CONSOLE` | `series-x` | series-x, series-s | Console profile |
| `VICTORY_OUTPUT` | `2560x1440` | 1280x720, 1664x936, 1920x1080, 2560x1440, 3840x2160 | Output size. With FSR 4, 3840x2160 unless set. Series S: 1920x1080 unless set; larger sizes stop the title while it starts ([#66](https://github.com/lobomfz/VIctory-xmem/issues/66)) |
| `VICTORY_FULLSCREEN` | unset | 0, 1 | `1`: borderless fullscreen |
| `VICTORY_FULLSCREEN_RES` | unset | Same sizes as `VICTORY_OUTPUT` | Fullscreen size, if not the screen's |
| `VICTORY_PILLARBOX` | unset | 0, 1 | With `VICTORY_FULLSCREEN=1`, black bars on non-16:9 screens. Uses a little more VRAM |
| `VICTORY_FRAME_INTERVAL_MS` | unset | 0, 16.667, 20, 33.333, 50, 100 | Frame interval in ms: 16.667 is 60 fps, 33.333 is 30 fps, 0 is no wait. Unset follows the title |

### Upscaling and frame generation

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_FSR_4K` | unset | quality, balanced, performance | FSR 4 (or FSR 3.1 fallback on RDNA 2/3) to the output size. **Requires `CONSOLE=series-x` and `./setup.sh fsr4`** |
| `VICTORY_FSR_HOST` | unset | 0, 1 | FSR 4 for the title's own upscaling at its own sizes, any profile (`CONSOLE=series-s`: 720p to 1080p). **Requires `./setup.sh fsr4`** |
| `VICTORY_FSR_AUTO_EXPOSURE` | unset | 0 | `0`: the host upscaler without its own exposure, which the title asks for. With FSR 4's INT8 build (RDNA 3) the shade otherwise comes out at about half its brightness. Only the title's own temporal upscaling (`VICTORY_FSR_4K`, `VICTORY_FSR_HOST`), not frame generation. Other values are ignored with a warning |
| `VICTORY_FSR_PRE_EXPOSURE` | unset | a number above 0 | The pre-exposure each upscaling tells the host in place of the title's 1; the picture keeps its level. With FSR 4 INT8, `0.25` and `VICTORY_FSR_AUTO_EXPOSURE=0` give the shade as without FSR (measured without frame generation; with it, some runs still come out dark). Only the title's own temporal upscaling. `0`, negative or non-numbers are ignored with a warning and the title's value is kept |
| `VICTORY_FIDELITYFX_FRAMEGEN` | unset | 0, 1, 4 | AMD frame generation (FSR 3.1) over FSR 4. An interface presented on its own plane stays sharp; otherwise it is interpolated with the scene. `4`: experimental ML frame generation (FSR FG 4.x from the driver), always direct, never the proxy; when the driver's generator is missing or refuses, it falls back to the built-in FSR 3.1 generator on the direct path (as `1` with `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1`, HUD `FG:DIRECT`); with ML, frames without a matching camera are shown real only (HUD `FG:ML-NOCAM`). **Requires RDNA 4, a Windows 11 prefix (run `./setup.sh win11` once) and an amdxc64.dll shim with MLFG support from GE-Proton 11, Proton-EM 10.0-33+ or proton-cachyos (`./setup.sh fsr4` picks it)** |
| `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT` | unset | 0, 1 | With `VICTORY_FIDELITYFX_FRAMEGEN=1`: no AMD proxy swap chain; frames are generated and presented on VIctory's own queue. The real frame is shown about half a frame after the generated one |
| `VICTORY_UI_PLANE` | unset | 3840x2160 | Separate 4K HUD plane, including with host FSR |
| `VICTORY_PRESENT_TIMING` | unset | 0, 1 | Logs Present time, successful render presents, generated frames and display timestamps where available |
| `VICTORY_LATE_FENCE` | unset | 0, 1 | Submits behind in-flight cross-queue fences instead of draining on the CPU. Helps some 1% lows (empirical) |
| `VICTORY_BAKE_SOURCES_ONLY` | unset | 0, 1 | Prepare a decoration bake's named textures and skip the broad pre-bake queue pass only for a complete recognized binding layout with successful preparation. Experimental. Missing inputs or failed preparation retain the broad pass |

### Offline user

Set `VICTORY_GAMERTAG` in `run.conf` to change the local display name returned by the user API. The value accepts 1–15 printable ASCII bytes (quote it if it contains spaces); unset, empty or invalid values use `Player`. This does not change the local user ID or an Xbox account. Restart the game after changing it.

### Input and audio

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_KBM_PC` | unset | 0, 1 | PC-style keyboard and mouse (see [Controls](CONTROLS.md)) |
| `VICTORY_DUALSENSE` | unset | 0, 1 | DualSense on USB: light bar, adaptive triggers and haptics |
| `VICTORY_DUALSHOCK` | unset | 0, 1 | DualShock 4 on USB or Bluetooth: light bar colours only |
| `VICTORY_RUMBLE_GAIN` | `2` | 0.5 to 8 | Controller motor strength |
| `VICTORY_DUALSENSE_RUMBLE` | unset | 0, 1 | `0`: leaves the motors of either Sony controller alone. The name is historical; it applies to both |
| `VICTORY_HAPTICS_GAIN_DB` | `8` | 0, 4, 8, 12, 14 | DualSense haptics gain in dB |
| `MUTE` | unset | 0, 1 | `1`: no sound |

### Ray tracing, memory and paging

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_BVH_BUILDER` | `1` | 0, 1 | Ray tracing; `0` turns it off |
| `VICTORY_BVH_HARDWARE` | unset | 0, 1 | Ray tracing with the card's own node test; `0` runs without it |
| `VICTORY_BVH_LOOKAHEAD` | `0` | 0, 1 | After serving shader faults, try to show up to four adjacent 4 MiB cells in existing in-place mirrors. Compare page faults, frame times and rendering against `0` |
| `VICTORY_UNIFORM_GUEST_LOADS` | `0` | 0, 1 | Opt in to uniform descriptor selection for scalar guest loads with a proven dispatch-uniform address |
| `VICTORY_AMBIENT_ALPHA` | `1` | 0, 0.5, 1, 2, 4 | Holds the light volume of indoor dust and particles to this multiple of the surrounding light. `0`: the title's own |
| `VICTORY_PAGES` | unset | 0, 1 | `0`: no title-memory paging; memory stays where it starts (RAM or card) |
| `VICTORY_PAGE_PASS_MS` | `400` | 200, 400, 800 | Paging interval in ms |
| `VICTORY_PAGE_MOVE_MB` | `32` | 16, 32, 64, 128 | Paging pass budget in MiB |
| `VICTORY_PAGE_ADAPTIVE` | unset | 0, 1 | Adjusts the paging budget using migration time and present intervals |
| `VICTORY_CLUSTER_GUEST_LOADS` | `0` | 0, 1 | Opt in to grouping up to eight consecutive global loads with a shared, available guard and a proven common directory page |
| `VICTORY_POOL_MOVE` | unset | 0, 1 | Drains occupied texture blocks under VRAM pressure |
| `VICTORY_HEAP_SPAN_INDEX` | `0` | 0, 1 | Maintain buffer-copy bounds as descriptor slots change. Compare against the default full fold on the same streaming route |
| `VICTORY_CARD_PULL` | unset | 0, 1 | How title memory on the card is read (details below) |
| `VICTORY_CARD_PULL_BATCH` | `1` | 0, 1 | Groups GPU readback of title memory up to 16 MiB when one mirror covers the whole group. `0` uses the original 4 MiB copy size |
| `VICTORY_PAGES_SEEN` | unset | 0, 1 | Also moves pages that were shown but never read hot to the GPU. Off by default because they filled VRAM at 8 MB/s (empirical) |
| `VICTORY_GPU_GUARD` | unset | 0, 1 | Stop a play run before the card driver's GTT limit on 16 GB APUs, instead of letting the kernel freeze the desktop when it is reached. Off by default; `VICTORY_STEAMDECK=1` is its Steam Deck name |
| `VICTORY_GPU_GUARD_PERCENT` | `85` | 80, 85, 90 | GTT percentage at which `VICTORY_GPU_GUARD` stops the run |
| `VICTORY_RAM_GUARD_STALL` | `40` | 0, 20, 30, 40, 50 | With the guard on: RAM-pressure `full` percentage over 10 s that stops the run; 0 turns this off |
| `KEEP_FREE` | `8192` | 2048, 4096, 8192, 12288 | MiB of RAM left to the system. 2048 by default on hosts with 18 GiB or less |
| `VICTORY_TILE_HEAP_MB` | unset | 3977, 4500, 5000, 5500 | Series X streaming heap in MiB (the title's own is 6236). 3977 is Series S's size: much less pinned RAM, for PCs with 16 GB. Series X may stream more and count on the larger heap, so it can show late or blurry textures or other issues. See [16 GB of RAM](../README.md#16-gb-of-ram) |
| `VICTORY_STALE_SAME_START` | unset | keep | Test switch (distant objects that render black). A placed texture view written at the very start of another texture view's memory with another length no longer makes the older view's slots stale (null, out of the upload queue): both stay shown and queued. A view at another start within 4 KiB still does. Off by default. The every-5-s queue line splits the stale count by kind, and a `lod-black:` line counts slots the title wrote that are shown null, by reason |
| `VICTORY_STALE_ON_CHANGE` | unset | 1 | Test switch (distant objects that render black). A placed texture view written at the start of an older one with another length, or at another start within 4 KiB, no longer makes the older view's made slots null at once: they keep showing their host copy, out of the upload queue, until a look finds the first 4 KiB of their texture changed since its upload (written, or reused by another texture) or less of it mapped; then they are made null as before. A slot not made yet is made null at once, as before. Subsumes `VICTORY_STALE_SAME_START=keep`. Off by default. Counted in the every-5-s queue line |
| `VICTORY_UPLOAD_WAIT_PENDING` | unset | 1 | Test switch. A texture picked by index whose memory has pages still pending (never touched by the processor) and reads all zero is not uploaded over a host copy filled from an earlier upload: the slot shows that copy and the texture is looked at again within 4 frames. Without such a copy it is uploaded blank as before, and looked at again in the next frame (32 times) instead of after 8 to 64 frames. Off by default. Counted in the `lod-black:` line |

`VICTORY_CARD_PULL`:

- `0`: the CPU reads GPU memory.
- `1`: the GPU copies it.
- Unset: copies are used only where the CPU reads under 1000 MB/s. The runtime
  also disables copies after 64 MiB if they run below 1.25x CPU speed.
- The log line `unified memory: the CPU reads` reports the CPU speed.

### Detail and scene

These are all optional. Where the default is unset, the title's own setting is
kept.

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_LOD_SCALE` | `1.0` | 0.05 to 1.0 | Model detail distance. Lower: fewer draws, more pop-in. Empirical examples: 1.0 is 1,000 m, 0.1 is 145 m |
| `VICTORY_SMALL_CULL` | `1.0` | 0.25 to 128 (menu: 1.0 to 16.0) | Small-object cull threshold. Higher removes small objects sooner |
| `VICTORY_VEHICLE_LOD_BIAS` | `0.0` | -2 to 4 (menu: -1.0 to 4.0) | Higher simplifies distant vehicles sooner |
| `VICTORY_LOW_SHADOWS` | unset | 512, 768, 1024, 1280, 1536, 2048 | Shadow map resolution |
| `VICTORY_SHADOW_CASCADES` | unset | 1, 2, 3 | Active shadow cascades |
| `VICTORY_SHADOW_DIST` | unset | low | Shorter extended and four-cascade shadow distances |
| `VICTORY_GRASS_SHADOWS` | unset | 0 | Grass shadows off |
| `VICTORY_SHADOW_EXTRAS` | unset | 0 | Alpha-tinted and particle shadows off |
| `VICTORY_LOW_VOLUMETRIC` | unset | 1 | Forces the 128px, 7-mip volumetric/reflection map |
| `VICTORY_VOLUMETRIC_QUALITY` | unset | 0 to 3 | Volumetric raymarch and lighting quality |
| `VICTORY_TREE_QUALITY` | unset | 0 to 3 | Tree LOD quality |
| `VICTORY_TREE_TESS` | unset | 0 | Tree tessellation off |
| `VICTORY_FOLIAGE_TIER` | unset | 0 | Low foliage distance tier |
| `VICTORY_TESS_LOW` | unset | 1 | Low tessellation and deep-surface quality |
| `VICTORY_ITER_TIER` | unset | 0 | Low subsystem iteration count tier |
| `VICTORY_WORLD_DIST_SCALE` | unset | 0.05 to 1.0 | Scales the squared world LOD0/LOD1/LOD2 distances |

### Startup and cache

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_SKIP_BINK` | unset | 1, all | `1`: skips one-time movies. `all`: also skips looping menu backgrounds, which stay dark |
| `VICTORY_SKIP_INTRO` | unset | 0, 1 | Skips only the intro movie |
| `VICTORY_WARM` | unset | 0, 1 | `0`: no pipeline preparation before start |
| `VICTORY_WARM_JOBS` | unset | 1 to 64 | Pipeline preparation processes. Unset: half the logical processors, at least 1 and at most 16, limited by memory |
| `VICTORY_WARM_SYNC` | unset | 0, 1 | `1`: syncs each prepared pipeline file to disk (slower) |

A preparation worker can use two CPU threads. Too many processes can stall
preparation on some systems; if workers stop making progress, lower
`VICTORY_WARM_JOBS` (for example, to 10). An explicit value overrides the CPU
and memory limits of the default. For standalone `victory warm`, `--jobs`
takes precedence over `VICTORY_WARM_JOBS`.

### Textures and glass

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_PLACED_COPIED` | unset | 0, 1 | Shares GPU-written mips with compatible placed views, including views made after a copy |
| `VICTORY_KEEP_GPU_WRITTEN` | unset | 0, 1 | Keeps GPU-written mips through deferred uploads. `VICTORY_PLACED_COPIED=1` enables it unless this is set to `0` |
| `VICTORY_GLASS_DITHER_OFF` | unset | 0, 1 | Stops blinking stripes on house window glass |
| `VICTORY_GLASS_DIRT_OPACITY` | unset | 0.2 to 0.6 | Removes grey vertical drips on house window glass; 0.4 keeps average brightness |
| `VICTORY_QUAD_GUARD` | unset | 1, 2 | Gives 0 for a pixel quad read from a neighbour that did not run the block, against noise; 2 also covers pixel swizzle quad reads |
| `VICTORY_KILL_CONTINUE` | unset | 0, 1 | Keeps killed pixels in their quad, for blinking frosted-glass lines |

### Experimental speed switches

Listed in the menu under Performance.

| Setting | Effect |
|---|---|
| `VICTORY_RECORD_PLACES=1` | Shaders find a texture's view at the places its record in the title's heap carries instead of hashing its key every wave (`2`: typed buffers too). Off by default; changes the translations, so shaders are prepared again once (`./run.sh shaders` and a warm) |
| `VICTORY_RECORD_RANGES=1` | Shaders read a buffer they read as raw bytes (constant buffers among them) by its record in the title's heap alone: a constant buffer by the address and size its record names, any other buffer by the range the host writes into its record, instead of looking it up in the host's table (one load less in the chain before the data, some 15 scalar instructions less per buffer). Typed buffers then hash their places at any `VICTORY_RECORD_PLACES` level. Off by default; changes the translations, so shaders are prepared again once |
| `VICTORY_PARTS_ONE_CALL=1` | A submission's joined parts go to the queue in one `ExecuteCommandLists` call, with a global barrier between each two parts, instead of one call each (fewer kernel submissions a frame). Needs enhanced barriers. Off by default; the per-second "calls to the queue per frame by submissions sent ahead" line counts them |
| `VICTORY_KEEP_HOST_BUFFERS=1` | Host lists' and preludes' command allocators are kept instead of made anew every 60 s, and idle host lists are not let go for age, while the card's memory is within its budget: the driver's command memory (command and upload blocks, in the card's memory) stays at the largest a list recorded instead of being freed and grown back block by block, each free an unmap whose page-table update waits for all queued work. Off by default; the per-second "host command allocators a second" line counts what is made and let go |

### Runtime-only settings

These are not in `run.conf.default`, apart from `VICTORY_MENU=0`, which is
mentioned in its header. Diagnostics settings are listed under
[Diagnostics](DIAGNOSTICS.md).

| Setting | Effect |
|---|---|
| `VICTORY_MENU=0` | Disables the settings menu |
| `VICTORY_MOUSE_SENS` | Scales mouse look |
| `VICTORY_MOUSE_INVERT_Y=1` | Inverts mouse Y |
| `VICTORY_HAPTICS_LOG=1` | Logs haptic levels |
| `VICTORY_BENCH_MINUTES` | Benchmark length: 1 to 240, default 5 |
| `LSFGVK_PROFILE=<profile>` | [lsfg-vk](https://lsfg-vk.dev) 2.x frame generation with that profile from its `conf.toml`. Off by default |
| `LSFG_PROCESS=<entry>` | The equivalent for lsfg-vk 1.0 |
| `VERBOSE=1` | Turns Wine, vkd3d-proton and DXVK log lines back on |
