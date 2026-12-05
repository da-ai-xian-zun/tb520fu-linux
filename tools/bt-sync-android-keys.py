#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Sync BLE bonding keys (LTK / IRK) from Android `/data/misc/bluedroid/bt_config.conf`
into Linux BlueZ `/var/lib/bluetooth/<adapter>/<device>/info` so Android & Linux dual-boot
share the exact same BLE pairing (e.g. the Lenovo Tab Pen Pro and BLE earbuds).
Both systems must use the same Bluetooth address (see device.conf.example); the adapter
is taken from the [Adapter] Address in bt_config.conf, else the only one BlueZ knows.

Usage:
  1. In Android (via root adb):
       adb shell su -c 'cat /data/misc/bluedroid/bt_config.conf' > /tmp/bt_config.conf
  2. Copy `/tmp/bt_config.conf` to Debian and run as root:
       sudo python3 bt-sync-android-keys.py /tmp/bt_config.conf [MAC ...]
"""

import os
import re
import subprocess
import sys

BLUEZ_DIR = "/var/lib/bluetooth"
MAC_RE = re.compile(r"^([0-9A-F]{2}:){5}[0-9A-F]{2}$")
MAX_CONFIG_BYTES = 4 * 1024 * 1024
MAX_INFO_BYTES = 1024 * 1024


def _read_regular_nofollow(path: str, max_bytes: int) -> str:
    if os.path.islink(path):
        raise PermissionError(f"refusing symlink: {path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not os.path.samestat(st, os.lstat(path)) or (st.st_mode & 0o170000) != 0o100000:
            raise ValueError(f"not a regular non-symlink file: {path}")
        if st.st_size > max_bytes:
            raise ValueError(f"file exceeds {max_bytes} byte limit: {path}")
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
            raise ValueError(f"file exceeds {max_bytes} byte limit: {path}")
        return raw.decode("utf-8", errors="replace")
    finally:
        os.close(fd)


def _atomic_write_0600(dst_path: str, content: bytes) -> None:
    if os.path.islink(dst_path):
        raise PermissionError(f"refusing to overwrite symlink: {dst_path}")
    parent = os.path.dirname(dst_path) or "."
    if os.path.islink(parent):
        raise PermissionError(f"refusing symlink parent directory: {parent}")
    tmp_path = f"{dst_path}.tmp.{os.getpid()}"
    try:
        os.unlink(tmp_path)
    except FileNotFoundError:
        pass
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp_path, flags, 0o600)
    try:
        os.fchmod(fd, 0o600)
        view = memoryview(content)
        while view:
            written = os.write(fd, view)
            view = view[written:]
        os.fsync(fd)
    except Exception:
        os.close(fd)
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise
    os.close(fd)
    os.replace(tmp_path, dst_path)


def _decode_fixed_hex(raw: str, hex_len: int) -> bytes | None:
    s = raw.strip()
    if len(s) < hex_len:
        return None
    head = s[:hex_len]
    if any(c.isspace() for c in head):
        return None
    try:
        return bytes.fromhex(head)
    except ValueError:
        return None


def adapter_dir(cfg: dict[str, dict[str, str]], bluez_root: str | None = None) -> str:
    """BlueZ storage directory of the adapter these keys belong to."""
    root = bluez_root if bluez_root is not None else os.environ.get("TB520FU_BLUEZ_DIR", BLUEZ_DIR)
    if os.path.islink(root) or not os.path.isdir(root):
        raise SystemExit(f"invalid or symlink BlueZ directory: {root}")
    addr = cfg.get("ADAPTER", {}).get("Address", "").upper()
    cand = os.path.join(root, addr) if MAC_RE.match(addr) else ""
    if cand and not os.path.islink(cand) and os.path.isdir(cand):
        return cand
    known = [
        d for d in sorted(os.listdir(root))
        if MAC_RE.match(d) and not os.path.islink(os.path.join(root, d)) and os.path.isdir(os.path.join(root, d))
    ]
    if len(known) == 1:
        if addr and addr != known[0]:
            print(f"warning: Android adapter {addr} differs from BlueZ adapter {known[0]};"
                  " the pairings will not match", file=sys.stderr)
        return os.path.join(root, known[0])
    raise SystemExit(f"cannot tell which adapter in {root} to use: {known}")


def parse_bt_config(path: str) -> dict[str, dict[str, str]]:
    text = _read_regular_nofollow(path, MAX_CONFIG_BYTES)
    sections: dict[str, dict[str, str]] = {}
    cur: str | None = None
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or line.startswith(";"):
            continue
        if line.startswith("[") and line.endswith("]"):
            cur = line[1:-1].strip().upper()
            sections.setdefault(cur, {})
        elif cur is not None and "=" in line:
            k, v = line.split("=", 1)
            sections[cur][k.strip()] = v.strip()
    return sections


def update_bluez_info(info_path: str, props: dict[str, str]) -> bool:
    penc = _decode_fixed_hex(props.get("LE_KEY_PENC", ""), 56)
    if penc is None:
        return False
    ltk_hex = penc[0:16].hex().upper()
    rand_u64 = int.from_bytes(penc[16:24], "little")
    ediv_u16 = int.from_bytes(penc[24:26], "little")
    sec_level = penc[26]
    key_size = penc[27]
    if key_size < 7 or key_size > 16:
        print(f"warning: invalid LE EncSize {key_size} for {info_path}, skipping", file=sys.stderr)
        return False
    auth = 1 if sec_level >= 2 else 0

    pid_raw = props.get("LE_KEY_PID", "")
    pid_bytes = _decode_fixed_hex(pid_raw, 32) if pid_raw else None
    if pid_raw and pid_bytes is None:
        print(f"warning: ignoring malformed LE_KEY_PID for {info_path}", file=sys.stderr)
    irk_hex = pid_bytes.hex().upper() if pid_bytes is not None else None

    lenc_raw = props.get("LE_KEY_LENC", "")
    lenc_bytes = _decode_fixed_hex(lenc_raw, 32) if lenc_raw else None
    if lenc_raw and lenc_bytes is None:
        print(f"warning: ignoring malformed LE_KEY_LENC for {info_path}", file=sys.stderr)
    lltk_hex = lenc_bytes.hex().upper() if lenc_bytes is not None else None

    peer_dir = os.path.dirname(info_path)
    if os.path.islink(peer_dir):
        raise PermissionError(f"refusing symlink peer directory: {peer_dir}")
    orig_text = _read_regular_nofollow(info_path, MAX_INFO_BYTES)
    os.chmod(peer_dir, 0o700)
    _atomic_write_0600(info_path + ".bak", orig_text.encode("utf-8"))
    lines = orig_text.splitlines()

    ltk_kv = [
        ("Key", ltk_hex),
        ("Authenticated", str(auth)),
        ("EncSize", str(key_size)),
        ("EDiv", str(ediv_u16)),
        ("Rand", str(rand_u64)),
    ]
    out: list[str] = []
    sec = ""
    has_ltk = False
    seen_ltk: set[str] = set()

    def flush_missing_ltk() -> None:
        for k, v in ltk_kv:
            if k not in seen_ltk:
                out.append(f"{k}={v}")
                seen_ltk.add(k)

    for line in lines:
        if line.startswith("["):
            if sec == "[LongTermKey]":
                flush_missing_ltk()
            sec = line.strip()
            out.append(line)
            if sec == "[LongTermKey]":
                has_ltk = True
        elif sec == "[LongTermKey]":
            if line.startswith("Key="):
                out.append(f"Key={ltk_hex}"); seen_ltk.add("Key")
            elif line.startswith("Authenticated="):
                out.append(f"Authenticated={auth}"); seen_ltk.add("Authenticated")
            elif line.startswith("EncSize="):
                out.append(f"EncSize={key_size}"); seen_ltk.add("EncSize")
            elif line.startswith("EDiv="):
                out.append(f"EDiv={ediv_u16}"); seen_ltk.add("EDiv")
            elif line.startswith("Rand="):
                out.append(f"Rand={rand_u64}"); seen_ltk.add("Rand")
            else:
                out.append(line)
        elif sec == "[IdentityResolvingKey]" and irk_hex and line.startswith("Key="):
            out.append(f"Key={irk_hex}")
        elif sec in ("[PeripheralLongTermKey]", "[SlaveLongTermKey]") and lltk_hex and line.startswith("Key="):
            out.append(f"Key={lltk_hex}")
        else:
            out.append(line)

    if sec == "[LongTermKey]":
        flush_missing_ltk()
    if not has_ltk:
        out.extend(["", "[LongTermKey]"] + [f"{k}={v}" for k, v in ltk_kv])

    _atomic_write_0600(info_path, ("\n".join(out) + "\n").encode("utf-8"))
    return True


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if not args:
        print(__doc__.strip(), file=sys.stderr)
        return 1
    try:
        cfg = parse_bt_config(args[0])
    except (OSError, ValueError) as exc:
        print(f"error reading bt_config: {exc}", file=sys.stderr)
        return 1

    targets: set[str] = set()
    for raw_mac in args[1:]:
        up = raw_mac.strip().upper()
        if not MAC_RE.match(up):
            print(f"invalid target MAC address: {raw_mac}", file=sys.stderr)
            return 1
        targets.add(up)

    adapter = adapter_dir(cfg)
    matched: list[str] = []
    for mac, props in cfg.items():
        if not MAC_RE.match(mac) or (targets and mac not in targets):
            continue
        peer_dir = os.path.join(adapter, mac)
        info_path = os.path.join(peer_dir, "info")
        if (
            not os.path.islink(peer_dir)
            and not os.path.islink(info_path)
            and os.path.isfile(info_path)
            and "LE_KEY_PENC" in props
        ):
            matched.append(mac)

    if not matched:
        print("No matching paired LE devices with existing BlueZ info found.", file=sys.stderr)
        return 1

    no_sys = os.environ.get("TB520FU_BT_NO_SYSTEMCTL") == "1"
    if not no_sys:
        subprocess.run(["systemctl", "stop", "bluetooth"], check=True)
    synced = 0
    try:
        for mac in matched:
            info_path = os.path.join(adapter, mac, "info")
            try:
                if update_bluez_info(info_path, cfg[mac]):
                    synced += 1
                    print(f"Synced BLE keys for {mac} ({cfg[mac].get('Name', '?')})")
            except (OSError, ValueError) as exc:
                print(f"warning: failed to sync {mac}: {exc}", file=sys.stderr)
    finally:
        if not no_sys:
            subprocess.run(["systemctl", "start", "bluetooth"], check=True)
    return 0 if synced > 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
