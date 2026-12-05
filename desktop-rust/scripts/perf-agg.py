#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""把 TB520FU_PERF=1 每秒打一次的 perf: 行（或逐帧样本）汇总成一张表。

列含义：n 样本数；avg/max 毫秒；>8.3 / >16.7 超过一个 120Hz / 60Hz 刷新周期的样本数。
传入 --percentiles（或输入含逐帧样本 / samples= 列表）时附加输出 p50/p95/p99 毫秒。
gauge 类（instances[id]、overdraw%[id]）只给平均和最大值。非 perf: 行原样打印。
"""

import argparse
import collections
from dataclasses import dataclass, field
import math
import re
import sys
from typing import Iterable, List, Optional, Sequence, TextIO, Tuple

FRAME_120_MS = 8.333
FRAME_60_MS = 16.667

SPAN_RE = re.compile(
    r"^perf:\s+(\S+)\s+n=(\d+)\s+avg=(\S+)ms\s+max=(\S+)ms\s+"
    r">8\.3ms:(\d+)\s+>16\.7ms:(\d+)(?:\s+samples=(\S+))?\s*$"
)
RAW_SAMPLE_RE = re.compile(
    r"^perf:\s+(\S+)\s+(?:frame=|dt=)?([+-]?\d+(?:\.\d+)?)ms\s*$"
)
GAUGE_RE = re.compile(
    r"^perf:\s+(\S+)\s+n=(\d+)\s+avg=(\d+)\s+max=(\d+)\s*$"
)


@dataclass
class SpanAcc:
    n: int = 0
    weighted_sum_ms: float = 0.0
    max_ms: float = 0.0
    over_120: int = 0
    over_60: int = 0
    samples: List[float] = field(default_factory=list)
    has_raw_samples: bool = False


@dataclass
class GaugeAcc:
    n: int = 0
    weighted_sum: int = 0
    max_val: int = 0


@dataclass
class AggResult:
    spans: dict
    gauges: dict
    passthrough: List[str]
    bad_lines: int = 0
    has_raw_samples: bool = False


def _parse_nonneg_finite(raw: str) -> Optional[float]:
    try:
        val = float(raw)
    except ValueError:
        return None
    if not math.isfinite(val) or val < 0.0:
        return None
    return val


def compute_percentiles(values: Sequence[float]) -> Tuple[float, float, float]:
    """Return (p50, p95, p99) with linear interpolation over finite >=0 samples."""
    clean = sorted(v for v in values if isinstance(v, (int, float)) and math.isfinite(v) and v >= 0.0)
    if not clean:
        return (0.0, 0.0, 0.0)
    if len(clean) == 1:
        v = float(clean[0])
        return (v, v, v)

    def _interp(q: float) -> float:
        pos = (len(clean) - 1) * q
        lo = int(math.floor(pos))
        hi = min(lo + 1, len(clean) - 1)
        frac = pos - lo
        return float(clean[lo]) + (float(clean[hi]) - float(clean[lo])) * frac

    return (_interp(0.50), _interp(0.95), _interp(0.99))


def aggregate_lines(lines: Iterable[str], passthrough_out: Optional[TextIO] = None) -> AggResult:
    spans = collections.defaultdict(SpanAcc)
    gauges = collections.defaultdict(GaugeAcc)
    passthrough: List[str] = []
    bad_lines = 0
    any_raw = False

    for line in lines:
        m = SPAN_RE.match(line)
        if m:
            n = int(m.group(2))
            avg_ms = _parse_nonneg_finite(m.group(3))
            max_ms = _parse_nonneg_finite(m.group(4))
            over_120 = int(m.group(5))
            over_60 = int(m.group(6))
            raw_csv = m.group(7)
            if avg_ms is None or max_ms is None:
                bad_lines += 1
                continue
            if n == 0:
                continue
            acc = spans[m.group(1)]
            acc.n += n
            acc.weighted_sum_ms += n * avg_ms
            acc.max_ms = max(acc.max_ms, max_ms)
            acc.over_120 += over_120
            acc.over_60 += over_60
            if raw_csv:
                parsed_samples: List[float] = []
                csv_ok = True
                for tok in raw_csv.split(","):
                    sv = _parse_nonneg_finite(tok)
                    if sv is None:
                        csv_ok = False
                        break
                    parsed_samples.append(sv)
                if csv_ok and parsed_samples:
                    acc.samples.extend(parsed_samples)
                    acc.has_raw_samples = True
                    any_raw = True
                elif not csv_ok:
                    bad_lines += 1
            else:
                acc.samples.append(avg_ms)
            continue

        g = GAUGE_RE.match(line)
        if g:
            n = int(g.group(2))
            avg_v = int(g.group(3))
            max_v = int(g.group(4))
            if n == 0:
                continue
            ga = gauges[g.group(1)]
            ga.n += n
            ga.weighted_sum += n * avg_v
            ga.max_val = max(ga.max_val, max_v)
            continue

        r = RAW_SAMPLE_RE.match(line)
        if r:
            dt = _parse_nonneg_finite(r.group(2))
            if dt is None:
                bad_lines += 1
                continue
            acc = spans[r.group(1)]
            acc.n += 1
            acc.weighted_sum_ms += dt
            acc.max_ms = max(acc.max_ms, dt)
            if dt > FRAME_120_MS:
                acc.over_120 += 1
            if dt > FRAME_60_MS:
                acc.over_60 += 1
            acc.samples.append(dt)
            acc.has_raw_samples = True
            any_raw = True
            continue

        if line.startswith("perf:"):
            bad_lines += 1
        else:
            stripped = line.rstrip("\r\n")
            passthrough.append(stripped)
            if passthrough_out is not None:
                print(stripped, file=passthrough_out)

    return AggResult(
        spans=dict(spans),
        gauges=dict(gauges),
        passthrough=passthrough,
        bad_lines=bad_lines,
        has_raw_samples=any_raw,
    )


def format_report(res: AggResult, show_percentiles: bool = False) -> str:
    use_pct = show_percentiles or res.has_raw_samples
    out: List[str] = []
    if use_pct:
        out.append(
            "%-22s %5s %8s %8s %8s %8s %8s %7s %7s"
            % ("span", "n", "avg ms", "p50 ms", "p95 ms", "p99 ms", "max ms", ">8.3", ">16.7")
        )
    else:
        out.append("%-22s %5s %8s %8s %7s %7s" % ("span", "n", "avg ms", "max ms", ">8.3", ">16.7"))

    for k in sorted(res.spans):
        a = res.spans[k]
        if a.n <= 0:
            continue
        avg_ms = a.weighted_sum_ms / a.n
        if use_pct:
            p50, p95, p99 = compute_percentiles(a.samples)
            out.append(
                "%-22s %5d %8.1f %8.1f %8.1f %8.1f %8.1f %7d %7d"
                % (k, a.n, avg_ms, p50, p95, p99, a.max_ms, a.over_120, a.over_60)
            )
        else:
            out.append(
                "%-22s %5d %8.1f %8.1f %7d %7d"
                % (k, a.n, avg_ms, a.max_ms, a.over_120, a.over_60)
            )

    for k in sorted(res.gauges):
        ga = res.gauges[k]
        if ga.n <= 0:
            continue
        out.append("%-22s %5d   avg=%d max=%d" % (k, ga.n, ga.weighted_sum // ga.n, ga.max_val))

    return "\n".join(out)


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description="Aggregate TB520FU perf: journal lines.")
    ap.add_argument("--percentiles", action="store_true", help="Include p50/p95/p99 columns.")
    ap.add_argument("input", nargs="?", help="Optional log file path (default: stdin).")
    args = ap.parse_args(argv)

    if args.input:
        with open(args.input, "r", encoding="utf-8", errors="replace") as fh:
            res = aggregate_lines(fh, passthrough_out=sys.stdout)
    else:
        res = aggregate_lines(sys.stdin, passthrough_out=sys.stdout)

    print(format_report(res, show_percentiles=args.percentiles))
    if res.bad_lines > 0:
        print(f"perf-agg: skipped {res.bad_lines} malformed perf: line(s)", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
