#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline multi-source diagnostic aggregator and automatic privacy redactor for TB520FU.

Correlates scheduler/power JSONL telemetry (`sched-telemetry-*.jsonl`), UFS resume watch logs
(`ufs-watch.log`), `journalctl`/`dmesg` text dumps, and `check-drift.sh` outputs into a single
chronological report while deterministically redacting private LAN IPs, MACs, device serials,
personal emails, SSH keys/tokens, and host home paths.
"""

from __future__ import annotations

import argparse
from collections import Counter
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import re
import stat
import sys
from typing import Any, Iterable

DEFAULT_MAX_FILE_BYTES = 32 * 1024 * 1024
MAX_HIGHLIGHTS = 40
MAX_TIMELINE_EVENTS = 80
STORM_HOURLY_SLEEPS = 20
STORM_ALARMTIMER_EBUSY = 3

LAN_IP_RE = re.compile(r"\b(?:192\.168|10\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01]))\.\d{1,3}\.\d{1,3}\b")
SAFE_LAN_IP_RE = re.compile(r"^(?:10\.52\.0\.[0-3]|0\.0\.0\.0|10\.0\.0\.0|172\.16\.0\.0|192\.168\.0\.0)$")

MAC_RE = re.compile(r"\b[0-9A-Fa-f]{2}(?::[0-9A-Fa-f]{2}){5}\b")
SAFE_MAC_RE = re.compile(
    r"^(?:02:52:0[fF]:00:00:0[12]|00(?::00){5}|02:00:00(?::[0-9A-Fa-f]{2}){3}"
    r"|[0-9A-Fa-f]{2}:11:22:33:44:55|(?i:aa:bb:cc:(?:dd:ee:ff|11:22:ef)))$"
)

EMAIL_RE = re.compile(r"\b[A-Za-z0-9._%+-]+@[A-Za-z][A-Za-z0-9.-]*\.[A-Za-z]{2,}\b")
SAFE_EMAIL_RE = re.compile(
    r"^(?:[^@\s]+@[A-Za-z0-9_.-]+\.(?:service|socket|target|timer|mount|slice|scope)"
    r"|[A-Za-z0-9._%+-]+@(?:example\.(?:com|org|net)|users\.noreply\.github\.com)"
    r"|debian@tablet\.local)$"
)

SERIAL_KV_RE = re.compile(
    r"(?i)(\b(?:androidboot\.serialno|ro\.boot\.serialno|ro\.serialno|serial(?:no|_?number)?)"
    r"[\]\"' \t]*[:=][ \t]*[\[\"']?)(?!tty)(?=[a-z0-9]*\d)([a-z0-9]{6,})"
)
SERIAL_CLI_RE = re.compile(
    r"(?i)(\b(?:adb|fastboot)\b[^\n]{0,30}?\s-s\s+)(?=[a-z0-9]*\d)([a-z0-9]{6,})"
)
SSH_PRIV_RE = re.compile(
    r"(?:ssh-(?:ed25519|rsa)\s+[A-Za-z0-9+/=]{16,}"
    r"|-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----"
    r"|-----BEGIN [A-Z ]*PRIVATE KEY-----"
    r"|\bBearer\s+[A-Za-z0-9._~+/=-]{12,}"
    r"|\bsk-[A-Za-z0-9_-]{16,})"
)
HOME_PATH_RE = re.compile(r"/home/([A-Za-z0-9._-]+)")

UFS_STATE_RE = re.compile(
    r"^(start|resume\s+\d+|awake)\s+up=([^\s]+)\s+link=([^\s]+)\s+root=(rw|RO)"
    r"\s+ioerr=([^\s]+)\s+host_reset=([^\s]+)\s+lu_reset=([^\s]+)\s+link_fail=([^\s]+)"
    r"\s+ok=([^\s]+)\s+fail=([^\s]+)\s+last_fail=([^\s]+)"
)
ISO_TS_RE = re.compile(
    r"\b(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)\b"
)


class Redactor:
    """Deterministic privacy scrubber preserving TB520FU public link/MAC constants."""

    def __init__(self, enabled: bool = True) -> None:
        self.enabled = enabled
        self._ip_map: dict[str, str] = {}
        self._mac_map: dict[str, str] = {}
        self._email_map: dict[str, str] = {}
        self._serial_map: dict[str, str] = {}
        self.counts: Counter[str] = Counter()

    def _tok(self, table: dict[str, str], key: str, prefix: str, category: str) -> str:
        tok = table.get(key)
        if tok is None:
            tok = f"<{prefix}_{len(table) + 1}>"
            table[key] = tok
        self.counts[category] += 1
        return tok

    def scrub_text(self, text: str) -> str:
        if not self.enabled or not text:
            return text
        out = SSH_PRIV_RE.sub(self._sub_secret, text)
        out = SERIAL_CLI_RE.sub(self._sub_serial_cli, out)
        out = SERIAL_KV_RE.sub(self._sub_serial_kv, out)
        out = EMAIL_RE.sub(self._sub_email, out)
        out = MAC_RE.sub(self._sub_mac, out)
        out = LAN_IP_RE.sub(self._sub_ip, out)
        out = HOME_PATH_RE.sub(self._sub_home, out)
        return out

    def _sub_secret(self, _m: re.Match[str]) -> str:
        self.counts["secret"] += 1
        return "<SECRET_REDACTED>"

    def _sub_serial_cli(self, m: re.Match[str]) -> str:
        prefix, val = m.group(1), m.group(2)
        if val.upper() == "TB520FU0001":
            return m.group(0)
        return prefix + self._tok(self._serial_map, val.upper(), "SERIAL", "serial")

    def _sub_serial_kv(self, m: re.Match[str]) -> str:
        prefix, val = m.group(1), m.group(2)
        if val.upper() == "TB520FU0001":
            return m.group(0)
        return prefix + self._tok(self._serial_map, val.upper(), "SERIAL", "serial")

    def _sub_email(self, m: re.Match[str]) -> str:
        val = m.group(0)
        if SAFE_EMAIL_RE.match(val):
            return val
        return self._tok(self._email_map, val.lower(), "EMAIL", "email")

    def _sub_mac(self, m: re.Match[str]) -> str:
        val = m.group(0)
        if SAFE_MAC_RE.match(val):
            return val
        return self._tok(self._mac_map, val.upper(), "MAC", "mac")

    def _sub_ip(self, m: re.Match[str]) -> str:
        val = m.group(0)
        if SAFE_LAN_IP_RE.match(val):
            return val
        return self._tok(self._ip_map, val, "LAN_IP", "lan_ip")

    def _sub_home(self, m: re.Match[str]) -> str:
        user = m.group(1)
        if user in ("debian", "<USER>", "USER"):
            return m.group(0)
        self.counts["home_path"] += 1
        return "/home/<USER>"

    def scrub_obj(self, obj: Any) -> Any:
        if not self.enabled:
            return obj
        if isinstance(obj, str):
            return self.scrub_text(obj)
        if isinstance(obj, list):
            return [self.scrub_obj(x) for x in obj]
        if isinstance(obj, dict):
            return {
                (self.scrub_text(k) if isinstance(k, str) else k): self.scrub_obj(v)
                for k, v in obj.items()
            }
        return obj


def strict_redact_audit(rendered: str) -> list[str]:
    """Second-pass privacy verifier; returns residual leak descriptions if any remain."""
    leaks: list[str] = []
    for m in LAN_IP_RE.finditer(rendered):
        if not SAFE_LAN_IP_RE.match(m.group(0)):
            leaks.append(f"lan_ip:{m.group(0)}")
    for m in MAC_RE.finditer(rendered):
        if not SAFE_MAC_RE.match(m.group(0)):
            leaks.append(f"mac:{m.group(0)}")
    for m in EMAIL_RE.finditer(rendered):
        if not SAFE_EMAIL_RE.match(m.group(0)):
            leaks.append(f"email:{m.group(0)}")
    for rx in (SERIAL_CLI_RE, SERIAL_KV_RE):
        for m in rx.finditer(rendered):
            if m.group(2).upper() != "TB520FU0001":
                leaks.append(f"serial:{m.group(2)}")
    if SSH_PRIV_RE.search(rendered):
        leaks.append("secret:ssh_or_token")
    for m in HOME_PATH_RE.finditer(rendered):
        if m.group(1) not in ("debian", "USER"):
            leaks.append(f"home_path:/home/{m.group(1)}")
    return leaks


def parse_time_arg(raw: str | None, is_end_of_day: bool = False) -> int | None:
    if raw is None:
        return None
    s = raw.strip()
    if not s:
        return None
    if s.lstrip("-").isdigit():
        return int(s)
    if len(s) == 10 and s[4] == "-" and s[7] == "-":
        dt = datetime.strptime(s, "%Y-%m-%d").replace(tzinfo=timezone.utc)
        if is_end_of_day:
            dt = dt.replace(hour=23, minute=59, second=59)
        return int(dt.timestamp())
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    dt = datetime.fromisoformat(s)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return int(dt.timestamp())


def fmt_ts(ts: int | None) -> str:
    if ts is None:
        return "n/a"
    return datetime.fromtimestamp(ts, tz=timezone.utc).strftime("%Y-%m-%d %H:%M:%SZ")


def read_safe_file(path: Path, max_bytes: int) -> str:
    if path.is_symlink():
        raise PermissionError(f"refusing symlink input file: {path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(path), flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f"input is not a regular file: {path}")
        if st.st_size > max_bytes:
            raise ValueError(f"input file {path} ({st.st_size} B) exceeds --max-file-bytes ({max_bytes} B)")
        chunks: list[bytes] = []
        rem = max_bytes + 1
        while rem > 0:
            buf = os.read(fd, min(65536, rem))
            if not buf:
                break
            chunks.append(buf)
            rem -= len(buf)
        raw = b"".join(chunks)
        if len(raw) > max_bytes:
            raise ValueError(f"input file {path} exceeds --max-file-bytes ({max_bytes} B)")
        return raw.decode("utf-8", errors="replace")
    finally:
        os.close(fd)


def write_safe_output(path: Path, text: str) -> None:
    if path.is_symlink():
        raise PermissionError(f"refusing symlink output path: {path}")
    parent = path.parent if str(path.parent) else Path(".")
    if parent.is_symlink():
        raise PermissionError(f"refusing symlink output directory: {parent}")
    parent.mkdir(parents=True, exist_ok=True)
    tmp = parent / f".{path.name}.tmp.{os.getpid()}"
    try:
        tmp.unlink()
    except FileNotFoundError:
        pass
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(tmp), flags, 0o600)
    try:
        data = text.encode("utf-8")
        view = memoryview(data)
        while view:
            n = os.write(fd, view)
            view = view[n:]
        os.fsync(fd)
    except Exception:
        os.close(fd)
        try:
            tmp.unlink()
        except OSError:
            pass
        raise
    os.close(fd)
    os.replace(tmp, path)


def safe_num(val: Any, default: float = 0.0) -> float:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return default
    f = float(val)
    return f if math.isfinite(f) else default


def safe_int(val: Any, default: int = 0) -> int:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return default
    f = float(val)
    return int(f) if math.isfinite(f) else default


def opt_counter_int(raw: str) -> int | None:
    s = raw.strip()
    if s.isdigit():
        return int(s)
    if s.lower().startswith("0x"):
        try:
            return int(s, 16)
        except ValueError:
            return None
    return None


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


def max_in_sliding_hour(timestamps: list[int]) -> int:
    if not timestamps:
        return 0
    ordered = sorted(timestamps)
    best = 0
    left = 0
    for right, ts in enumerate(ordered):
        while ts - ordered[left] > 3600:
            left += 1
        best = max(best, right - left + 1)
    return best


def extract_line_ts(line: str) -> int | None:
    m = ISO_TS_RE.search(line)
    if not m:
        return None
    try:
        return parse_time_arg(m.group(1))
    except ValueError:
        return None


def discover_from_dir(base: Path) -> dict[str, list[Path]]:
    if base.is_symlink() or not base.is_dir():
        raise ValueError(f"--dir is not a non-symlink directory: {base}")
    groups: dict[str, list[Path]] = {"telemetry": [], "ufs": [], "journal": [], "drift": []}
    for entry in sorted(base.iterdir(), key=lambda p: p.name):
        if entry.is_symlink() or not entry.is_file():
            continue
        low = entry.name.lower()
        if low.startswith("sched-telemetry-") and low.endswith(".jsonl"):
            groups["telemetry"].append(entry)
        elif "ufs-watch" in low and low.endswith((".log", ".txt")):
            groups["ufs"].append(entry)
        elif ("journal" in low or "dmesg" in low) and low.endswith((".log", ".txt")):
            groups["journal"].append(entry)
        elif "drift" in low and low.endswith((".log", ".txt")):
            groups["drift"].append(entry)
    return groups


def analyze_telemetry(
    paths: list[Path],
    max_bytes: int,
    since_ts: int | None,
    until_ts: int | None,
) -> tuple[dict[str, Any], list[int], list[dict[str, Any]]]:
    records: list[tuple[int, int, dict[str, Any]]] = []
    corrupted = 0
    seq = 0
    for p in paths:
        for raw in read_safe_file(p, max_bytes).splitlines():
            s = raw.strip()
            if not s:
                continue
            try:
                obj = json.loads(s)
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
    bat_mw: list[float] = []
    bypass_mw: list[float] = []
    anom_by_reason: Counter[str] = Counter()
    proc_stats: dict[str, dict[str, Any]] = {}
    sleep_ts_list: list[int] = []
    resume_count = 0
    paired_sleeps: list[tuple[int, int]] = []
    pending_sleep: dict[str, int] | None = None
    timeline: list[dict[str, Any]] = []

    for ts, _, rec in records:
        ev = str(rec.get("ev", ""))
        scr = safe_int(rec.get("scr"), 0)
        bypass = 1 if safe_int(rec.get("bypass"), 0) > 0 or rec.get("chg") == "bypass" else 0
        chg = "bypass" if bypass else str(rec.get("chg", "unknown"))
        if ev == "anom":
            reason = str(rec.get("reason") or "unknown")
            anom_by_reason[reason] += 1
            tops = rec.get("top") if isinstance(rec.get("top"), list) else []
            top_names: list[str] = []
            for ent in tops:
                if not isinstance(ent, dict):
                    continue
                comm = str(ent.get("comm") or "<unknown>")
                pct = max(0.0, safe_num(ent.get("pct"), 0.0))
                top_names.append(f"{comm}({pct:.1f}%)")
                ps = proc_stats.setdefault(comm, {"comm": comm, "appearances": 0, "total_pct": 0.0, "max_pct": 0.0})
                ps["appearances"] += 1
                ps["total_pct"] += pct
                ps["max_pct"] = max(ps["max_pct"], pct)
            timeline.append({
                "ts": ts,
                "time_utc": fmt_ts(ts),
                "source": "telemetry",
                "kind": f"anom:{reason}",
                "detail": f"bat_mw={safe_num(rec.get('bat_mw')):.0f} usb_mw={safe_num(rec.get('usb_mw')):.0f} top={','.join(top_names[:3]) or '-'}",
            })
            continue

        if scr == 1:
            if bypass:
                bypass_mw.append(safe_num(rec.get("usb_mw"), 0.0))
            elif chg == "discharging" and safe_num(rec.get("bat_mw"), 0.0) > 0:
                bat_mw.append(safe_num(rec.get("bat_mw"), 0.0))

        if ev == "sleep":
            sleep_ts_list.append(ts)
            pending_sleep = {"ts": ts, "uah": safe_int(rec.get("chg_uah"), -1)}
            timeline.append({"ts": ts, "time_utc": fmt_ts(ts), "source": "telemetry", "kind": "sleep", "detail": f"soc={safe_int(rec.get('soc'), -1)}%"})
        elif ev == "resume":
            resume_count += 1
            dur_note = ""
            if pending_sleep is not None:
                dur = max(0, ts - pending_sleep["ts"])
                uah_now = safe_int(rec.get("chg_uah"), -1)
                if dur > 0 and pending_sleep["uah"] >= 0 and uah_now >= 0:
                    paired_sleeps.append((dur, pending_sleep["uah"] - uah_now))
                dur_note = f" (slept {dur}s)"
                pending_sleep = None
            timeline.append({"ts": ts, "time_utc": fmt_ts(ts), "source": "telemetry", "kind": "resume", "detail": f"soc={safe_int(rec.get('soc'), -1)}%{dur_note}"})
        elif ev == "boot":
            pending_sleep = None
            timeline.append({"ts": ts, "time_utc": fmt_ts(ts), "source": "telemetry", "kind": "boot", "detail": "daemon started"})

    top_procs = sorted(
        (
            {
                "comm": v["comm"],
                "appearances": v["appearances"],
                "total_pct": round(v["total_pct"], 1),
                "max_pct": round(v["max_pct"], 1),
            }
            for v in proc_stats.values()
        ),
        key=lambda x: (-x["appearances"], -x["total_pct"], x["comm"]),
    )[:5]

    tot_sleep_s = sum(d for d, _ in paired_sleeps)
    tot_sleep_uah = sum(u for _, u in paired_sleeps)
    sleep_mah_h = round((tot_sleep_uah / 1000.0) / (tot_sleep_s / 3600.0), 2) if tot_sleep_s > 0 else None

    summary = {
        "files_loaded": len(paths),
        "valid_records": len(records),
        "corrupted_lines": corrupted,
        "telemetry_sleeps": len(sleep_ts_list),
        "telemetry_resumes": resume_count,
        "sleep_avg_mah_per_h": sleep_mah_h,
        "screen_on_bat_discharging_mw": summary_stats(bat_mw),
        "screen_on_bypass_usb_mw": summary_stats(bypass_mw),
        "anomalies_by_reason": dict(anom_by_reason),
        "top_processes": top_procs,
    }
    return summary, sleep_ts_list, timeline


def analyze_ufs_and_kernel_logs(
    ufs_paths: list[Path],
    journal_paths: list[Path],
    max_bytes: int,
    since_ts: int | None,
    until_ts: int | None,
    telemetry_sleep_ts: list[int],
) -> tuple[dict[str, Any], list[str], list[dict[str, Any]]]:
    ufs_resumes = 0
    ufs_Explicit_fails = 0
    readonly_root = False
    kmsg_overruns = 0
    alarmtimer_ebusy = 0
    ioerr_vals: list[int] = []
    hreset_vals: list[int] = []
    lureset_vals: list[int] = []
    lfail_vals: list[int] = []
    sfail_vals: list[int] = []
    log_sleep_ts: list[int] = []

    kw_counts: Counter[str] = Counter()
    kw_first_seen: dict[str, str] = {}
    journal_highlights: list[str] = []
    timeline: list[dict[str, Any]] = []

    def record_kw(key: str, stamp: str) -> None:
        kw_counts[key] += 1
        kw_first_seen.setdefault(key, stamp)

    for p in ufs_paths:
        for raw in read_safe_file(p, max_bytes).splitlines():
            line = raw.strip()
            if not line:
                continue
            lts = extract_line_ts(line)
            if lts is not None:
                if since_ts is not None and lts < since_ts:
                    continue
                if until_ts is not None and lts > until_ts:
                    continue
            m_st = UFS_STATE_RE.match(line)
            if m_st:
                label, up_s, link_st, root_st, ioe, hr, lr, lf, _ok, sfail, last_fail = m_st.groups()
                stamp = f"up={up_s}s"
                if label.startswith("resume"):
                    ufs_resumes += 1
                if root_st == "RO":
                    readonly_root = True
                    record_kw("readonly_root", stamp)
                if link_st not in ("ACTIVE", "HIBERN8", "?"):
                    record_kw("ufs_bad_link_state", stamp)
                for dst_list, raw_v in (
                    (ioerr_vals, ioe),
                    (hreset_vals, hr),
                    (lureset_vals, lr),
                    (lfail_vals, lf),
                    (sfail_vals, sfail),
                ):
                    iv = opt_counter_int(raw_v)
                    if iv is not None:
                        dst_list.append(iv)
                if "alarmtimer" in last_fail.lower() and "-16" in last_fail:
                    alarmtimer_ebusy += 1
                    record_kw("alarmtimer_ebusy", stamp)
                continue

            if line.startswith("FAIL after resume") or line.startswith("FAIL while awake"):
                ufs_Explicit_fails += 1
                record_kw("ufs_watch_fail", fmt_ts(lts) if lts else line[:40])
                timeline.append({
                    "ts": lts,
                    "time_utc": fmt_ts(lts) if lts else "monotonic",
                    "source": "ufs-watch",
                    "kind": "ufs_fail",
                    "detail": line[:160],
                })
                continue

            if "kmsg overrun" in line:
                kmsg_overruns += 1
                record_kw("kmsg_overrun", fmt_ts(lts) if lts else "kmsg")
            if "alarmtimer" in line and ("-16" in line or "EBUSY" in line):
                alarmtimer_ebusy += 1
                record_kw("alarmtimer_ebusy", fmt_ts(lts) if lts else "kmsg")
                if lts is not None:
                    timeline.append({
                        "ts": lts,
                        "time_utc": fmt_ts(lts),
                        "source": "ufs-watch",
                        "kind": "alarmtimer_-16",
                        "detail": line[:160],
                    })
            low = line.lower()
            if "dme link startup" in low or "ufshcd" in low and ("err" in low or "abort" in low or "timeout" in low):
                record_kw("ufs_error", fmt_ts(lts) if lts else "kmsg")
            if "remounting filesystem read-only" in low or "readonly" in low and ("btrfs" in low or "f2fs" in low):
                readonly_root = True
                record_kw("readonly_root", fmt_ts(lts) if lts else "kmsg")
            if "thermal" in low and ("critical" in low or "trip" in low or "throttl" in low):
                record_kw("thermal_alert", fmt_ts(lts) if lts else "kmsg")
            if "qrtr" in low and ("err" in low or "fail" in low or "drop" in low):
                record_kw("qrtr_error", fmt_ts(lts) if lts else "kmsg")

    crit_re = re.compile(r"(?i)\b(?:FAILED|ERROR|panic|Out of memory|oom-kill|segfault|ufshcd.*(?:err|timeout)|alarmtimer.*-16)\b")
    for p in journal_paths:
        for raw in read_safe_file(p, max_bytes).splitlines():
            line = raw.strip()
            if not line:
                continue
            lts = extract_line_ts(line)
            if lts is not None:
                if since_ts is not None and lts < since_ts:
                    continue
                if until_ts is not None and lts > until_ts:
                    continue
            if "PM: suspend entry" in line or "Entering sleep state" in line:
                if lts is not None:
                    log_sleep_ts.append(lts)
            if "alarmtimer" in line and ("-16" in line or "EBUSY" in line):
                alarmtimer_ebusy += 1
                record_kw("alarmtimer_ebusy", fmt_ts(lts) if lts else "journal")
            low = line.lower()
            if "remounting filesystem read-only" in low:
                readonly_root = True
                record_kw("readonly_root", fmt_ts(lts) if lts else "journal")
            if "thermal" in low and ("critical" in low or "trip" in low):
                record_kw("thermal_alert", fmt_ts(lts) if lts else "journal")
            if "qrtr" in low and ("err" in low or "fail" in low):
                record_kw("qrtr_error", fmt_ts(lts) if lts else "journal")
            if crit_re.search(line) and len(journal_highlights) < MAX_HIGHLIGHTS:
                journal_highlights.append(line[:220])
                if lts is not None:
                    timeline.append({
                        "ts": lts,
                        "time_utc": fmt_ts(lts),
                        "source": "journal",
                        "kind": "kernel/service",
                        "detail": line[:160],
                    })

    def delta(vals: list[int]) -> int:
        return (max(vals) - min(vals)) if len(vals) >= 2 else (vals[0] if vals else 0)

    peak_tel_h = max_in_sliding_hour(telemetry_sleep_ts)
    peak_log_h = max_in_sliding_hour(log_sleep_ts)
    peak_hourly = max(peak_tel_h, peak_log_h, ufs_resumes if (not telemetry_sleep_ts and not log_sleep_ts and ufs_resumes >= STORM_HOURLY_SLEEPS) else 0)
    sfail_delta = delta(sfail_vals)

    storm_reasons: list[str] = []
    if peak_hourly >= STORM_HOURLY_SLEEPS:
        storm_reasons.append(f"peak_hourly_sleeps={peak_hourly} (>={STORM_HOURLY_SLEEPS}/h)")
    if alarmtimer_ebusy >= STORM_ALARMTIMER_EBUSY:
        storm_reasons.append(f"alarmtimer_ebusy={alarmtimer_ebusy} (>={STORM_ALARMTIMER_EBUSY})")
    if sfail_delta >= 5:
        storm_reasons.append(f"suspend_fail_delta={sfail_delta} (>=5)")

    ufs_summary = {
        "ufs_files_loaded": len(ufs_paths),
        "journal_files_loaded": len(journal_paths),
        "ufs_watch_resumes": ufs_resumes,
        "total_observed_wakeups": max(ufs_resumes, len(telemetry_sleep_ts), len(log_sleep_ts)),
        "peak_sleeps_per_hour": peak_hourly,
        "suspend_storm_detected": bool(storm_reasons),
        "storm_reasons": storm_reasons,
        "alarmtimer_ebusy_count": alarmtimer_ebusy,
        "ioerr_delta": delta(ioerr_vals),
        "host_reset_delta": delta(hreset_vals),
        "lu_reset_delta": delta(lureset_vals),
        "link_fail_delta": delta(lfail_vals),
        "suspend_fail_delta": sfail_delta,
        "ufs_watch_fail_events": ufs_Explicit_fails,
        "kmsg_overruns": kmsg_overruns,
        "readonly_root_detected": readonly_root,
        "keyword_counts": dict(kw_counts),
        "keyword_first_seen": kw_first_seen,
    }
    return ufs_summary, journal_highlights, timeline


def analyze_drift_logs(drift_paths: list[Path], max_bytes: int) -> dict[str, Any]:
    drift_items: list[str] = []
    overall_result = "not_provided"
    for p in drift_paths:
        for raw in read_safe_file(p, max_bytes).splitlines():
            s = raw.strip()
            if not s:
                continue
            if s.startswith("=== RESULT:") and s.endswith("==="):
                overall_result = s.strip("= ").removeprefix("RESULT:").strip()
            elif (s.startswith("DRIFT:") or s.startswith("MISSING on tablet:") or s.startswith("WARN:")) and len(drift_items) < MAX_HIGHLIGHTS:
                drift_items.append(s[:200])
    return {
        "files_loaded": len(drift_paths),
        "result": overall_result,
        "drift_count": len(drift_items),
        "items": drift_items,
    }


def render_markdown(report: dict[str, Any]) -> str:
    ufs = report["ufs_health"]
    pwr = report["power_sched"]
    svc = report["service_drift"]
    red = report["redaction"]
    lines: list[str] = [
        "# TB520FU Offline Diagnostic & Redacted Summary",
        "",
        "## 1. 休眠风暴与 UFS 链路健康摘要",
        "",
        f"- **高频休眠风暴判定**：{'ALERT — ' + '; '.join(ufs['storm_reasons']) if ufs['suspend_storm_detected'] else 'OK（未检出高频休眠风暴）'}",
        f"- **唤醒/休眠统计**：总观测唤醒 {ufs['total_observed_wakeups']} 次（`ufs-watch` 恢复 {ufs['ufs_watch_resumes']} 次，遥测休眠 {pwr['telemetry_sleeps']} 次），单小时峰值 {ufs['peak_sleeps_per_hour']} 次",
        f"- **UFS 与挂起错误计数**：`ioerr` 增量 {ufs['ioerr_delta']}，`host_reset` 增量 {ufs['host_reset_delta']}，`lu_reset` 增量 {ufs['lu_reset_delta']}，`link_fail` 增量 {ufs['link_fail_delta']}，`alarmtimer -16` {ufs['alarmtimer_ebusy_count']} 次，`kmsg overrun` {ufs['kmsg_overruns']} 次，根分区只读 `RO`={'YES' if ufs['readonly_root_detected'] else 'no'}",
        "",
        "## 2. 功耗与调度异常归因",
        "",
    ]
    bat = pwr["screen_on_bat_discharging_mw"]
    usb = pwr["screen_on_bypass_usb_mw"]
    sleep_rate = f"{pwr['sleep_avg_mah_per_h']} mAh/h" if pwr["sleep_avg_mah_per_h"] is not None else "n/a"
    lines.extend([
        f"- **遥测记录**：加载 {pwr['files_loaded']} 份文件，有效记录 {pwr['valid_records']} 条（损坏/截断容错 {pwr['corrupted_lines']} 行），深睡均速 {sleep_rate}",
        f"- **亮屏放电 `bat_mw`**：均值 {bat['avg']} mW / P50 {bat['p50']} mW / P90 {bat['p90']} mW / 峰值 {bat['max']} mW (n={bat['samples']})",
        f"- **亮屏旁路 `usb_mw`**：均值 {usb['avg']} mW / P50 {usb['p50']} mW / P90 {usb['p90']} mW / 峰值 {usb['max']} mW (n={usb['samples']})",
        "",
        "| 异常进程 (`comm`) | 出现次数 | 累计 CPU% | 峰值 CPU% |",
        "| :--- | :--- | :--- | :--- |",
    ])
    if pwr["top_processes"]:
        for proc in pwr["top_processes"]:
            lines.append(f"| `{proc['comm']}` | {proc['appearances']} | {proc['total_pct']} | {proc['max_pct']} |")
    else:
        lines.append("| - | 0 | 0.0 | 0.0 |")

    lines.extend([
        "",
        "## 3. 服务异常与配置漂移摘要",
        "",
        f"- **`check-drift` 结论**：{svc['drift']['result']}（漂移/告警项 {svc['drift']['drift_count']} 条）",
    ])
    for item in svc["drift"]["items"]:
        lines.append(f"  - `{item}`")
    if svc["journal_highlights"]:
        lines.append(f"- **`journal`/`dmesg` 关键错误摘录（前 {len(svc['journal_highlights'])} 条）**：")
        for hl in svc["journal_highlights"]:
            lines.append(f"  - `{hl}`")

    lines.extend([
        "",
        "## 4. 跨源关键事件时间线",
        "",
        "| 时间 (UTC) | 来源 | 事件类型 | 详情 |",
        "| :--- | :--- | :--- | :--- |",
    ])
    if report["timeline"]:
        for ev in report["timeline"]:
            safe_detail = str(ev["detail"]).replace("|", "\\|").replace("\r", " ").replace("\n", " ")
            lines.append(f"| {ev['time_utc']} | `{ev['source']}` | `{ev['kind']}` | {safe_detail} |")
    else:
        lines.append("| n/a | - | - | 无带时间戳的关键事件 |")

    lines.extend([
        "",
        "## 5. 自动脱敏统计",
        "",
        f"- **脱敏状态**：{'已启用' if red['enabled'] else '已关闭 (`--no-redact`)'}（替换计数：{json.dumps(red['replacements'], ensure_ascii=False)}）",
    ])
    return "\n".join(lines) + "\n"


def build_arg_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Offline diagnostic aggregator and automatic privacy redactor for TB520FU logs."
    )
    ap.add_argument("--dir", type=Path, default=None, help="Directory to auto-discover telemetry/ufs/journal/drift logs")
    ap.add_argument("--telemetry", type=Path, nargs="*", default=[], help="Explicit sched-telemetry-*.jsonl path(s)")
    ap.add_argument("--ufs-log", type=Path, nargs="*", default=[], help="Explicit ufs-watch.log path(s)")
    ap.add_argument("--journal", type=Path, nargs="*", default=[], help="Explicit journalctl/dmesg text log path(s)")
    ap.add_argument("--drift", type=Path, nargs="*", default=[], help="Explicit check-drift.sh output path(s)")
    ap.add_argument("--since", default=None, help="Start filter (Unix seconds, YYYY-MM-DD, or ISO-8601)")
    ap.add_argument("--until", default=None, help="End filter (Unix seconds, YYYY-MM-DD, or ISO-8601)")
    ap.add_argument("--format", choices=("md", "json"), default="md", help="Output format (default: md)")
    ap.add_argument("--output", type=Path, default=None, help="Write report atomically (0600) instead of stdout")
    ap.add_argument("--no-redact", action="store_true", help="Disable automatic privacy redaction")
    ap.add_argument("--strict-redact", action="store_true", help="Run second-pass leak verification and fail non-zero if any private pattern remains")
    ap.add_argument("--max-file-bytes", type=int, default=DEFAULT_MAX_FILE_BYTES, help="Per-file size ceiling in bytes (default: 32 MiB)")
    return ap


def main(argv: list[str] | None = None) -> int:
    ap = build_arg_parser()
    args = ap.parse_args(argv)
    if args.max_file_bytes <= 0:
        print("error: --max-file-bytes must be positive", file=sys.stderr)
        return 2

    try:
        since_ts = parse_time_arg(args.since, is_end_of_day=False)
        until_ts = parse_time_arg(args.until, is_end_of_day=True)
        discovered = discover_from_dir(args.dir) if args.dir is not None else {"telemetry": [], "ufs": [], "journal": [], "drift": []}

        def dedup(seq: Iterable[Path]) -> list[Path]:
            out: list[Path] = []
            seen: set[str] = set()
            for p in seq:
                if p.is_symlink():
                    raise PermissionError(f"refusing symlink input file: {p}")
                if not p.exists():
                    raise FileNotFoundError(f"input file does not exist: {p}")
                key = os.path.abspath(str(p))
                if key not in seen:
                    seen.add(key)
                    out.append(p)
            return out

        tel_paths = dedup([*discovered["telemetry"], *args.telemetry])
        ufs_paths = dedup([*discovered["ufs"], *args.ufs_log])
        jrn_paths = dedup([*discovered["journal"], *args.journal])
        drf_paths = dedup([*discovered["drift"], *args.drift])

        if not (tel_paths or ufs_paths or jrn_paths or drf_paths):
            print("error: no input diagnostic files provided or discovered", file=sys.stderr)
            return 2

        pwr_summary, tel_sleep_ts, tel_tl = analyze_telemetry(tel_paths, args.max_file_bytes, since_ts, until_ts)
        ufs_summary, jrn_hl, ufs_tl = analyze_ufs_and_kernel_logs(
            ufs_paths, jrn_paths, args.max_file_bytes, since_ts, until_ts, tel_sleep_ts
        )
        drift_summary = analyze_drift_logs(drf_paths, args.max_file_bytes)
    except (OSError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    merged_tl = tel_tl + ufs_tl
    merged_tl.sort(key=lambda item: (0 if item["ts"] is not None else 1, item["ts"] or 0))
    merged_tl = merged_tl[:MAX_TIMELINE_EVENTS]

    redactor = Redactor(enabled=not args.no_redact)
    raw_report: dict[str, Any] = {
        "ufs_health": ufs_summary,
        "power_sched": pwr_summary,
        "service_drift": {
            "drift": drift_summary,
            "journal_highlights": jrn_hl,
        },
        "timeline": merged_tl,
        "redaction": {
            "enabled": not args.no_redact,
            "replacements": {},
        },
    }
    clean_report = redactor.scrub_obj(raw_report)
    clean_report["redaction"]["replacements"] = dict(redactor.counts)

    if args.format == "json":
        rendered = redactor.scrub_text(json.dumps(clean_report, ensure_ascii=False, indent=2)) + "\n"
    else:
        rendered = redactor.scrub_text(render_markdown(clean_report))

    if args.strict_redact:
        leaks = strict_redact_audit(rendered)
        if leaks:
            print(f"strict-redact audit failed; residual sensitive patterns: {leaks}", file=sys.stderr)
            return 3

    try:
        if args.output is not None:
            write_safe_output(args.output, rendered)
        else:
            sys.stdout.write(rendered)
    except OSError as exc:
        print(f"error writing output: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
