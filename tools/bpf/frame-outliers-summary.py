#!/usr/bin/env python3
"""Summarize a frames.csv from tools/bpf/frame-outliers.sh.

usage: python3 -I frame-outliers-summary.py frames.csv [--skip N] [--top N]
                                              [--fdinfo fdinfo.csv]

Reports frame-time percentiles and lows, lists the slow frames (flagged by the
tracer, or the slowest 1% if none were), and ranks the per-frame metrics by how
much they differ between the slow frames and the median frames (frames between
the 40th and 60th percentile of frame time).  Then, when the CSV has them
(tracer versions with the "feat" column), totals for VA ioctls / unmap sync,
PT-gated waits by unmap class and BO moves (evictions, restores, ping-pong,
big-eviction frames); and, if fdinfo.csv sits next to frames.csv (or is given
with --fdinfo), the game's VRAM/GTT placement over the run and at the slow
frames.  --skip drops the first N frames (loading, warm-up); the last frame is
always dropped.  Older CSVs (without the new columns) are summarized as before."""
import bisect
import csv
import math
import os
import statistics as st
import sys
from collections import Counter

# columns that are not per-frame activity
NOT_METRICS = {'frame', 't_ms', 'mono_ns', 'iv_us', 'med_us', 'slow', 'sub_cpu',
               'maxoff_comm', 'rqmax_comm', 'feat'}
STRINGS = {'maxoff_comm', 'rqmax_comm'}


def pct(sorted_vals, q):
    if not sorted_vals:
        return 0
    i = min(len(sorted_vals) - 1, max(0, int(math.ceil(q / 100 * len(sorted_vals))) - 1))
    return sorted_vals[i]


def low_fps(ivs_us, frac):
    worst = sorted(ivs_us, reverse=True)[:max(1, int(len(ivs_us) * frac))]
    return 1e6 / (sum(worst) / len(worst))


def tot(rows, k):
    return sum(r.get(k, 0) for r in rows)


def mx(rows, k):
    return max(r.get(k, 0) for r in rows)


def mib(kib):
    return kib / 1024


def va_and_moves(rows, slow, base, dur):
    """Sections for the columns added with the typed/VA/BO-move tracer."""
    have = rows[0].keys()
    if 'feat' not in have:
        return
    feat = rows[0]['feat']
    print(f'\ntracer features: {"typed probes" if feat & 1 else "text tracepoints"}'
          f'{", VA tracepoints" if feat & 2 else ""}')

    def per(rs, k):
        return tot(rs, k) / max(1, len(rs))

    if feat & 1:
        rg = tot(rows, 'r_gfx')
        print(f'gfx ring: game jobs found {tot(rows, "gq_ahead") / max(1, rg):.2f} jobs ahead on average at start; '
              f'credit-gated starts {tot(rows, "cred_gated")} ({per(slow, "cred_gated"):.1f}/slow frame vs '
              f'{per(base, "cred_gated"):.1f}/median frame); other deps already signaled {tot(rows, "dep_sig")}, '
              f'pending {tot(rows, "dep_pend")}; game jobs with errors {tot(rows, "job_err")}')

    if feat & 2:
        print(f'VA2 ioctls: {tot(rows, "va2_n")} ({tot(rows, "va2_n") / dur:.1f}/s), mappings map {tot(rows, "va2_map")}'
              f' unmap {tot(rows, "va2_unmap")} replace {tot(rows, "va2_replace")} clear {tot(rows, "va2_clear")}'
              f' prt {tot(rows, "va2_prt")}; explicit-unmap calls {tot(rows, "va2_expl")}; errors {tot(rows, "va2_err")};'
              f' {tot(rows, "va2_us") / 1000:.1f} ms total, max {mx(rows, "va2_max_us")} us')
        print(f'legacy GEM_VA: map {tot(rows, "val_map")} unmap {tot(rows, "val_unmap")} clear {tot(rows, "val_clear")}'
              f' replace {tot(rows, "val_replace")}; {tot(rows, "val_us") / 1000:.1f} ms total,'
              f' max {mx(rows, "val_max_us")} us')
        print(f'unmap sync: implicit {tot(rows, "us_imp_n")} ({tot(rows, "us_imp_pages")} pages, '
              f'{tot(rows, "us_imp_deps")} fences waited on), explicit {tot(rows, "us_exp_n")} '
              f'({tot(rows, "us_exp_pages")} pages), delayed {tot(rows, "us_delayed")}; '
              f'PT jobs implicit {tot(rows, "pt_imp")} explicit {tot(rows, "pt_exp")}')
        print('PT-gated starts (game gfx/compute job waited for a page-table job):')
        for lbl, rs in (('all frames', rows), ('slow frames', slow), ('median frames', base)):
            n, us = tot(rs, 'ptg_n'), tot(rs, 'ptg_us')
            ni, ui = tot(rs, 'ptg_imp_n'), tot(rs, 'ptg_imp_us')
            ne, ue = tot(rs, 'ptg_exp_n'), tot(rs, 'ptg_exp_us')
            f = max(1, len(rs))
            print(f'  {lbl:<14} per frame: all {n / f:.2f} ({us / f / 1000:.2f} ms) | implicit unmap {ni / f:.2f}'
                  f' ({ui / f / 1000:.2f} ms) | explicit unmap {ne / f:.2f} ({ue / f / 1000:.2f} ms)'
                  f' | other PT/TTM {(n - ni - ne) / f:.2f} ({(us - ui - ue) / f / 1000:.2f} ms)')

    if 'mv_ev_n' in have:
        print('BO moves (count, MiB):')
        print(f'  game BOs: evicted {tot(rows, "mv_ev_n")} ({mib(tot(rows, "mv_ev_kb")):.0f}), of them by other '
              f'processes {tot(rows, "mv_ev_byoth_n")} ({mib(tot(rows, "mv_ev_byoth_kb")):.0f}); restored to VRAM '
              f'{tot(rows, "mv_rs_n")} ({mib(tot(rows, "mv_rs_kb")):.0f}); other {tot(rows, "mv_oth_n")} '
              f'({mib(tot(rows, "mv_oth_kb")):.0f}); allocations {tot(rows, "alloc_n")} ({mib(tot(rows, "alloc_kb")):.0f})')
        print(f'  other processes\' BOs: evicted {tot(rows, "o_ev_n")} ({mib(tot(rows, "o_ev_kb")):.0f}), restored '
              f'{tot(rows, "o_rs_n")} ({mib(tot(rows, "o_rs_kb")):.0f}), other {tot(rows, "o_oth_n")}')
        print(f'  ping-pong (out of VRAM and back, or back and out again, within the window): game '
              f'{tot(rows, "pp_n")} ({mib(tot(rows, "pp_kb")):.0f} MiB) in {sum(1 for r in rows if r.get("pp_n"))} frames,'
              f' others {tot(rows, "pp_o_n")}')
        for lbl, rs in (('slow frames', slow), ('median frames', base)):
            f = max(1, len(rs))
            print(f'  {lbl:<14} per frame: game evict {tot(rs, "mv_ev_n") / f:.2f} ({mib(tot(rs, "mv_ev_kb")) / f:.1f} MiB),'
                  f' restore {tot(rs, "mv_rs_n") / f:.2f} ({mib(tot(rs, "mv_rs_kb")) / f:.1f} MiB), others evict'
                  f' {tot(rs, "o_ev_n") / f:.2f} ({mib(tot(rs, "o_ev_kb")) / f:.1f} MiB), ping-pong {tot(rs, "pp_n") / f:.2f}')
        big = [r for r in rows if r.get('big_evict')]
        if big:
            print(f'  big-eviction frames ({len(big)}): ' + ', '.join(
                f'{r["frame"]} (+{r["t_ms"] / 1000:.1f} s, {mib(r["mv_ev_kb"] + r["o_ev_kb"]):.0f} MiB,'
                f' {r["iv_us"] / 1000:.1f} ms{" SLOW" if r["slow"] else ""})' for r in big[:20]))
        else:
            print('  no big-eviction frames')


def fdinfo_section(path, rows, slow):
    with open(path, newline='') as f:
        samples = [r for r in csv.DictReader(line for line in f if not line.startswith('#'))]
    samples = [{k: int(v) for k, v in s.items()} for s in samples if s.get('mono_ns')]
    if not samples:
        print(f'\nfdinfo: {path} has no samples')
        return
    t0, t1 = rows[0]['mono_ns'] - rows[0]['iv_us'] * 1000, rows[-1]['mono_ns']
    inrun = [s for s in samples if t0 <= s['mono_ns'] <= t1] or samples
    print(f'\ngame memory from fdinfo ({len(inrun)} samples over the frames, MiB): first / max / last')
    for k, lbl in (('vram_kib', 'resident VRAM'), ('gtt_kib', 'resident GTT'), ('evicted_kib', 'evicted (wants VRAM)'),
                   ('req_vram_kib', 'requested VRAM'), ('req_gtt_kib', 'requested GTT')):
        v = [s[k] for s in inrun]
        print(f'  {lbl:<22} {mib(v[0]):8.0f} {mib(max(v)):8.0f} {mib(v[-1]):8.0f}')
    for k, lbl in (('dev_vram_mib', 'device VRAM used'), ('dev_gtt_mib', 'device GTT used'), ('dmem_mib', 'cgroup dmem')):
        v = [s[k] for s in inrun]
        if max(v) >= 0:
            print(f'  {lbl:<22} {v[0]:8d} {max(v):8d} {v[-1]:8d}')
    ev = [s['evicted_kib'] for s in inrun]
    if max(ev) > 0:
        first = next(s for s in inrun if s['evicted_kib'] > 0)
        print(f'  evicted first > 0 at +{(first["mono_ns"] - t0) / 1e9:.1f} s; '
              f'{"still" if ev[-1] > 0 else "back to 0"} at the end')
    if slow:
        times = [s['mono_ns'] for s in samples]
        print('  at the slowest frames (sample at or before the frame end): evicted MiB / resident VRAM MiB')
        for r in sorted(slow, key=lambda r: -r['iv_us'])[:10]:
            i = bisect.bisect_right(times, r['mono_ns']) - 1
            if i >= 0:
                s = samples[i]
                print(f'    frame {r["frame"]:>6} {r["iv_us"] / 1000:7.2f} ms: {mib(s["evicted_kib"]):7.0f} / {mib(s["vram_kib"]):7.0f}')


def main():
    args = sys.argv[1:]
    if not args or args[0] in ('-h', '--help'):
        print(__doc__)
        return
    path, skip, top = args[0], 0, 20
    if '--skip' in args:
        skip = int(args[args.index('--skip') + 1])
    if '--top' in args:
        top = int(args[args.index('--top') + 1])
    fdpath = os.path.join(os.path.dirname(os.path.abspath(path)), 'fdinfo.csv')
    if '--fdinfo' in args:
        fdpath = args[args.index('--fdinfo') + 1]
    with open(path, newline='') as f:
        rows = list(csv.DictReader(f))
    rows = rows[skip:-1]   # the last frame can be cut short while bpftrace detaches
    if len(rows) < 10:
        print(f'{len(rows)} frames: too few to summarize')
        return
    metrics = [k for k in rows[0] if k not in NOT_METRICS]
    for r in rows:
        for k in rows[0]:
            if k not in STRINGS:
                try:
                    r[k] = int(r[k])
                except (ValueError, TypeError):
                    r[k] = 0
    ivs = [r['iv_us'] for r in rows]
    s = sorted(ivs)
    dur = sum(ivs) / 1e6
    print(f'{len(rows)} frames over {dur:.1f} s, mean {len(rows) / dur:.2f} fps '
          f'(frames {rows[0]["frame"]}..{rows[-1]["frame"]})')
    print('frame time ms: ' + '  '.join(f'p{q} {pct(s, q) / 1000:.2f}' for q in (50, 90, 95, 99, 99.9))
          + f'  max {s[-1] / 1000:.2f}')
    print(f'fps: avg {len(rows) / dur:.2f}  1% low {low_fps(ivs, 0.01):.2f}  0.1% low {low_fps(ivs, 0.001):.2f}'
          f'  (median-frame fps {1e6 / pct(s, 50):.2f})')
    over = Counter()
    for v in ivs:
        for t in (40, 45, 50, 66, 100):
            if v > t * 1000:
                over[t] += 1
    print('frames over: ' + ', '.join(f'{t} ms {over[t]}' for t in (40, 45, 50, 66, 100)))

    slow = [r for r in rows if r['slow']]
    how = 'flagged by the tracer'
    if not slow:
        cut = pct(s, 99)
        slow = [r for r in rows if r['iv_us'] >= cut]
        how = f'none flagged; slowest 1% (>= {cut / 1000:.2f} ms)'
    lo, hi = pct(s, 40), pct(s, 60)
    base = [r for r in rows if lo <= r['iv_us'] <= hi and not r['slow']]
    print(f'\nslow frames: {len(slow)} ({how}); median frames for comparison: {len(base)} '
          f'({lo / 1000:.2f}-{hi / 1000:.2f} ms)')

    bstats = {}
    for k in metrics:
        vals = [r[k] for r in base]
        m = st.mean(vals) if vals else 0
        sd = st.pstdev(vals) if len(vals) > 1 else 0
        p95 = pct(sorted(vals), 95)
        bstats[k] = (m, sd, p95)

    def z(r, k):
        m, sd, _ = bstats[k]
        return (r[k] - m) / max(sd, abs(m) * 0.05, 1)

    print('\nmetrics that differ most (slow vs median frames; effect = mean difference / median-frame spread):')
    print(f'  {"metric":<14} {"slow mean":>11} {"median mean":>12} {"ratio":>7} {"effect":>7}  slow frames above median-frame p95')
    ranked = []
    for k in metrics:
        m, sd, p95 = bstats[k]
        ms = st.mean(r[k] for r in slow)
        eff = (ms - m) / max(sd, abs(m) * 0.05, 1)
        above = sum(1 for r in slow if r[k] > p95)
        ranked.append((abs(eff), k, ms, m, eff, above))
    ranked.sort(reverse=True)
    for _, k, ms, m, eff, above in ranked[:top]:
        ratio = f'{ms / m:.2f}' if m else ('inf' if ms else '-')
        print(f'  {k:<14} {ms:>11.1f} {m:>12.1f} {ratio:>7} {eff:>7.1f}  {above}/{len(slow)}')

    for col, what in (('maxoff_comm', 'longest key-thread sleep'), ('rqmax_comm', 'longest run-queue wait')):
        cs = Counter(r[col] for r in slow if r[col])
        cb = Counter(r[col] for r in base if r[col])
        if cs or cb:
            print(f'\n{what} by thread: slow ' + ', '.join(f'{k} {v}' for k, v in cs.most_common(5))
                  + ' | median ' + ', '.join(f'{k} {v}' for k, v in cb.most_common(5)))

    print(f'\nslowest frames (up to {top}), with the metrics most above median frames:')
    for r in sorted(slow, key=lambda r: -r['iv_us'])[:top]:
        zs = sorted(((z(r, k), k) for k in metrics), reverse=True)[:4]
        desc = ', '.join(f'{k}={r[k]} (z {zz:.1f})' for zz, k in zs if zz > 2)
        print(f'  frame {r["frame"]:>6} +{r["t_ms"] / 1000:8.2f} s {r["iv_us"] / 1000:7.2f} ms'
              f' (x{r["iv_us"] / max(1, r["med_us"]):.2f})  {desc or "nothing stands out"}')

    va_and_moves(rows, slow, base, dur)
    if os.path.exists(fdpath):
        fdinfo_section(fdpath, rows, slow)


if __name__ == '__main__':
    main()
