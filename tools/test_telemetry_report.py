#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Unit tests for tools/telemetry-report.py."""

from __future__ import annotations

import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr

SCRIPT_PATH = Path(__file__).with_name("telemetry-report.py")
SPEC = importlib.util.spec_from_file_location("telemetry_report", SCRIPT_PATH)
assert SPEC and SPEC.loader
tr = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(tr)


def make_rec(**overrides):
    base = {
        "v": 1,
        "ts": 1764200000,
        "dt": 30,
        "ev": "tick",
        "scr": 1,
        "prof": "balanced",
        "hz": 120,
        "hz_flips": 0,
        "pulses": 2,
        "cg_re": 0,
        "med": 0,
        "wd": 0,
        "pen": 0,
        "idle_s": 0,
        "soc": 80,
        "chg": "discharging",
        "bypass": 0,
        "bat_mw": 2400,
        "usb_mw": 0,
        "chg_uah": 8_000_000,
        "bl": 600,
        "skin_c": 31.2,
        "cpu_c": 38.4,
        "gpu_irq": 120.0,
        "iris_irq": 0.0,
        "gpu_on": 25,
        "gpu_mhz": 295,
        "c_busy": [12, 8, 4, 2],
        "c_deep": [80, 88, 92, 96],
        "c_mhz": [960, 1400, 1650, 1900],
        "x4_hi": 0,
    }
    base.update(overrides)
    return base


class TelemetryReportTests(unittest.TestCase):
    def test_multiday_directory_bypass_vs_battery_and_sleep_pairing(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            day1 = root / "sched-telemetry-2026-11-25.jsonl"
            day2 = root / "sched-telemetry-2026-11-26.jsonl"

            d1_lines = [
                json.dumps(make_rec(ts=1764060000, dt=0, ev="boot", hz=60, bat_mw=2000, chg_uah=8_000_000)),
                json.dumps(make_rec(ts=1764060030, dt=30, ev="tick", hz=30, bl=80, bat_mw=1800, chg_uah=7_996_000, c_busy=[10, 5, 2, 0], x4_hi=0)),
                json.dumps(make_rec(ts=1764060060, dt=30, ev="tick", hz=120, bl=700, bat_mw=3200, chg_uah=7_990_000, c_busy=[30, 25, 15, 20], x4_hi=40)),
                json.dumps(make_rec(ts=1764060090, dt=30, ev="sleep", scr=0, soc=79, bat_mw=900, chg_uah=7_988_000)),
            ]
            d2_lines = [
                json.dumps(make_rec(ts=1764063690, dt=3600, ev="resume", scr=0, soc=78, bat_mw=500, chg_uah=7_952_000)),
                json.dumps(
                    make_rec(
                        ts=1764063720,
                        dt=30,
                        ev="tick",
                        hz=120,
                        bl=1400,
                        chg="bypass",
                        bypass=1,
                        bat_mw=0,
                        usb_mw=4600,
                        chg_uah=7_952_000,
                        c_busy=[20, 15, 10, 5],
                        x4_hi=10,
                    )
                ),
            ]
            day2.write_text("\n".join(d2_lines) + "\n", encoding="utf-8")
            day1.write_text("\n".join(d1_lines) + "\n", encoding="utf-8")

            files = tr.discover_files([str(root)])
            self.assertEqual([f.name for f in files], ["sched-telemetry-2026-11-25.jsonl", "sched-telemetry-2026-11-26.jsonl"])

            records, corrupted, blank = tr.load_records(files)
            self.assertEqual(corrupted, 0)
            self.assertEqual(blank, 0)
            rep = tr.analyze_records(records, len(files), corrupted, blank)

            # Battery discharging vs bypass USB power strictly separated
            bat = rep["overview"]["screen_on_bat_discharging_mw"]
            usb = rep["overview"]["screen_on_bypass_usb_mw"]
            self.assertEqual(bat["samples"], 3)  # boot(2000) + tick(1800) + tick(3200)
            self.assertAlmostEqual(bat["p50"], 2000.0)
            self.assertEqual(usb["samples"], 1)
            self.assertAlmostEqual(usb["avg"], 4600.0)

            # Coulomb delta: 8_000_000 -> 7_952_000 = 48_000 uAh
            self.assertEqual(rep["overview"]["coulomb_uah"]["discharged_uah"], 48_000)
            self.assertEqual(rep["overview"]["coulomb_uah"]["net_endpoint_consumed_uah"], 48_000)

            # Sleep pairing: 3600s, 36_000 uAh = 36.0 mAh/h
            sl = rep["sleep_sessions"]
            self.assertEqual(sl["paired_count"], 1)
            self.assertEqual(sl["sessions"][0]["duration_s"], 3600)
            self.assertEqual(sl["sessions"][0]["uah_consumed"], 36_000)
            self.assertAlmostEqual(sl["sessions"][0]["mah_per_h"], 36.0)

    def test_corrupted_truncated_and_blank_lines_tolerated(self):
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "sched-telemetry-2026-11-27.jsonl"
            content = "\n".join(
                [
                    "",
                    "   ",
                    json.dumps(make_rec(ts=1764200000, bat_mw=2100)),
                    '{"v":1,"ts":1764200030,"dt":30,"ev":"tick","bat_mw":25',  # truncated ENOSPC line
                    "not-json-at-all",
                    "[1, 2, 3]",
                    '{"v":1,"ev":"tick"}',  # missing ts
                    json.dumps(make_rec(ts=1764200060, bat_mw=2900)),
                ]
            )
            f.write_text(content, encoding="utf-8")

            out = io.StringIO()
            with redirect_stdout(out):
                rc = tr.main(["--format", "json", str(f)])
            self.assertEqual(rc, 0)
            parsed = json.loads(out.getvalue())
            self.assertEqual(parsed["overview"]["valid_records"], 2)
            self.assertEqual(parsed["overview"]["corrupted_lines"], 4)
            self.assertEqual(parsed["overview"]["blank_lines"], 2)
            self.assertAlmostEqual(parsed["overview"]["screen_on_bat_discharging_mw"]["avg"], 2500.0)

    def test_anomaly_top3_attribution_and_anom_zero_hw_excluded(self):
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "sched-telemetry-2026-11-27.jsonl"
            recs = [
                make_rec(ts=1764200100, dt=30, ev="tick", hz_flips=5, c_busy=[40, 30, 20, 10], gpu_on=50),
                make_rec(
                    ts=1764200102,
                    dt=2,
                    ev="anom",
                    c_busy=[0, 0, 0, 0],
                    c_deep=[0, 0, 0, 0],
                    c_mhz=[0, 0, 0, 0],
                    gpu_on=0,
                    gpu_mhz=0,
                    reason="hz_flip",
                    top=[
                        {"comm": "firefox-bin", "pct": 145, "cpus": "0-7", "cg": "app.slice"},
                        {"comm": "niri", "pct": 38, "cpus": "0-6", "cg": "session.slice"},
                    ],
                ),
                make_rec(
                    ts=1764200200,
                    dt=2,
                    ev="anom",
                    c_busy=[0, 0, 0, 0],
                    gpu_on=0,
                    reason="idle_high_pwr",
                    top=[
                        {"comm": "firefox-bin", "pct": 95, "cpus": "0-7", "cg": "app.slice"},
                        {"comm": "waydroid-senso", "pct": 62, "cpus": "0-4", "cg": "waydroid.slice"},
                    ],
                ),
            ]
            f.write_text("\n".join(json.dumps(r) for r in recs) + "\n", encoding="utf-8")

            records, corrupted, blank = tr.load_records([f])
            rep = tr.analyze_records(records, 1, corrupted, blank)

            # Ensure anom's zeroed c_busy/gpu_on did NOT dilute tick hardware averages
            self.assertAlmostEqual(rep["cpu_gpu"]["clusters"][0]["avg_busy_pct"], 40.0)
            self.assertAlmostEqual(rep["cpu_gpu"]["gpu"]["avg_on_pct"], 50.0)

            # Top process aggregation
            an = rep["anomalies"]
            self.assertEqual(an["total_anom_events"], 2)
            self.assertEqual(an["by_reason"]["hz_flip"], 1)
            self.assertEqual(an["by_reason"]["idle_high_pwr"], 1)
            self.assertEqual(an["top_processes"][0]["comm"], "firefox-bin")
            self.assertEqual(an["top_processes"][0]["appearances"], 2)
            self.assertAlmostEqual(an["top_processes"][0]["total_pct"], 240.0)
            self.assertEqual(an["top_processes"][0]["high_pwr_count"], 1)
            self.assertEqual(an["top_processes"][0]["hz_flip_count"], 1)

    def test_since_until_filter_and_markdown_output(self):
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "sched-telemetry-2026-11-27.jsonl"
            recs = [
                make_rec(ts=1764200000, hz=30, bat_mw=1500),
                make_rec(ts=1764200500, hz=60, bat_mw=2200),
                make_rec(ts=1764201000, hz=120, bat_mw=3300),
            ]
            f.write_text("\n".join(json.dumps(r) for r in recs) + "\n", encoding="utf-8")

            out = io.StringIO()
            with redirect_stdout(out):
                rc = tr.main(["--format", "md", "--since", "1764200200", "--until", "1764200800", str(f)])
            self.assertEqual(rc, 0)
            md = out.getvalue()
            self.assertIn("## 1. 总体概览", md)
            self.assertIn("## 2. 刷新率与背光分桶功耗分布", md)
            self.assertIn("## 3. 四簇 CPU 与 GPU 活跃统计", md)
            self.assertIn("## 4. 异常事件与 Top 3 进程归因排行", md)
            self.assertIn("## 5. 休眠段摘要 (`sleep` -> `resume`)", md)
            self.assertIn("2200.0 mW", md)
            self.assertNotIn("3300.0", md)

            err = io.StringIO()
            with redirect_stderr(err):
                rc_bad = tr.main([str(Path(td) / "nonexistent.jsonl")])
            self.assertEqual(rc_bad, 2)


if __name__ == "__main__":
    unittest.main()
