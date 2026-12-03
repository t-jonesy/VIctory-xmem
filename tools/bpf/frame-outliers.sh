#!/usr/bin/env bash
# Trace the running game's frames with tools/bpf/frame-outliers.bt: a CSV line
# per frame plus a detailed block for each slow frame, and the game's VRAM/GTT
# placement from DRM fdinfo once per second.  Start it once the game is in
# play (it attaches to the running process); stop with Ctrl-C, or it stops by
# itself when the game exits or after --seconds.  See tools/bpf/README.md.
#
#   tools/bpf/frame-outliers.sh [--pid PID] [--factor 1.6] [--abs-ms 45]
#       [--no-stacks] [--seconds N] [--out DIR] [--mode auto|typed|text]
#       [--no-va] [--pingpong-frames 30] [--big-evict-mb 256] [--no-fdinfo]
#       [--print-script]
#
#   --pid       game process (default: the "main" process that has a
#               victory-submit thread, else the one with the most threads)
#   --factor    slow if the frame interval > factor x rolling median (1.6)
#   --abs-ms    ... or > this many ms (45)
#   --no-stacks don't keep a kernel stack at each key-thread switch-out (the
#               slow-frame block then shows no stack for the longest sleep)
#   --seconds   stop after N seconds
#   --out       output directory (default local/scratch/bpf/<timestamp> of the
#               main checkout)
#   --mode      GPU job probes: typed = fentry/raw tracepoints with BTF types
#               (exact ring, submit time, credits, dependency state, BO owner);
#               text = format tracepoints (older/LTO kernels); auto (default)
#               = typed if it loads, else text
#   --no-va     leave out the VA2 / explicit-sync tracepoints even if the
#               kernel has them (amdgpu_gem_va2, _va_legacy, _vm_unmap_sync)
#   --pingpong-frames  a BO moved out of VRAM and back within this many
#               frames counts as a ping-pong (30)
#   --big-evict-mb     flag frames whose evictions exceed this (256)
#   --no-fdinfo don't sample the game's fdinfo (fdinfo.csv)
#   --print-script     print the bpftrace script that would run (after the
#               same feature checks) and exit; for running bpftrace by hand
#
# Writes frames.csv (all frames), slow.txt (slow-frame blocks, also shown
# live), fdinfo.csv (per second), summary.txt (frame-outliers-summary.py),
# frame-outliers.bt (the script that ran), bpftrace.log and meta.txt.  Needs
# bpftrace (pacman -S bpftrace) and sudo -n.  With stacks on,
# kernel.kptr_restrict is lowered to 1 for the run (kernel symbols) and put
# back afterwards.  Testing without the game: FO_FRAME_FUNC=LIB:FUNC makes that
# function (in the traced process) the frame boundary instead of the present,
# e.g. FO_FRAME_FUNC=/usr/lib/libkwin.so.6:_ZN4KWin10Compositor9compositeEPNS_10RenderLoopE
#   --pid $(pgrep -x kwin_wayland)   (kwin as a stand-in GPU client).
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pid= factor=1.6 abs_ms=45 stacks=1 seconds= out= mode=auto va=auto pp=30 bigmb=256 fdinfo=1 print=0
while [ $# -gt 0 ]; do
    case $1 in
        --pid) pid=$2; shift ;;
        --factor) factor=$2; shift ;;
        --abs-ms) abs_ms=$2; shift ;;
        --no-stacks) stacks=0 ;;
        --seconds) seconds=$2; shift ;;
        --out) out=$2; shift ;;
        --mode) mode=$2; shift ;;
        --no-va) va=off ;;
        --pingpong-frames) pp=$2; shift ;;
        --big-evict-mb) bigmb=$2; shift ;;
        --no-fdinfo) fdinfo=0 ;;
        --print-script) print=1 ;;
        -h|--help) sed -n '2,43p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done
case $mode in auto|typed|text) ;; *) echo "--mode must be auto, typed or text" >&2; exit 2 ;; esac

command -v bpftrace >/dev/null || { echo "bpftrace not installed (sudo pacman -S bpftrace)" >&2; exit 1; }
sudo -n true 2>/dev/null || { echo "needs passwordless sudo (sudo -n)" >&2; exit 1; }

if [ -z "$pid" ]; then
    best= best_n=0
    for p in $(pgrep -x main); do
        n=$(ls /proc/$p/task 2>/dev/null | wc -l)
        if grep -qx 'victory-submit' /proc/$p/task/*/comm 2>/dev/null; then n=$((n + 100000)); fi
        if [ "$n" -gt "$best_n" ]; then best=$p best_n=$n; fi
    done
    pid=$best
fi
if [ "$print" = 1 ] && [ -z "$pid" ]; then pid=0; fi
if [ "$pid" != 0 ]; then
    [ -n "$pid" ] && [ -d /proc/$pid ] || { echo "game process not found (pgrep -x main); pass --pid" >&2; exit 1; }
    [ -n "${FO_FRAME_FUNC:-}" ] || grep -qx 'victory-submit' /proc/$pid/task/*/comm 2>/dev/null ||
        echo "note: pid $pid has no victory-submit thread yet (still loading?)" >&2
fi

# The uprobes go on the libvulkan_radeon.so the game has mapped (run.conf or a
# bench may point VK_DRIVER_FILES at another Mesa build).
deflib=/games/VIctory-xmem/deps/mesa-inst/lib/libvulkan_radeon.so
lib= radv=1
[ "$pid" != 0 ] && lib=$( (cat /proc/$pid/maps 2>/dev/null || sudo -n cat /proc/$pid/maps) |
    awk '$6 ~ /libvulkan_radeon[^/]*\.so$/ { print $6; exit }')
if [ -n "${FO_FRAME_FUNC:-}" ]; then
    # test mode: the RADV submit probes only if that process maps our Mesa
    if [ -z "$lib" ] || ! nm "$lib" 2>/dev/null | grep -q ' radv_queue_submit$'; then radv=0 lib=$deflib; fi
elif [ "$pid" = 0 ]; then
    lib=$deflib
else
    [ -n "$lib" ] || { echo "pid $pid has no libvulkan_radeon.so mapped" >&2; exit 1; }
    nm "$lib" 2>/dev/null | grep -q ' wsi_common_queue_present$' ||
        { echo "$lib has no wsi_common_queue_present symbol (stripped?)" >&2; exit 1; }
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/frame-outliers.XXXXXX") || exit 1
trap 'rm -rf "$work"' EXIT

# Script for a set of enabled sections (TYPED or TEXT, VA, RADV).
gen() {
    awk -v en=" $1 " '
        /^\/\/#if [A-Z]+[ \t]*$/ { depth = 1; keep = index(en, " " $2 " ") > 0; next }
        /^\/\/#endif/ { depth = 0; keep = 1; next }
        depth && !keep { next }
        { print }' "$here/frame-outliers.bt" |
    sed "s#$deflib#$lib#g" |
    if [ -n "${FO_FRAME_FUNC:-}" ]; then sed "s#$lib:wsi_common_queue_present#$FO_FRAME_FUNC#"; else cat; fi
}

# Feature checks: which probes this kernel has (functions can be inlined or
# missing on LTO builds; the VA tracepoints exist only on the VA2 test kernel).
# One listing per probe type (each bpftrace -l loads the BTF), pinned off the game's CCD.
bl() { sudo -n taskset -c 8-15,24-30 bpftrace -l "$1" 2>/dev/null; }
have=$( { bl 'fentry:gpu_sched:drm_sched_*'; bl 'fentry:amdgpu:amdgpu_*'; bl 'rawtracepoint:gpu_sched:*'; } )
listed() { grep -qxF "$1" <<< "$have"; }
typed_ok=1 why_typed=
for p in fentry:gpu_sched:drm_sched_entity_push_job fentry:gpu_sched:drm_sched_fence_finished \
         fentry:amdgpu:amdgpu_job_run fentry:amdgpu:amdgpu_bo_move_notify rawtracepoint:gpu_sched:drm_sched_job_add_dep; do
    listed "$p" || { typed_ok=0 why_typed="$why_typed ${p} missing;"; }
done
va_ok=0
if [ "$va" != off ]; then
    va_ok=1
    for e in amdgpu_gem_va2 amdgpu_gem_va_legacy amdgpu_vm_unmap_sync; do
        sudo -n test -d /sys/kernel/tracing/events/amdgpu/$e || va_ok=0
    done
    listed fentry:amdgpu:amdgpu_vm_clear_freed || va_ok=0
fi
cands=()
if [ "$mode" != text ] && [ "$typed_ok" = 1 ]; then
    [ "$va_ok" = 1 ] && cands+=("TYPED VA")
    cands+=("TYPED")
fi
if [ "$mode" != typed ]; then
    [ "$va_ok" = 1 ] && cands+=("TEXT VA")
    cands+=("TEXT")
fi
[ ${#cands[@]} -gt 0 ] || { echo "typed probes unavailable:$why_typed" >&2; exit 1; }

# The first candidate that compiles and passes the verifier (dry run) wins.
factor_pct=$(awk -v f="$factor" 'BEGIN { printf "%d", f * 100 }')
abs_us=$(awk -v m="$abs_ms" 'BEGIN { printf "%d", m * 1000 }')
sel= feat=0 tried=
for c in "${cands[@]}"; do
    secs=$c
    [ "$radv" = 1 ] && secs="$secs RADV"
    gen "$secs" > "$work/fo.bt"
    f=0
    case " $c " in *" TYPED "*) f=$((f | 1)) ;; esac
    case " $c " in *" VA "*) f=$((f | 2)) ;; esac
    if sudo -n taskset -c 8-15,24-30 bpftrace --no-warnings --dry-run "$work/fo.bt" \
            "${pid:-0}" "$factor_pct" "$abs_us" "$stacks" "$pp" "$bigmb" "$f" > "$work/dry.log" 2>&1; then
        sel=$secs feat=$f
        break
    fi
    tried="$tried [$c: $(grep -m1 ERROR "$work/dry.log" | cut -c1-200)]"
    echo "note: sections '$c' don't load on this kernel, trying the next:$(grep -m1 ERROR "$work/dry.log" | cut -c1-160)" >&2
done
[ -n "$sel" ] || { echo "no variant of the script loads:$tried" >&2; exit 1; }
[ -n "$why_typed" ] && [ "$mode" != text ] && echo "note: typed probes not available:$why_typed using text tracepoints" >&2

if [ "$print" = 1 ]; then
    echo "// sections: $sel   args: GAME_TGID $factor_pct $abs_us $stacks $pp $bigmb $feat"
    cat "$work/fo.bt"
    exit 0
fi

if [ -z "$out" ]; then
    main=$(dirname "$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)")
    out=$main/local/scratch/bpf/$(date +%Y%m%d-%H%M%S)
fi
mkdir -p "$out" || exit 1
script=$out/frame-outliers.bt
cp "$work/fo.bt" "$script"
{
    echo "date $(date -Is)"
    echo "pid $pid ($( (tr '\0' ' ' < /proc/$pid/cmdline || sudo -n cat /proc/$pid/cmdline | tr '\0' ' ') 2>/dev/null | cut -c1-200))"
    echo "lib $lib${FO_FRAME_FUNC:+ (frame boundary $FO_FRAME_FUNC)}"
    echo "factor $factor abs_ms $abs_ms stacks $stacks seconds ${seconds:-} pingpong_frames $pp big_evict_mb $bigmb"
    echo "sections $sel (feat $feat; mode $mode${why_typed:+; typed unavailable:$why_typed}${tried:+; failed:$tried})"
    echo "kernel $(uname -r) bpftrace $(bpftrace --version)"
    echo "threads: $( (sort /proc/$pid/task/*/comm 2>/dev/null) | uniq -c | awk '{ printf "%s%s x%d", sep, $2, $1; sep=", " }')"
} > "$out/meta.txt"

old_kptr=
if [ "$stacks" = 1 ]; then
    old_kptr=$(cat /proc/sys/kernel/kptr_restrict)
    [ "$old_kptr" -gt 1 ] && sudo -n sysctl -q kernel.kptr_restrict=1 || old_kptr=
fi
bt_pid= fd_pid=
cleanup() {
    [ -n "$bt_pid" ] && sudo -n kill -INT "$bt_pid" 2>/dev/null
    [ -n "$fd_pid" ] && kill -TERM "$fd_pid" 2>/dev/null && wait "$fd_pid" 2>/dev/null
    [ -n "$old_kptr" ] && sudo -n sysctl -q kernel.kptr_restrict="$old_kptr"
    old_kptr= fd_pid=
    rm -rf "$work"
}
trap cleanup EXIT
stop=
trap 'stop=1' INT TERM

echo "tracing pid $pid ($sel) -> $out (Ctrl-C to stop)" >&2
# bpftrace's own threads stay off the game's CCD and off CPU 31.
sudo -n taskset -c 8-15,24-30 bpftrace --no-warnings "$script" "$pid" "$factor_pct" "$abs_us" "$stacks" "$pp" "$bigmb" "$feat" \
    2> "$out/bpftrace.log" |
    (trap '' INT; exec awk -v csv="$out/frames.csv" -v slow="$out/slow.txt" '
        /^F,/ { print substr($0, 3) > csv; fflush(csv); next }
        # BPF/scheduler plumbing at the top of switch-out stacks
        /^ +(bpf_prog_[0-9a-f]+_|bpf_trace_run|__traceiter_sched_switch|__schedule\+|schedule\+)/ { next }
        { print > slow; fflush(slow); print; fflush() }') &
pipe_pid=$!
if [ "$fdinfo" = 1 ]; then
    # same user as the game normally; root only if its fds aren't readable (test targets like kwin)
    fdsudo=
    ls /proc/$pid/fd >/dev/null 2>&1 || fdsudo="sudo -n"
    (trap '' INT; exec $fdsudo taskset -c 8-15,24-30 nice -n 5 python3 -I "$here/frame-outliers-fdinfo.py" "$pid" "$out/fdinfo.csv") &
    fd_pid=$!
fi
sleep 1
bt_pid=$(pgrep -n -f "bpftrace --no-warnings $script" | head -1)
start=$SECONDS
while [ -z "$stop" ] && kill -0 "$pipe_pid" 2>/dev/null; do
    if [ ! -d /proc/$pid ]; then echo "game exited" >&2; break; fi
    if [ -n "$seconds" ] && [ $((SECONDS - start)) -ge "$seconds" ]; then break; fi
    sleep 1
done
[ -n "$bt_pid" ] && sudo -n kill -INT "$bt_pid" 2>/dev/null
bt_pid=
wait "$pipe_pid" 2>/dev/null
if [ -n "$fd_pid" ]; then
    if [ -n "${fdsudo:-}" ]; then sudo -n pkill -TERM -f "frame-outliers-fdinfo.py $pid $out/fdinfo.csv"; else kill -TERM "$fd_pid" 2>/dev/null; fi
    wait "$fd_pid" 2>/dev/null
    fd_pid=
fi
cleanup
if [ -s "$out/frames.csv" ]; then
    python3 -I "$here/frame-outliers-summary.py" "$out/frames.csv" | tee "$out/summary.txt"
fi
echo "output: $out" >&2
