#!/usr/bin/env bash
# Trace the running game's frames with tools/bpf/frame-outliers.bt: a CSV line
# per frame plus a detailed block for each slow frame.  Start it once the game
# is in play (it attaches to the running process); stop with Ctrl-C, or it
# stops by itself when the game exits or after --seconds.
#
#   tools/bpf/frame-outliers.sh [--pid PID] [--factor 1.6] [--abs-ms 45]
#                               [--no-stacks] [--seconds N] [--out DIR]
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
#
# Writes frames.csv (all frames), slow.txt (slow-frame blocks, also shown
# live), summary.txt (tools/bpf/frame-outliers-summary.py), bpftrace.log and
# meta.txt.  Needs bpftrace (pacman -S bpftrace) and sudo -n.  With stacks on,
# kernel.kptr_restrict is lowered to 1 for the run (kernel symbols) and put
# back afterwards.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pid= factor=1.6 abs_ms=45 stacks=1 seconds= out=
while [ $# -gt 0 ]; do
    case $1 in
        --pid) pid=$2; shift ;;
        --factor) factor=$2; shift ;;
        --abs-ms) abs_ms=$2; shift ;;
        --no-stacks) stacks=0 ;;
        --seconds) seconds=$2; shift ;;
        --out) out=$2; shift ;;
        -h|--help) sed -n '2,25p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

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
[ -n "$pid" ] && [ -d /proc/$pid ] || { echo "game process not found (pgrep -x main); pass --pid" >&2; exit 1; }
grep -qx 'victory-submit' /proc/$pid/task/*/comm 2>/dev/null ||
    echo "note: pid $pid has no victory-submit thread yet (still loading?)" >&2

# The uprobes go on the libvulkan_radeon.so the game has mapped (run.conf or a
# bench may point VK_DRIVER_FILES at another Mesa build).
lib=$(awk '$6 ~ /libvulkan_radeon[^/]*\.so$/ { print $6; exit }' /proc/$pid/maps)
[ -n "$lib" ] || { echo "pid $pid has no libvulkan_radeon.so mapped" >&2; exit 1; }
nm "$lib" 2>/dev/null | grep -q ' wsi_common_queue_present$' ||
    { echo "$lib has no wsi_common_queue_present symbol (stripped?)" >&2; exit 1; }

if [ -z "$out" ]; then
    main=$(dirname "$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)")
    out=$main/local/scratch/bpf/$(date +%Y%m%d-%H%M%S)
fi
mkdir -p "$out" || exit 1
script=$out/frame-outliers.bt
sed "s#/games/VIctory-xmem/deps/mesa-inst/lib/libvulkan_radeon.so#$lib#g" "$here/frame-outliers.bt" > "$script"
# Testing without a game: FO_FRAME_FUNC=/usr/lib/libc.so.6:usleep makes that
# function (in the traced process) the frame boundary instead of the present.
[ -n "${FO_FRAME_FUNC:-}" ] && sed -i "s#$lib:wsi_common_queue_present#$FO_FRAME_FUNC#" "$script"
factor_pct=$(awk -v f="$factor" 'BEGIN { printf "%d", f * 100 }')
abs_us=$(awk -v m="$abs_ms" 'BEGIN { printf "%d", m * 1000 }')
{
    echo "date $(date -Is)"
    echo "pid $pid ($(tr '\0' ' ' < /proc/$pid/cmdline | cut -c1-200))"
    echo "lib $lib"
    echo "factor $factor abs_ms $abs_ms stacks $stacks seconds ${seconds:-}"
    echo "kernel $(uname -r) bpftrace $(bpftrace --version)"
    echo "threads: $(sort /proc/$pid/task/*/comm 2>/dev/null | uniq -c | awk '{ printf "%s%s x%d", sep, $2, $1; sep=", " }')"
} > "$out/meta.txt"

old_kptr=
if [ "$stacks" = 1 ]; then
    old_kptr=$(cat /proc/sys/kernel/kptr_restrict)
    [ "$old_kptr" -gt 1 ] && sudo -n sysctl -q kernel.kptr_restrict=1 || old_kptr=
fi
bt_pid=
cleanup() {
    [ -n "$bt_pid" ] && sudo -n kill -INT "$bt_pid" 2>/dev/null
    [ -n "$old_kptr" ] && sudo -n sysctl -q kernel.kptr_restrict="$old_kptr"
    old_kptr=
}
trap cleanup EXIT
stop=
trap 'stop=1' INT TERM

echo "tracing pid $pid -> $out (Ctrl-C to stop)" >&2
# bpftrace's own threads stay off the game's CCD and off CPU 31.
sudo -n taskset -c 8-15,24-30 bpftrace --no-warnings "$script" "$pid" "$factor_pct" "$abs_us" "$stacks" \
    2> "$out/bpftrace.log" |
    (trap '' INT; exec awk -v csv="$out/frames.csv" -v slow="$out/slow.txt" '
        /^F,/ { print substr($0, 3) > csv; fflush(csv); next }
        # BPF/scheduler plumbing at the top of switch-out stacks
        /^ +(bpf_prog_[0-9a-f]+_|bpf_trace_run|__traceiter_sched_switch|__schedule\+|schedule\+)/ { next }
        { print > slow; fflush(slow); print; fflush() }') &
pipe_pid=$!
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
cleanup
if [ -s "$out/frames.csv" ]; then
    python3 -I "$here/frame-outliers-summary.py" "$out/frames.csv" | tee "$out/summary.txt"
fi
echo "output: $out" >&2
