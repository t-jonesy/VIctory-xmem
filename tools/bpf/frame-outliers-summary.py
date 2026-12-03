#!/usr/bin/env python3
"""Summarize a frames.csv from tools/bpf/frame-outliers.sh.

usage: python3 -I frame-outliers-summary.py frames.csv [--skip N] [--top N]

Reports frame-time percentiles and lows, lists the slow frames (flagged by the
tracer, or the slowest 1% if none were), and ranks the per-frame metrics by how
much they differ between the slow frames and the median frames (frames between
the 40th and 60th percentile of frame time).  --skip drops the first N frames
(loading, warm-up); the last frame is always dropped."""
import csv
import math
import statistics as st
import sys
from collections import Counter

# columns that are not per-frame activity
NOT_METRICS = {'frame', 't_ms', 'mono_ns', 'iv_us', 'med_us', 'slow', 'sub_cpu',
               'maxoff_comm', 'rqmax_comm'}


def pct(sorted_vals, q):
    if not sorted_vals:
        return 0
    i = min(len(sorted_vals) - 1, max(0, int(math.ceil(q / 100 * len(sorted_vals))) - 1))
    return sorted_vals[i]


def low_fps(ivs_us, frac):
    worst = sorted(ivs_us, reverse=True)[:max(1, int(len(ivs_us) * frac))]
    return 1e6 / (sum(worst) / len(worst))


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
    with open(path, newline='') as f:
        rows = list(csv.DictReader(f))
    rows = rows[skip:-1]   # the last frame can be cut short while bpftrace detaches
    if len(rows) < 10:
        print(f'{len(rows)} frames: too few to summarize')
        return
    metrics = [k for k in rows[0] if k not in NOT_METRICS]
    for r in rows:
        for k in rows[0]:
            if k not in ('maxoff_comm', 'rqmax_comm'):
                try:
                    r[k] = int(r[k])
                except ValueError:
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


if __name__ == '__main__':
    main()
