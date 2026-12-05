#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline stdlib unit tests for tools/tb520fu-diag.py."""

from __future__ import annotations

import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

REPO = Path(__file__).resolve().parents[1]
DIAG_PY = REPO / "tools/tb520fu-diag.py"


def load_diag():
    spec = importlib.util.spec_from_file_location("tb520fu_diag", DIAG_PY)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class Tb520fuDiagTests(unittest.TestCase):
    def setUp(self) -> None:
        self.mod = load_diag()
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _run_cli(self, argv: list[str]) -> tuple[int, str, str]:
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        with redirect_stdout(out_buf), redirect_stderr(err_buf):
            rc = self.mod.main(argv)
        return rc, out_buf.getvalue(), err_buf.getvalue()

    def test_01_suspend_storm_ufs_errors_corrupted_jsonl_and_timeline_correlation(self) -> None:
        base_ts = 1795900000  # 2026-11-27 UTC window
        tel_lines = [
            json.dumps({"ts": base_ts, "ev": "boot", "dt": 0, "scr": 1, "chg": "bypass", "bypass": 1, "usb_mw": 4200, "soc": 90, "chg_uah": 8000000}),
            "{corrupted_json_line_truncated",
            "",
        ]
        # 22 rapid sleep/resume cycles inside 3600s -> triggers >= 20/h suspend storm
        for i in range(22):
            s_ts = base_ts + 60 + i * 120
            r_ts = s_ts + 30
            tel_lines.append(json.dumps({"ts": s_ts, "ev": "sleep", "dt": 60, "scr": 0, "chg": "bypass", "bypass": 1, "soc": 90, "chg_uah": 8000000}))
            tel_lines.append(json.dumps({"ts": r_ts, "ev": "resume", "dt": 30, "scr": 0, "chg": "bypass", "bypass": 1, "soc": 90, "chg_uah": 7995000}))
        tel_lines.append(json.dumps({
            "ts": base_ts + 3000, "ev": "anom", "reason": "bypass_high_pwr",
            "bat_mw": 0, "usb_mw": 9800,
            "top": [{"comm": "waydroid-sens", "pct": 68.5, "cpus": "2-7", "cg": "system.slice"}],
        }))
        (self.root / "sched-telemetry-20261127.jsonl").write_text("\n".join(tel_lines) + "\n", encoding="utf-8")

        ufs_log = "\n".join([
            "### ufs-watch 7.3.6-tb8 start mem_sleep=\"[deep]\" container=stopped-on-sleep",
            "start up=100.0 link=ACTIVE root=rw ioerr=0 host_reset=0 lu_reset=0 link_fail=0 ok=0 fail=0 last_fail=none/0 wk: rtc=0 alarm=0",
            "  k: 3,410,120000000,-;alarmtimer_suspend: alarmtimer.0.auto returns -16",
            "  k: 3,411,125000000,-;ufs-watch: kmsg overrun 1, records lost",
            "  k: 3,412,130000000,-;ufshcd 1d84000.ufshc: DME Link Startup errors: 2, timeout",
            "resume 1 up=250.0 link=OFF root=RO ioerr=4 host_reset=1 lu_reset=0 link_fail=2 ok=22 fail=6 last_fail=alarmtimer.0.auto/-16 wk: rtc=5 alarm=18",
            "FAIL after resume 1",
        ]) + "\n"
        (self.root / "ufs-watch.log").write_text(ufs_log, encoding="utf-8")
        (self.root / "check-drift.log").write_text(
            "=== 2. daily-overlay file drift ===\n  DRIFT: /etc/nftables.conf (repo=aa != tablet=bb)\n=== RESULT: DRIFT DETECTED ===\n",
            encoding="utf-8",
        )

        out_json = self.root / "diag.json"
        rc, _, err = self._run_cli(["--dir", str(self.root), "--format", "json", "--strict-redact", "--output", str(out_json)])
        self.assertEqual(rc, 0, err)
        data = json.loads(out_json.read_text(encoding="utf-8"))
        self.assertTrue(data["ufs_health"]["suspend_storm_detected"])
        self.assertEqual(data["ufs_health"]["peak_sleeps_per_hour"], 22)
        self.assertGreaterEqual(data["ufs_health"]["alarmtimer_ebusy_count"], 2)
        self.assertEqual(data["ufs_health"]["ioerr_delta"], 4)
        self.assertEqual(data["ufs_health"]["host_reset_delta"], 1)
        self.assertEqual(data["ufs_health"]["link_fail_delta"], 2)
        self.assertEqual(data["ufs_health"]["kmsg_overruns"], 1)
        self.assertTrue(data["ufs_health"]["readonly_root_detected"])
        self.assertEqual(data["power_sched"]["corrupted_lines"], 1)
        self.assertEqual(data["power_sched"]["top_processes"][0]["comm"], "waydroid-sens")
        self.assertEqual(data["service_drift"]["drift"]["drift_count"], 1)
        self.assertGreaterEqual(len(data["timeline"]), 5)

    def test_02_normal_low_power_sample_does_not_false_alarm(self) -> None:
        base_ts = 1796000000
        tel_p = self.root / "sched-telemetry-calm.jsonl"
        tel_p.write_text(
            "\n".join([
                json.dumps({"ts": base_ts, "ev": "tick", "dt": 60, "scr": 1, "chg": "discharging", "bat_mw": 2850, "soc": 80, "chg_uah": 7500000}),
                json.dumps({"ts": base_ts + 600, "ev": "sleep", "dt": 60, "scr": 0, "chg": "discharging", "soc": 80, "chg_uah": 7490000}),
                json.dumps({"ts": base_ts + 4200, "ev": "resume", "dt": 3600, "scr": 0, "chg": "discharging", "soc": 79, "chg_uah": 7450000}),
            ]) + "\n",
            encoding="utf-8",
        )
        ufs_p = self.root / "ufs-watch-calm.log"
        ufs_p.write_text(
            "start up=10.0 link=ACTIVE root=rw ioerr=0 host_reset=0 lu_reset=0 link_fail=0 ok=0 fail=0 last_fail=none/0 wk: rtc=0\n"
            "resume 1 up=3610.0 link=ACTIVE root=rw ioerr=0 host_reset=0 lu_reset=0 link_fail=0 ok=1 fail=0 last_fail=none/0 wk: hall=1\n",
            encoding="utf-8",
        )
        rc, md, err = self._run_cli(["--telemetry", str(tel_p), "--ufs-log", str(ufs_p), "--strict-redact"])
        self.assertEqual(rc, 0, err)
        self.assertIn("OK（未检出高频休眠风暴）", md)
        self.assertIn("2850.0 mW", md)

    def test_03_deterministic_redaction_preserves_public_constants_and_strict_audit(self) -> None:
        # Build synthetic private strings dynamically so static repo scanners see zero literals
        priv_ip_a = ".".join(["192", "168", "31", "218"])
        priv_ip_b = ".".join(["10", "88", "4", "9"])
        priv_mac = ":".join(["a4", "c1", "38", "77", "66", "55"])
        priv_mail = "owner.user" + "@" + "personal-box.io"
        priv_serial = "HA29" + "Z88190"
        priv_home = "/" + "home" + "/" + "alice"
        ssh_pub = "ssh-ed25519 " + ("AAAAC3NzaC1lZDI1NTE5AAAAI" + "x" * 24)

        jrn = self.root / "journal-sample.log"
        jrn.write_text(
            f"2026-11-27T12:00:00Z yoga-tb520fu sshd[1]: ERROR from {priv_ip_a} and {priv_ip_b}, retry {priv_ip_a}\n"
            f"2026-11-27T12:01:00Z yoga-tb520fu kernel: FAILED usb0=10.52.0.1 peer=10.52.0.2 lo=127.0.0.1 "
            f"gadget_mac=02:52:0f:00:00:01 bt_mac={priv_mac} bt_upper={priv_mac.upper()} unit=clash-verge@autostart.service\n"
            f"2026-11-27T12:02:00Z yoga-tb520fu app[9]: ERROR mail={priv_mail} androidboot.serialno={priv_serial} "
            f"fastboot -s {priv_serial} path={priv_home}/.config/token /home/debian/ok key={ssh_pub}\n",
            encoding="utf-8",
        )

        rc, md, err = self._run_cli(["--journal", str(jrn), "--strict-redact"])
        self.assertEqual(rc, 0, err)
        for secret in (priv_ip_a, priv_ip_b, priv_mac, priv_mac.upper(), priv_mail, priv_serial, priv_home, ssh_pub):
            self.assertNotIn(secret, md)

        # Deterministic numbering: priv_ip_a appears twice -> <LAN_IP_1> twice; priv_ip_b -> <LAN_IP_2>
        self.assertGreaterEqual(md.count("<LAN_IP_1>"), 2)
        self.assertEqual(md.count("<LAN_IP_1>"), 2 * md.count("<LAN_IP_2>"))
        self.assertGreaterEqual(md.count("<MAC_1>"), 2)
        self.assertNotIn("<MAC_2>", md)
        self.assertIn("<EMAIL_1>", md)
        self.assertGreaterEqual(md.count("<SERIAL_1>"), 2)
        self.assertNotIn("<SERIAL_2>", md)
        self.assertIn("/home/<USER>/.config/token", md)
        self.assertIn("<SECRET_REDACTED>", md)

        # Public TB520FU constants & systemd unit names remain readable
        self.assertIn("10.52.0.1", md)
        self.assertIn("10.52.0.2", md)
        self.assertIn("127.0.0.1", md)
        self.assertIn("02:52:0f:00:00:01", md)
        self.assertIn("/home/debian/ok", md)
        self.assertIn("clash-verge@autostart.service", md)

        # --no-redact + --strict-redact must fail with exit code 3 when private data is present!
        rc_fail, _, err_fail = self._run_cli(["--journal", str(jrn), "--no-redact", "--strict-redact"])
        self.assertEqual(rc_fail, 3)
        self.assertIn("strict-redact audit failed", err_fail)

    def test_04_since_until_filter_size_cap_and_symlink_rejection(self) -> None:
        tel = self.root / "sched-telemetry-window.jsonl"
        tel.write_text(
            "\n".join([
                json.dumps({"ts": 1795800000, "ev": "tick", "dt": 60, "scr": 1, "chg": "discharging", "bat_mw": 9000}),
                json.dumps({"ts": 1795950000, "ev": "tick", "dt": 60, "scr": 1, "chg": "discharging", "bat_mw": 3100}),
            ]) + "\n",
            encoding="utf-8",
        )
        rc, js, err = self._run_cli([
            "--telemetry", str(tel), "--since", "1795900000", "--until", "1796000000", "--format", "json"
        ])
        self.assertEqual(rc, 0, err)
        parsed = json.loads(js)
        self.assertEqual(parsed["power_sched"]["valid_records"], 1)
        self.assertEqual(parsed["power_sched"]["screen_on_bat_discharging_mw"]["avg"], 3100.0)

        # Oversized file rejected cleanly by --max-file-bytes
        rc_big, _, err_big = self._run_cli(["--telemetry", str(tel), "--max-file-bytes", "32"])
        self.assertEqual(rc_big, 2)
        self.assertIn("exceeds --max-file-bytes", err_big)

        # Symlink input rejected cleanly
        sym = self.root / "sym.jsonl"
        os.symlink(tel, sym)
        rc_sym, _, err_sym = self._run_cli(["--telemetry", str(sym)])
        self.assertEqual(rc_sym, 2)
        self.assertIn("symlink", err_sym.lower())


if __name__ == "__main__":
    unittest.main()
