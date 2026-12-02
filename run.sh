#!/bin/bash
source "$(dirname "$(readlink -f "$0")")/env.sh"
mode=$1; shift
case "$mode" in
  shaders|warm|play) ;;
  *) echo "usage: run.sh shaders|warm|play [VAR=value...]"; exit 1;;
esac
if [ ! -d "${GAME:-}" ] && [ ! -f "$root/run.conf" ] && [ -t 0 ]; then
  # First run: ask where the game dump is and keep the answer in run.conf.
  echo "No run.conf yet. Where is your game folder (the one with game_scarlett_master.exe)?"
  while read -r -e -p "Game folder: " answer; do
    answer=${answer/#\~/$HOME}
    answer=${answer%/}
    if [ -f "$answer/game_scarlett_master.exe" ]; then
      GAME=$(cd "$answer" && pwd)
      # Based on run.conf.default: its settings come commented out, so nothing
      # changes until a line is uncommented.
      {
        echo "GAME=$GAME"
        echo
        sed -E 's/^([A-Za-z0-9_]+=)/#\1/' "$root/run.conf.default" 2>/dev/null
      } > "$root/run.conf"
      echo "Saved to $root/run.conf"
      break
    fi
    echo "No game_scarlett_master.exe in '$answer'. Try again (Ctrl+C to quit)."
  done || exit 1
fi
if [ ! -d "${GAME:-}" ]; then echo "no game: write GAME=/path/to/your/dump in $root/run.conf"; exit 1; fi
if [ -z "${EXE:-}" ]; then
  if [ -f "$root/target/x86_64-pc-windows-msvc/release/victory.exe" ]; then
    exe="$root/target/x86_64-pc-windows-msvc/release/victory.exe"
  else
    exe="$root/target/x86_64-pc-windows-msvc/diag/victory.exe"
  fi
else
  exe="$EXE"
fi
if [ ! -f "$exe" ] || [ ! -f "$VK_DRIVER_FILES" ]; then echo "not built yet: run $root/setup.sh"; exit 1; fi
for dev in /sys/bus/pci/devices/*; do
  if [ "$(cat "$dev/vendor")" = 0x1002 ] && [[ $(cat "$dev/class") = 0x03* ]]; then
    echo on | sudo -n tee "$dev/power/control" >/dev/null 2>&1
  fi
done
for k in $(env | grep -o '^VICTORY_[A-Z0-9_]*'); do unset "$k"; done
export VICTORY_BVH_BUILDER=1 VICTORY_BVH_IN_PLACE=1
mkdir -p "$state/cache" "$state/data" "$state/run" "$state/mesa-cache" "$state/vkd3d-cache"
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47=n,b;winemenubuilder.exe=d'
export VICTORY_GAME_DIR=$(win "$GAME") VICTORY_CACHE_DIR=$(win "$state/cache") VICTORY_DATA_DIR=$(win "$state/data")
export VICTORY_DXC=$(win "$root/deps/dxc") VICTORY_DXIL=$(win "$root/deps/dxc/dxil.dll")
if [ -f "$root/deps/fsr4/amd_fidelityfx_upscaler_dx12.dll" ]; then
  export VICTORY_FIDELITYFX_DIR=$(win "$root/deps/fsr4") FSR4_UPGRADE=1
fi
# Quiet: Wine, vkd3d-proton and DXVK log lines are off unless VERBOSE=1.
if [ "${VERBOSE:-0}" != 1 ]; then
  export WINEDEBUG=-all VKD3D_DEBUG=none VKD3D_SHADER_DEBUG=none DXVK_LOG_LEVEL=none
fi
unset MLFG_UPGRADE FSR_FG_WATERMARK || true
export RADV_PERFTEST="${RADV_PERFTEST:+$RADV_PERFTEST,}nosam"
# Re-apply user overrides from run.conf (so VICTORY_* settings in run.conf stick),
# then apply explicit CLI VAR=value arguments on top.
if [ -f "$root/run.conf" ]; then
  set -a
  source "$root/run.conf"
  set +a
fi
export VICTORY_MENU_FILE=$(win "$root/local/menu.conf") VICTORY_MENU_DEFS=$(win "$root/run.conf.default")
if [ -f "$root/local/menu.conf" ]; then
  # The in-game menu's settings (VICTORY_MENU=1, F1): plain NAME=value lines
  # only, and only for settings run.conf.default lists.
  menu_names=" $(sed -n 's/^\([A-Za-z0-9_]*\)=.*/\1/p' "$root/run.conf.default" | tr '\n' ' ') "
  while IFS= read -r line; do
    [[ $line =~ ^[A-Za-z0-9_]+=[A-Za-z0-9._-]+$ ]] && [[ $menu_names == *" ${line%%=*} "* ]] && export "$line"
  done < "$root/local/menu.conf"
fi
for kv in "$@"; do case "$kv" in *=*) export "$kv";; esac; done
if [ "${MUTE:-0}" = 1 ]; then source "$root/tools/mute.sh"; mute; fi
# lsfg-vk (Lossless Scaling frame generation, a Vulkan layer) only when asked for, by naming the profile
# (lsfg-vk 2.x: LSFGVK_PROFILE=<profile name>) or the entry (lsfg-vk 1.0: LSFG_PROCESS=<exe name>) in the
# environment, run.conf or as an argument. victory.exe keeps it off in its pipeline workers (run.rs).
if [ -n "${LSFGVK_PROFILE:-}" ]; then unset DISABLE_LSFGVK; else export DISABLE_LSFGVK=1; fi
if [ -n "${LSFG_PROCESS:-}" ]; then unset DISABLE_LSFG; else export DISABLE_LSFG=1; fi
if [ "${VICTORY_NATIVE_COMPUTE:-}" = 1 ] && [ -z "${VICTORY_NATIVE_COMPUTE_ONLY:-}" ]; then
  export VICTORY_NATIVE_COMPUTE_ONLY=$(win "$root/config/native-compute.txt")
fi
avail=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
kept=$(sudo -n cat /sys/kernel/debug/ttm/page_pool 2>/dev/null | awk '/^total/{for(i=1;i<NF;i++) if($(i+1)=="of"){print int($i/256); exit}}')
avail=$((avail+${kept:-0}))
cap=$((avail-${KEEP_FREE:-8192}))
if (( cap < 2048 )); then
  if [ "$mode" != play ]; then echo "not enough free memory: $avail MiB available"; exit 1; fi
  cap=2048
fi
if [ ! -f /proc/self/fd/1 ]; then
  log=$state/run/$mode-$(date +%Y%m%d-%H%M%S).log
  ln -sfn "$log" "$state/run/last.log"
  exec > >(tee "$log") 2>&1
fi
echo "Runtime: ${PROTON_DIR:-$WINE_BIN} | Binary: $exe"
# Play in a world runs at 10 GiB and more of its own (besides the title's
# graphics memory, which is the driver's): under a cap below that it swaps,
# and frames take seconds (both sessions play-1201: an 8.2 GiB cap, reached,
# and all 2 GiB of swap used).
if [ "$mode" = play ] && (( cap < ${WANT_RAM:-12288} )); then
  echo "warning: the game may use $cap MiB of RAM ($avail MiB available, ${KEEP_FREE:-8192} kept free); below ${WANT_RAM:-12288} it swaps and stutters."
  echo "         Close what holds memory (largest now below), or set KEEP_FREE lower in run.conf."
  ps -eo rss=,comm= --sort=-rss | head -5 | awk '{printf "         %6d MiB  %s\n", $1/1024, $2}'
fi
cd "$root"
case "$mode" in
  shaders) args=(shaders "$(win "$GAME/shaders.rpf")");;
  warm) args=(warm --used);;
  play) args=(run "$(win "$GAME/game_scarlett_master.exe")" --execute --console "${CONSOLE:-series-x}");;
esac
rm -f "$root/local/restart"
systemd-run --user --scope --collect -q --unit "um-$mode-$$" -p "MemoryMax=${cap}M" -p MemorySwapMax=2G -- \
  unshare -rnm --propagation private "$root/tools/play-wine.sh" "$exe" "${args[@]}"
code=$?
if [ -f "$root/local/restart" ]; then
  # The in-game menu asked for a restart with the settings it saved.
  rm -f "$root/local/restart"
  echo "Restarting with the menu's settings..."
  # Let the old session give its memory back first: the RAM cap of the next
  # one is taken from what is available now. Wait for its unit to end, then
  # until available memory has stopped growing (at most 60 s).
  for _ in $(seq 30); do
    systemctl --user is-active -q "um-$mode-$$.scope" || break
    sleep 1
  done
  sync
  prev=0
  for _ in $(seq 60); do
    now=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
    (( prev > 0 && now - prev < 100 )) && break
    prev=$now
    sleep 1
  done
  sleep 3
  exec "$0" "$mode" "$@"
fi
exit $code
