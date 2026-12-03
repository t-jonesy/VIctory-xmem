#!/bin/bash
# Builds keep_test and va2_test into $1 (default: this directory).
#
# keep_test: command pools whose command buffers grow past one IB are made, run and destroyed 40
# times; with VICTORY_DRV_KEEP_BOS=1 the driver hands their IB BOs out again instead of unmapping and
# mapping them. Run it with VK_DRIVER_FILES pointing at the Mesa built from patches/, and count the
# GEM_VA ioctls:
#   strace -f -e trace=ioctl -o st.txt ./keep_test spin.spv; grep -c '0x64, 0x48,' st.txt   # GEM_VA
# keep_test spin.spv --pipelined [rounds [iters]]: a pool and a 1 MiB buffer per round, freed two rounds later
# while the next rounds still run (deferred VA2 frees that must wait for the card; VICTORY_DRV_VA2_REAPER).
#
# va2_test: no Vulkan; checks the proposed AMDGPU_GEM_VA2 ioctl on the running kernel (map, replace,
# clear, unmap, rollback, PRT, a 256-op call, and whether unmaps wait for a busy GFX job). Needs a
# kernel with the VA2 series (KMS 3.67): ./va2_test [--busy N] [--prt] [--destructive]
set -euo pipefail
src=$(dirname "$(readlink -f "$0")")
out=${1:-$src}
glslangValidator --target-env vulkan1.3 -o "$out/spin.spv" "$src/spin.comp" >/dev/null
gcc -O2 -o "$out/keep_test" "$src/keep_test.c" $(pkg-config --cflags --libs vulkan)
gcc -O2 -o "$out/va2_test" "$src/va2_test.c" $(pkg-config --cflags --libs libdrm_amdgpu libdrm)
