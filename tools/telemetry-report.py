#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline analyzer for tb520fu-tuned scheduler & power telemetry JSONL logs."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import math
from pathlib import Path
import sys
from typing import Any, Iterable

POLICIES = (0, 2, 5, 7)
CLUSTER_LABELS = {
    0: "policy0 (A520x2)",
    2: "policy2 (A720x3)",
    5: "policy5 (A720x2)",
    7: "policy7 (X4x1)",
}
ANOM_REASONS = ("idle_high_pwr", "bypass_high_pwr", "hz_flip", "idle_x4_hi")


def parse_time_arg(raw: str | None, is_end_of_day: bool = False) -> int | None:
    if raw is None:
        return None
    s = raw.strip()
    if not s:
        return None
    if s.lstrip("-").isdigit():
        return int(s)
    if len(s) == 10 and s[4] == "-" and s[7] == "-":
        dt = datetime.strptime(s, "%Y-%m-%d")
        if is_end_of_day:
            dt = dt.replace(hour=23, minute=59, second=59)
        return int(dt.timestamp())
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    dt = datetime.fromisoformat(s)
    return int(dt.timestamp())


def percentile(values: list[float], q: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return float(ordered[0])
    pos = (len(ordered) - 1) * (q / 100.0)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(ordered[lo])
    frac = pos - lo
    return float(ordered[lo] * (1.0 - frac) + ordered[hi] * frac)


def summary_stats(values: list[float]) -> dict[str, Any]:
    if not values:
        return {"samples": 0, "avg": 0.0, "p50": 0.0, "p90": 0.0, "max": 0.0}
    return {
        "samples": len(values),
        "avg": round(sum(values) / len(values), 1),
        "p50": round(percentile(values, 50.0), 1),
        "p90": round(percentile(values, 90.0), 1),
        "max": round(max(values), 1),
    }


def backlight_bucket(bl: int) -> str:
    if bl < 0:
        return "unknown(<0)"
    if bl < 128:
        return "0-127(dim)"
    if bl < 512:
        return "128-511(low)"
    if bl < 1280:
        return "512-1279(mid)"
    return "1280+(high)"


def discover_files(inputs: Iterable[str]) -> list[Path]:
    seen: set[Path] = set()
    files: list[Path] = []
    for raw in inputs:
        p = Path(raw)
        if p.is_dir():
            matched = sorted(p.glob("sched-telemetry-*.jsonl"), key=lambda x: x.name)
            for m in matched:
                rp = m.resolve()
                if rp not in seen:
                    seen.add(rp)
                    files.append(m)
        elif p.exists():
            rp = p.resolve()
            if rp not in seen:
                seen.add(rp)
                files.append(p)
        else:
            raise FileNotFoundError(f"input path does not exist: {raw}")
    return files


def safe_num(val: Any, default: float = 0.0) -> float:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return default
    if not math.isfinite(float(val)):
        return default
    return float(val)


def safe_int(val: Any, default: int = 0) -> int:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return default
    if not math.isfinite(float(val)):
        return default
    return int(val)


def load_records(
    files: list[Path],
    since_ts: int | None = None,
    until_ts: int | None = None,
) -> tuple[list[dict[str, Any]], int, int]:
    records: list[tuple[int, int, dict[str, Any]]] = []
    corrupted = 0
    blank = 0
    seq = 0
    for path in files:
        with path.open("r", encoding="utf-8", errors="replace") as fh:
            for raw_line in fh:
                stripped = raw_line.strip()
                if not stripped:
                    blank += 1
                    continue
                try:
                    obj = json.loads(stripped)
                except json.JSONDecodeError:
                    corrupted += 1
                    continue
                if not isinstance(obj, dict):
                    corrupted += 1
                    continue
                ts_raw = obj.get("ts")
                ev_raw = obj.get("ev")
                if (
                    isinstance(ts_raw, bool)
                    or not isinstance(ts_raw, (int, float))
                    or not math.isfinite(float(ts_raw))
                    or not isinstance(ev_raw, str)
                    or not ev_raw
                ):
                    corrupted += 1
                    continue
                ts = int(ts_raw)
                if since_ts is not None and ts < since_ts:
                    continue
                if until_ts is not None and ts > until_ts:
                    continue
                records.append((ts, seq, obj))
                seq += 1
    records.sort(key=lambda item: (item[0], item[1]))
    return [r[2] for r in records], corrupted, blank


def analyze_records(
    records: list[dict[str, Any]],
    files_count: int,
    corrupted_lines: int,
    blank_lines: int,
) -> dict[str, Any]:
    tick_count = 0
    anom_count = 0
    lifecycle_count = 0
    total_dt_s = 0

    mode_weights: dict[str, int] = {
        "discharging": 0,
        "charging": 0,
        "bypass": 0,
        "full": 0,
        "unknown": 0,
    }
    screen_on_bat_discharging_mw: list[float] = []
    screen_on_bat_net_mw: list[float] = []
    screen_on_bypass_usb_mw: list[float] = []

    valid_uah_points: list[tuple[int, str]] = []
    discharged_uah = 0
    charged_uah = 0

    rr_bl_groups: dict[tuple[int, str], dict[str, Any]] = {}

    cluster_w_total = 0
    cluster_busy_w = [0.0, 0.0, 0.0, 0.0]
    cluster_deep_w = [0.0, 0.0, 0.0, 0.0]
    cluster_mhz_w = [0.0, 0.0, 0.0, 0.0]
    cluster_busy_samples: list[list[float]] = [[], [], [], []]
    x4_hi_w = 0.0
    x4_hi_nonzero_w = 0
    x4_hi_samples: list[float] = []
    gpu_on_w = 0.0
    gpu_on_samples: list[float] = []
    gpu_mhz_all_w = 0.0
    gpu_mhz_active_w = 0.0
    gpu_active_w_total = 0
    gpu_irq_w = 0.0
    iris_irq_w = 0.0

    total_hz_flips = 0
    total_pulses = 0
    total_cg_re = 0
    anom_by_reason: dict[str, int] = {k: 0 for k in ANOM_REASONS}
    proc_stats: dict[str, dict[str, Any]] = {}

    sleep_sessions: list[dict[str, Any]] = []
    pending_sleep: dict[str, Any] | None = None
    unpaired_sleeps = 0
    unpaired_resumes = 0

    for rec in records:
        ev = str(rec.get("ev", ""))
        ts = safe_int(rec.get("ts"), 0)
        dt = max(0, safe_int(rec.get("dt"), 0))
        scr = safe_int(rec.get("scr"), 0)
        bypass = 1 if safe_int(rec.get("bypass"), 0) > 0 or rec.get("chg") == "bypass" else 0
        chg_raw = str(rec.get("chg", "unknown"))
        chg_mode = "bypass" if bypass else (chg_raw if chg_raw in mode_weights else "unknown")
        bat_mw = safe_num(rec.get("bat_mw"), 0.0)
        usb_mw = safe_num(rec.get("usb_mw"), 0.0)
        chg_uah = safe_int(rec.get("chg_uah"), -1)
        soc = safe_int(rec.get("soc"), -1)
        hz = safe_int(rec.get("hz"), 0)
        bl = safe_int(rec.get("bl"), -1)

        total_hz_flips += max(0, safe_int(rec.get("hz_flips"), 0))
        total_pulses += max(0, safe_int(rec.get("pulses"), 0))
        total_cg_re += max(0, safe_int(rec.get("cg_re"), 0))

        if ev == "anom":
            anom_count += 1
            reason = str(rec.get("reason") or "unknown")
            anom_by_reason[reason] = anom_by_reason.get(reason, 0) + 1
            top_list = rec.get("top")
            if isinstance(top_list, list):
                for entry in top_list:
                    if not isinstance(entry, dict):
                        continue
                    comm = str(entry.get("comm") or "<unknown>")
                    pct = max(0.0, safe_num(entry.get("pct"), 0.0))
                    cpus = str(entry.get("cpus") or "")
                    cg = str(entry.get("cg") or "")
                    ps = proc_stats.setdefault(
                        comm,
                        {
                            "comm": comm,
                            "appearances": 0,
                            "total_pct": 0.0,
                            "max_pct": 0.0,
                            "by_reason": {},
                            "high_pwr_count": 0,
                            "hz_flip_count": 0,
                            "idle_x4_hi_count": 0,
                            "cpus": set(),
                            "cgroups": set(),
                        },
                    )
                    ps["appearances"] += 1
                    ps["total_pct"] += pct
                    ps["max_pct"] = max(ps["max_pct"], pct)
                    ps["by_reason"][reason] = ps["by_reason"].get(reason, 0) + 1
                    if reason in ("idle_high_pwr", "bypass_high_pwr"):
                        ps["high_pwr_count"] += 1
                    elif reason == "hz_flip":
                        ps["hz_flip_count"] += 1
                    elif reason == "idle_x4_hi":
                        ps["idle_x4_hi_count"] += 1
                    if cpus:
                        ps["cpus"].add(cpus)
                    if cg:
                        ps["cgroups"].add(cg)
            continue

        if ev == "tick":
            tick_count += 1
        else:
            lifecycle_count += 1

        total_dt_s += dt
        w = dt if dt > 0 else 1
        mode_weights[chg_mode] = mode_weights.get(chg_mode, 0) + w

        if chg_uah >= 0:
            if valid_uah_points:
                prev_uah, _ = valid_uah_points[-1]
                delta_uah = prev_uah - chg_uah
                if delta_uah > 0:
                    discharged_uah += delta_uah
                elif delta_uah < 0:
                    charged_uah += -delta_uah
            valid_uah_points.append((chg_uah, chg_mode))

        if scr == 1:
            screen_on_bat_net_mw.append(bat_mw)
            if bypass:
                screen_on_bypass_usb_mw.append(usb_mw)
            elif chg_mode == "discharging" and bat_mw > 0:
                screen_on_bat_discharging_mw.append(bat_mw)

            b_bucket = backlight_bucket(bl)
            grp = rr_bl_groups.setdefault(
                (hz, b_bucket),
                {"hz": hz, "backlight_bucket": b_bucket, "samples": 0, "duration_s": 0, "bat_mw": [], "usb_mw": []},
            )
            grp["samples"] += 1
            grp["duration_s"] += dt
            if bypass:
                grp["usb_mw"].append(usb_mw)
            elif chg_mode == "discharging" and bat_mw > 0:
                grp["bat_mw"].append(bat_mw)

        # Hardware counter aggregation (screen-on ticks and non-zero delta windows)
        if scr == 1 and (ev == "tick" or (ev != "boot" and dt > 0)):
            c_busy = rec.get("c_busy")
            c_deep = rec.get("c_deep")
            c_mhz = rec.get("c_mhz")
            if (
                isinstance(c_busy, list)
                and len(c_busy) == 4
                and isinstance(c_deep, list)
                and len(c_deep) == 4
                and isinstance(c_mhz, list)
                and len(c_mhz) == 4
            ):
                hw_w = dt if dt > 0 else 1
                cluster_w_total += hw_w
                for idx in range(4):
                    b_val = safe_num(c_busy[idx], 0.0)
                    d_val = safe_num(c_deep[idx], 0.0)
                    m_val = safe_num(c_mhz[idx], 0.0)
                    cluster_busy_w[idx] += b_val * hw_w
                    cluster_deep_w[idx] += d_val * hw_w
                    cluster_mhz_w[idx] += m_val * hw_w
                    cluster_busy_samples[idx].append(b_val)
                x4_val = safe_num(rec.get("x4_hi"), 0.0)
                x4_hi_w += x4_val * hw_w
                if x4_val > 0:
                    x4_hi_nonzero_w += hw_w
                x4_hi_samples.append(x4_val)

                g_on = safe_num(rec.get("gpu_on"), 0.0)
                g_mhz = safe_num(rec.get("gpu_mhz"), 0.0)
                gpu_on_w += g_on * hw_w
                gpu_on_samples.append(g_on)
                gpu_mhz_all_w += g_mhz * hw_w
                if g_on > 0 or g_mhz > 0:
                    gpu_mhz_active_w += g_mhz * hw_w
                    gpu_active_w_total += hw_w
                gpu_irq_w += safe_num(rec.get("gpu_irq"), 0.0) * hw_w
                iris_irq_w += safe_num(rec.get("iris_irq"), 0.0) * hw_w

        # Sleep / resume pairing
        if ev == "sleep":
            if pending_sleep is not None:
                unpaired_sleeps += 1
            pending_sleep = {"ts": ts, "soc": soc, "chg_uah": chg_uah}
        elif ev == "resume":
            if pending_sleep is None:
                unpaired_resumes += 1
            else:
                dur_s = max(0, ts - pending_sleep["ts"])
                s_soc = pending_sleep["soc"]
                s_uah = pending_sleep["chg_uah"]
                soc_delta = (soc - s_soc) if (soc >= 0 and s_soc >= 0) else None
                uah_consumed = (s_uah - chg_uah) if (chg_uah >= 0 and s_uah >= 0) else None
                mah_per_h = (
                    round((uah_consumed / 1000.0) / (dur_s / 3600.0), 2)
                    if (uah_consumed is not None and dur_s > 0)
                    else None
                )
                sleep_sessions.append(
                    {
                        "sleep_ts": pending_sleep["ts"],
                        "resume_ts": ts,
                        "duration_s": dur_s,
                        "soc_start": s_soc if s_soc >= 0 else None,
                        "soc_end": soc if soc >= 0 else None,
                        "soc_delta": soc_delta,
                        "uah_start": s_uah if s_uah >= 0 else None,
                        "uah_end": chg_uah if chg_uah >= 0 else None,
                        "uah_consumed": uah_consumed,
                        "mah_per_h": mah_per_h,
                    }
                )
                pending_sleep = None
        elif ev == "boot" and pending_sleep is not None:
            unpaired_sleeps += 1
            pending_sleep = None

    if pending_sleep is not None:
        unpaired_sleeps += 1

    first_ts = safe_int(records[0].get("ts"), 0) if records else None
    last_ts = safe_int(records[-1].get("ts"), 0) if records else None
    wall_span_s = max(0, last_ts - first_ts) if (first_ts is not None and last_ts is not None) else 0

    mode_total_w = sum(mode_weights.values())
    mode_ratios = {
        k: round((v * 100.0) / mode_total_w, 1) if mode_total_w > 0 else 0.0
        for k, v in mode_weights.items()
    }

    net_endpoint_uah = (
        valid_uah_points[0][0] - valid_uah_points[-1][0] if len(valid_uah_points) >= 2 else 0
    )

    rr_bl_rows = []
    for key in sorted(rr_bl_groups.keys(), key=lambda x: (x[0], x[1])):
        g = rr_bl_groups[key]
        rr_bl_rows.append(
            {
                "hz": g["hz"],
                "backlight_bucket": g["backlight_bucket"],
                "samples": g["samples"],
                "duration_s": g["duration_s"],
                "bat_mw": summary_stats(g["bat_mw"]),
                "usb_mw": summary_stats(g["usb_mw"]),
            }
        )

    clusters_out = []
    for idx, pol in enumerate(POLICIES):
        denom = cluster_w_total if cluster_w_total > 0 else 1
        clusters_out.append(
            {
                "policy": f"policy{pol}",
                "label": CLUSTER_LABELS[pol],
                "avg_busy_pct": round(cluster_busy_w[idx] / denom, 1) if cluster_w_total > 0 else 0.0,
                "p90_busy_pct": round(percentile(cluster_busy_samples[idx], 90.0), 1),
                "avg_deep_pct": round(cluster_deep_w[idx] / denom, 1) if cluster_w_total > 0 else 0.0,
                "avg_mhz": round(cluster_mhz_w[idx] / denom, 0) if cluster_w_total > 0 else 0.0,
            }
        )

    denom = cluster_w_total if cluster_w_total > 0 else 1
    cpu_gpu_out = {
        "sampled_screen_on_s": cluster_w_total,
        "clusters": clusters_out,
        "x4_hi": {
            "avg_pct": round(x4_hi_w / denom, 1) if cluster_w_total > 0 else 0.0,
            "p90_pct": round(percentile(x4_hi_samples, 90.0), 1),
            "nonzero_time_pct": round((x4_hi_nonzero_w * 100.0) / denom, 1)
            if cluster_w_total > 0
            else 0.0,
        },
        "gpu": {
            "avg_on_pct": round(gpu_on_w / denom, 1) if cluster_w_total > 0 else 0.0,
            "p90_on_pct": round(percentile(gpu_on_samples, 90.0), 1),
            "avg_mhz_overall": round(gpu_mhz_all_w / denom, 0) if cluster_w_total > 0 else 0.0,
            "avg_mhz_when_active": round(gpu_mhz_active_w / gpu_active_w_total, 0)
            if gpu_active_w_total > 0
            else 0.0,
            "avg_gpu_irq_hz": round(gpu_irq_w / denom, 1) if cluster_w_total > 0 else 0.0,
            "avg_iris_irq_hz": round(iris_irq_w / denom, 1) if cluster_w_total > 0 else 0.0,
        },
    }

    top_processes = []
    for ps in proc_stats.values():
        app = ps["appearances"]
        top_processes.append(
            {
                "comm": ps["comm"],
                "appearances": app,
                "total_pct": round(ps["total_pct"], 1),
                "avg_pct": round(ps["total_pct"] / app, 1) if app > 0 else 0.0,
                "max_pct": round(ps["max_pct"], 1),
                "high_pwr_count": ps["high_pwr_count"],
                "hz_flip_count": ps["hz_flip_count"],
                "idle_x4_hi_count": ps["idle_x4_hi_count"],
                "by_reason": ps["by_reason"],
                "cpus": sorted(ps["cpus"]),
                "cgroups": sorted(ps["cgroups"]),
            }
        )
    top_processes.sort(key=lambda x: (-x["appearances"], -x["total_pct"], x["comm"]))

    total_sleep_s = sum(s["duration_s"] for s in sleep_sessions)
    sleep_uah_vals = [s["uah_consumed"] for s in sleep_sessions if s["uah_consumed"] is not None]
    sleep_uah_dur_s = sum(
        s["duration_s"] for s in sleep_sessions if s["uah_consumed"] is not None and s["duration_s"] > 0
    )
    total_sleep_uah = sum(sleep_uah_vals) if sleep_uah_vals else 0
    avg_sleep_mah_per_h = (
        round((total_sleep_uah / 1000.0) / (sleep_uah_dur_s / 3600.0), 2)
        if sleep_uah_dur_s > 0
        else None
    )

    return {
        "overview": {
            "files_loaded": files_count,
            "valid_records": len(records),
            "tick_records": tick_count,
            "lifecycle_records": lifecycle_count,
            "anom_records": anom_count,
            "corrupted_lines": corrupted_lines,
            "blank_lines": blank_lines,
            "first_ts": first_ts,
            "last_ts": last_ts,
            "wall_span_s": wall_span_s,
            "sampled_dt_s": total_dt_s,
            "power_mode_pct": mode_ratios,
            "screen_on_bat_discharging_mw": summary_stats(screen_on_bat_discharging_mw),
            "screen_on_bat_net_mw": summary_stats(screen_on_bat_net_mw),
            "screen_on_bypass_usb_mw": summary_stats(screen_on_bypass_usb_mw),
            "coulomb_uah": {
                "discharged_uah": discharged_uah,
                "charged_uah": charged_uah,
                "net_endpoint_consumed_uah": net_endpoint_uah,
            },
        },
        "refresh_backlight": rr_bl_rows,
        "cpu_gpu": cpu_gpu_out,
        "anomalies": {
            "total_anom_events": anom_count,
            "by_reason": anom_by_reason,
            "total_hz_flips": total_hz_flips,
            "total_pulses": total_pulses,
            "total_cgroup_reapplies": total_cg_re,
            "top_processes": top_processes,
        },
        "sleep_sessions": {
            "paired_count": len(sleep_sessions),
            "unpaired_sleeps": unpaired_sleeps,
            "unpaired_resumes": unpaired_resumes,
            "total_duration_s": total_sleep_s,
            "total_uah_consumed": total_sleep_uah,
            "avg_mah_per_h": avg_sleep_mah_per_h,
            "sessions": sleep_sessions,
        },
    }


def fmt_ts(ts: int | None) -> str:
    if ts is None:
        return "n/a"
    return datetime.fromtimestamp(ts, tz=timezone.utc).strftime("%Y-%m-%d %H:%M:%SZ")


def render_markdown(report: dict[str, Any]) -> str:
    ov = report["overview"]
    bat = ov["screen_on_bat_discharging_mw"]
    usb = ov["screen_on_bypass_usb_mw"]
    uah = ov["coulomb_uah"]
    modes = ov["power_mode_pct"]
    lines: list[str] = []

    lines.append("# TB520FU Scheduler & Power Telemetry Report")
    lines.append("")
    lines.append("## 1. 总体概览")
    lines.append("")
    lines.append("| 指标 | 数值 |")
    lines.append("|---|---|")
    lines.append(f"| 加载文件数 / 有效记录 / 损坏行 | {ov['files_loaded']} / {ov['valid_records']} (tick={ov['tick_records']}, boundary={ov['lifecycle_records']}, anom={ov['anom_records']}) / {ov['corrupted_lines']} |")
    lines.append(f"| 时间跨度 (UTC) | {fmt_ts(ov['first_ts'])} -> {fmt_ts(ov['last_ts'])} (跨度 {ov['wall_span_s']} s, 采样累计 {ov['sampled_dt_s']} s) |")
    lines.append(
        f"| 供电模式占比 | 放电 {modes['discharging']}% / 旁路 {modes['bypass']}% / 充电 {modes['charging']}% / 满电 {modes['full']}% / 未知 {modes['unknown']}% |"
    )
    lines.append(
        f"| 亮屏电池放电功耗 `bat_mw` | 均值 {bat['avg']} mW / P50 {bat['p50']} mW / P90 {bat['p90']} mW / 峰值 {bat['max']} mW (n={bat['samples']}) |"
    )
    lines.append(
        f"| 亮屏旁路供电功耗 `usb_mw` | 均值 {usb['avg']} mW / P50 {usb['p50']} mW / P90 {usb['p90']} mW / 峰值 {usb['max']} mW (n={usb['samples']}) |"
    )
    lines.append(
        f"| 库仑计 `chg_uah` 变化 | 累计放电 {uah['discharged_uah']} uAh / 累计充电 {uah['charged_uah']} uAh / 首尾净消耗 {uah['net_endpoint_consumed_uah']} uAh |"
    )
    lines.append("")

    lines.append("## 2. 刷新率与背光分桶功耗分布")
    lines.append("")
    lines.append("| 刷新率 (Hz) | 背光分桶 (`bl`) | 样本数 | 时长 (s) | 电池放电均值/P50/P90 (mW) | 旁路 `usb_mw` 均值/P50/P90 (mW) |")
    lines.append("|---|---|---|---|---|---|")
    if report["refresh_backlight"]:
        for r in report["refresh_backlight"]:
            b = r["bat_mw"]
            u = r["usb_mw"]
            b_str = f"{b['avg']} / {b['p50']} / {b['p90']} (n={b['samples']})" if b["samples"] else "-"
            u_str = f"{u['avg']} / {u['p50']} / {u['p90']} (n={u['samples']})" if u["samples"] else "-"
            lines.append(f"| {r['hz']} | {r['backlight_bucket']} | {r['samples']} | {r['duration_s']} | {b_str} | {u_str} |")
    else:
        lines.append("| - | - | 0 | 0 | - | - |")
    lines.append("")

    cg = report["cpu_gpu"]
    lines.append("## 3. 四簇 CPU 与 GPU 活跃统计")
    lines.append("")
    lines.append("| 簇 / 单元 | 平均忙率 (%) | P90 忙率 (%) | 平均深睡率 (%) | 加权均频 (MHz) |")
    lines.append("|---|---|---|---|---|")
    for c in cg["clusters"]:
        lines.append(
            f"| {c['label']} | {c['avg_busy_pct']} | {c['p90_busy_pct']} | {c['avg_deep_pct']} | {int(c['avg_mhz'])} |"
        )
    x4 = cg["x4_hi"]
    gpu = cg["gpu"]
    lines.append("")
    lines.append(
        f"- **X4 高频占比 (`>= 2.0 GHz`)**：平均 {x4['avg_pct']}% / P90 {x4['p90_pct']}% / 触发高频窗口占比 {x4['nonzero_time_pct']}%"
    )
    lines.append(
        f"- **GPU (`3d00000.gpu`)**：平均活跃 {gpu['avg_on_pct']}% (P90 {gpu['p90_on_pct']}%)，整体均频 {int(gpu['avg_mhz_overall'])} MHz（活跃期均频 {int(gpu['avg_mhz_when_active'])} MHz），平均中断 `gpu_irq` {gpu['avg_gpu_irq_hz']} Hz / `iris_irq` {gpu['avg_iris_irq_hz']} Hz"
    )
    lines.append("")

    an = report["anomalies"]
    lines.append("## 4. 异常事件与 Top 3 进程归因排行")
    lines.append("")
    by_r = an["by_reason"]
    lines.append(
        f"- **异常总计**：{an['total_anom_events']} 次（亮屏高耗 `idle_high_pwr`={by_r.get('idle_high_pwr', 0)}, 旁路高耗 `bypass_high_pwr`={by_r.get('bypass_high_pwr', 0)}, 刷新率抖动 `hz_flip`={by_r.get('hz_flip', 0)}, X4 高频 `idle_x4_hi`={by_r.get('idle_x4_hi', 0)}）；累计 `hz_flips`={an['total_hz_flips']}, `pulses`={an['total_pulses']}, `cg_re`={an['total_cgroup_reapplies']}"
    )
    lines.append("")
    lines.append("| 进程 (`comm`) | 出现次数 | 累计 CPU% | 均值/峰值 CPU% | 高耗 / `hz_flip` / `x4_hi` | cpuset (`cpus`) | cgroup (`cg`) |")
    lines.append("|---|---|---|---|---|---|---|")
    if an["top_processes"]:
        for p in an["top_processes"]:
            cpus_s = ",".join(p["cpus"]) or "-"
            cgs_s = ",".join(p["cgroups"]) or "-"
            lines.append(
                f"| `{p['comm']}` | {p['appearances']} | {p['total_pct']} | {p['avg_pct']} / {p['max_pct']} | {p['high_pwr_count']} / {p['hz_flip_count']} / {p['idle_x4_hi_count']} | `{cpus_s}` | `{cgs_s}` |"
            )
    else:
        lines.append("| - | 0 | 0.0 | - | - | - | - |")
    lines.append("")

    sl = report["sleep_sessions"]
    lines.append("## 5. 休眠段摘要 (`sleep` -> `resume`)")
    lines.append("")
    avg_rate = f"{sl['avg_mah_per_h']} mAh/h" if sl["avg_mah_per_h"] is not None else "n/a"
    lines.append(
        f"- **配对休眠段**：{sl['paired_count']} 段（未配对 `sleep`={sl['unpaired_sleeps']}, 未配对 `resume`={sl['unpaired_resumes']}），总深睡时长 {sl['total_duration_s']} s，累计库仑计消耗 {sl['total_uah_consumed']} uAh（均速 {avg_rate}）"
    )
    lines.append("")
    lines.append("| 休眠开始 (UTC) | 唤醒时间 (UTC) | 时长 (s) | SoC 变化 (%) | 库仑计消耗 (uAh) | 折算速率 (mAh/h) |")
    lines.append("|---|---|---|---|---|---|")
    if sl["sessions"]:
        for s in sl["sessions"]:
            soc_s = (
                f"{s['soc_start']} -> {s['soc_end']} ({s['soc_delta']:+d})"
                if s["soc_delta"] is not None
                else "n/a"
            )
            uah_s = str(s["uah_consumed"]) if s["uah_consumed"] is not None else "n/a"
            rate_s = f"{s['mah_per_h']}" if s["mah_per_h"] is not None else "n/a"
            lines.append(
                f"| {fmt_ts(s['sleep_ts'])} | {fmt_ts(s['resume_ts'])} | {s['duration_s']} | {soc_s} | {uah_s} | {rate_s} |"
            )
    else:
        lines.append("| - | - | 0 | - | - | - |")
    return "\n".join(lines) + "\n"


def build_arg_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Analyze tb520fu-tuned sched-telemetry-*.jsonl logs offline."
    )
    ap.add_argument(
        "paths",
        nargs="+",
        help="One or more JSONL files or directories containing sched-telemetry-*.jsonl",
    )
    ap.add_argument(
        "--format",
        choices=("md", "json"),
        default="md",
        help="Output format: Markdown ('md') or structured JSON ('json')",
    )
    ap.add_argument(
        "--since",
        default=None,
        help="Include records with ts >= SINCE (Unix seconds, YYYY-MM-DD, or ISO-8601)",
    )
    ap.add_argument(
        "--until",
        default=None,
        help="Include records with ts <= UNTIL (Unix seconds, YYYY-MM-DD, or ISO-8601)",
    )
    return ap


def main(argv: list[str] | None = None) -> int:
    ap = build_arg_parser()
    args = ap.parse_args(argv)
    try:
        since_ts = parse_time_arg(args.since, is_end_of_day=False)
        until_ts = parse_time_arg(args.until, is_end_of_day=True)
        files = discover_files(args.paths)
        records, corrupted, blank = load_records(files, since_ts=since_ts, until_ts=until_ts)
    except (FileNotFoundError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    report = analyze_records(records, len(files), corrupted, blank)
    if args.format == "json":
        print(json.dumps(report, ensure_ascii=False, indent=2))
    else:
        sys.stdout.write(render_markdown(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
