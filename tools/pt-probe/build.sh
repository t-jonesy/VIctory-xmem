#!/bin/bash
# Builds keep_test into $1 (default: this directory): command pools whose command
# buffers grow past one IB are made, run and destroyed 40 times; with
# VICTORY_DRV_KEEP_BOS=1 the driver hands their IB BOs out again instead of
# unmapping and mapping them. Run it with VK_DRIVER_FILES pointing at the Mesa
# built from patches/, and count the GEM_VA ioctls:
#   strace -f -e trace=ioctl -o st.txt ./keep_test spin.spv; grep -c '0x64, 0x48,' st.txt   # GEM_VA
set -euo pipefail
src=$(dirname "$(readlink -f "$0")")
out=${1:-$src}
glslangValidator --target-env vulkan1.3 -o "$out/spin.spv" "$src/spin.comp" >/dev/null
gcc -O2 -o "$out/keep_test" "$src/keep_test.c" $(pkg-config --cflags --libs vulkan)
