#!/usr/bin/env python3
"""Sample a process's amdgpu memory placement from DRM fdinfo once per interval.

usage: python3 -I frame-outliers-fdinfo.py PID OUT.csv [--interval 1.0]

Writes one CSV row per sample until the process exits or on SIGINT/SIGTERM.
The process's DRM file descriptors are summed per DRM client (deduplicated by
drm-client-id: dup()ed fds share a client).  Columns (KiB unless noted):

  mono_ns         CLOCK_MONOTONIC, same clock as frames.csv mono_ns
  clients         DRM clients (distinct drm-client-id) of the process
  vram_kib        drm-memory-vram (resident in VRAM)
  gtt_kib         drm-memory-gtt (resident in GTT)
  cpu_kib         drm-memory-cpu
  evicted_kib     amd-evicted-vram: BOs that prefer VRAM but are not in it
  req_vram_kib    amd-requested-vram
  req_gtt_kib     amd-requested-gtt
  dev_vram_mib    device-wide VRAM in use (mem_info_vram_used, all processes)
  dev_gtt_mib     device-wide GTT in use (mem_info_gtt_used)
  dmem_mib        dmem.current (VRAM) of the process's nearest cgroup that
                  accounts dmem, -1 if none

Reading amdgpu fdinfo takes only the VM's stats spinlock (no reservation), so
sampling does not stall the process's submissions."""
import os
import signal
import sys
import time

KEYS = (('drm-memory-vram', 'vram_kib'), ('drm-memory-gtt', 'gtt_kib'), ('drm-memory-cpu', 'cpu_kib'),
        ('amd-evicted-vram', 'evicted_kib'), ('amd-requested-vram', 'req_vram_kib'),
        ('amd-requested-gtt', 'req_gtt_kib'))
COLS = ['mono_ns', 'clients'] + [c for _, c in KEYS] + ['dev_vram_mib', 'dev_gtt_mib', 'dmem_mib']


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return None


def parse_fdinfo(text):
    d = {}
    for line in text.splitlines():
        k, _, v = line.partition(':')
        v = v.split()
        if v:
            d[k.strip()] = v[0]
    return d


def dmem_file(pid):
    """dmem.current of the nearest cgroup (from the process's own up) that has one."""
    cg = read(f'/proc/{pid}/cgroup') or ''
    path = ''
    for line in cg.splitlines():
        if line.startswith('0::'):
            path = line[3:].strip()
    while True:
        f = '/sys/fs/cgroup' + path.rstrip('/') + '/dmem.current'
        if os.path.exists(f):
            return f
        if path in ('', '/'):
            return None
        path = os.path.dirname(path.rstrip('/'))


def main():
    args = sys.argv[1:]
    if len(args) < 2 or args[0] in ('-h', '--help'):
        print(__doc__)
        return
    pid, out = int(args[0]), args[1]
    interval = float(args[args.index('--interval') + 1]) if '--interval' in args else 1.0
    stop = []
    signal.signal(signal.SIGTERM, lambda *_: stop.append(1))
    signal.signal(signal.SIGINT, lambda *_: stop.append(1))
    fd_dir = f'/proc/{pid}/fd'
    dmem = dmem_file(pid)
    pdev = None
    with open(out, 'w') as f:
        f.write(f'# pid {pid} dmem {dmem or "none"}\n')
        f.write(','.join(COLS) + '\n')
        nxt = time.monotonic()
        while not stop and os.path.isdir(f'/proc/{pid}'):
            t = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
            seen = {}
            try:
                fds = os.listdir(fd_dir)
            except OSError:
                break
            for fd in fds:
                try:
                    if not os.readlink(f'{fd_dir}/{fd}').startswith('/dev/dri/'):
                        continue
                except OSError:
                    continue
                text = read(f'/proc/{pid}/fdinfo/{fd}')
                if not text:
                    continue
                d = parse_fdinfo(text)
                cid = d.get('drm-client-id')
                if cid is None or cid in seen or d.get('drm-driver') != 'amdgpu':
                    continue
                seen[cid] = d
                pdev = pdev or d.get('drm-pdev')
            row = {c: 0 for c in COLS}
            row['mono_ns'] = t
            row['clients'] = len(seen)
            for d in seen.values():
                for k, c in KEYS:
                    try:
                        row[c] += int(d.get(k, 0))
                    except ValueError:
                        pass
            row['dev_vram_mib'] = row['dev_gtt_mib'] = -1
            if pdev:
                for name, c in (('mem_info_vram_used', 'dev_vram_mib'), ('mem_info_gtt_used', 'dev_gtt_mib')):
                    v = read(f'/sys/bus/pci/devices/{pdev}/{name}')
                    if v:
                        row[c] = int(v) >> 20
            row['dmem_mib'] = -1
            if dmem:
                for line in (read(dmem) or '').splitlines():
                    p = line.split()
                    if len(p) == 2 and p[0].endswith('/vram') and (not pdev or pdev in p[0]):
                        row['dmem_mib'] = int(p[1]) >> 20
            f.write(','.join(str(row[c]) for c in COLS) + '\n')
            f.flush()
            nxt += interval
            delay = nxt - time.monotonic()
            if delay < 0:
                nxt = time.monotonic()
                delay = 0
            # sleep in short steps so a stop signal ends the loop promptly
            while delay > 0 and not stop:
                time.sleep(min(delay, 0.25))
                delay = nxt - time.monotonic()


if __name__ == '__main__':
    main()
