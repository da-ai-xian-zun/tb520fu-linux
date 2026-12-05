#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline unit and security invariant tests for desktop-rust outer scripts, units, and addon."""

import configparser
import importlib.util
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
DESKTOP_ROOT = SCRIPTS_DIR.parent


def _exec_temp_dir() -> tempfile.TemporaryDirectory:
    """Return a TemporaryDirectory on a filesystem without noexec so mock scripts/binaries run."""
    candidates = [None, str(DESKTOP_ROOT.parent)]
    for base in candidates:
        td = tempfile.TemporaryDirectory(dir=base)
        probe = Path(td.name) / "probe.sh"
        try:
            probe.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            probe.chmod(0o755)
            r = subprocess.run([str(probe)], capture_output=True)
            probe.unlink(missing_ok=True)
            if r.returncode == 0:
                return td
        except OSError:
            pass
        td.cleanup()
    return tempfile.TemporaryDirectory()


def _load_perf_agg():
    spec = importlib.util.spec_from_file_location("perf_agg", SCRIPTS_DIR / "perf-agg.py")
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["perf_agg"] = mod
    spec.loader.exec_module(mod)
    return mod


PERF_AGG = _load_perf_agg()


class TestShellStaticSyntax(unittest.TestCase):
    def test_bash_and_posix_sh_syntax_clean(self) -> None:
        bash_scripts = [
            DESKTOP_ROOT / "install-on-tablet.sh",
            SCRIPTS_DIR / "perf-run.sh",
            SCRIPTS_DIR / "aarch64-linker.sh",
        ]
        sh_scripts = [
            DESKTOP_ROOT / "greetd" / "tb520fu-greeter-session",
            DESKTOP_ROOT / "greetd" / "tb520fu-user-session",
        ]
        for path in bash_scripts:
            self.assertTrue(path.is_file(), f"missing {path}")
            res = subprocess.run(["bash", "-n", str(path)], capture_output=True, text=True)
            self.assertEqual(res.returncode, 0, f"bash -n failed for {path}: {res.stderr}")
        for path in sh_scripts:
            self.assertTrue(path.is_file(), f"missing {path}")
            res = subprocess.run(["sh", "-n", str(path)], capture_output=True, text=True)
            self.assertEqual(res.returncode, 0, f"sh -n failed for {path}: {res.stderr}")


class TestPerfAgg(unittest.TestCase):
    def test_multi_frame_and_gauges_cli_pipe(self) -> None:
        sample_log = """gpu governor during run: simple_ondemand cur_freq=440000000
perf: present[3]         n=100  avg=6.0ms max=18.2ms  >8.3ms:12 >16.7ms:2
perf: present[3]         n=100  avg=8.0ms max=24.5ms  >8.3ms:28 >16.7ms:4
perf: instances[3]       n=50   avg=120 max=180
perf: instances[3]       n=50   avg=140 max=210
restored: shell=active locked=no (was no)
"""
        proc = subprocess.run(
            [sys.executable, "-I", str(SCRIPTS_DIR / "perf-agg.py")],
            input=sample_log,
            capture_output=True,
            text=True,
            check=True,
        )
        lines = proc.stdout.strip().splitlines()
        self.assertEqual(lines[0], "gpu governor during run: simple_ondemand cur_freq=440000000")
        self.assertEqual(lines[1], "restored: shell=active locked=no (was no)")
        self.assertIn("present[3]", proc.stdout)
        self.assertRegex(proc.stdout, r"present\[3\]\s+200\s+7\.0\s+24\.5\s+40\s+6")
        self.assertRegex(proc.stdout, r"instances\[3\]\s+100\s+avg=130 max=210")

    def test_empty_zero_count_and_malformed_lines(self) -> None:
        empty_res = PERF_AGG.aggregate_lines([])
        self.assertEqual(empty_res.spans, {})
        self.assertEqual(empty_res.gauges, {})
        self.assertEqual(empty_res.bad_lines, 0)
        rendered_empty = PERF_AGG.format_report(empty_res)
        self.assertEqual(len(rendered_empty.splitlines()), 1)

        dirty_lines = [
            "perf: zero_span n=0 avg=0.0ms max=0.0ms >8.3ms:0 >16.7ms:0\n",
            "perf: zero_gauge n=0 avg=0 max=0\n",
            "perf: bad_dots n=5 avg=1.2.3ms max=4.0ms >8.3ms:0 >16.7ms:0\n",
            "perf: bad_nan n=5 avg=nanms max=4.0ms >8.3ms:0 >16.7ms:0\n",
            "perf: bad_inf frame=infms\n",
            "perf: bad_neg frame=-2.5ms\n",
            "perf: truncated garbage\n",
            "normal log line\n",
        ]
        res = PERF_AGG.aggregate_lines(dirty_lines)
        self.assertEqual(res.spans, {})
        self.assertEqual(res.gauges, {})
        self.assertEqual(res.bad_lines, 5)
        self.assertEqual(res.passthrough, ["normal log line"])
        _ = PERF_AGG.format_report(res, show_percentiles=True)

    def test_single_frame_and_percentile_precision(self) -> None:
        self.assertEqual(PERF_AGG.compute_percentiles([]), (0.0, 0.0, 0.0))
        self.assertEqual(PERF_AGG.compute_percentiles([11.25]), (11.25, 11.25, 11.25))

        ramp = [float(i) for i in range(1, 101)]
        p50, p95, p99 = PERF_AGG.compute_percentiles(ramp)
        self.assertAlmostEqual(p50, 50.5, places=6)
        self.assertAlmostEqual(p95, 95.05, places=6)
        self.assertAlmostEqual(p99, 99.01, places=6)

        single_res = PERF_AGG.aggregate_lines(["perf: draw[1] frame=9.0ms\n"])
        self.assertTrue(single_res.has_raw_samples)
        s_acc = single_res.spans["draw[1]"]
        self.assertEqual((s_acc.n, s_acc.over_120, s_acc.over_60), (1, 1, 0))
        table_single = PERF_AGG.format_report(single_res)
        self.assertIn("p50 ms", table_single)
        self.assertRegex(
            table_single,
            r"draw\[1\]\s+1\s+9\.0\s+9\.0\s+9\.0\s+9\.0\s+9\.0\s+1\s+0",
        )

        raw_frames = [f"perf: frame_dt {v:.1f}ms\n" for v in [4.0, 6.0, 8.0, 10.0, 20.0]]
        multi_res = PERF_AGG.aggregate_lines(raw_frames)
        f_acc = multi_res.spans["frame_dt"]
        self.assertEqual((f_acc.n, f_acc.over_120, f_acc.over_60), (5, 2, 1))
        mp50, mp95, mp99 = PERF_AGG.compute_percentiles(f_acc.samples)
        self.assertAlmostEqual(mp50, 8.0, places=6)
        self.assertAlmostEqual(mp95, 18.0, places=6)
        self.assertAlmostEqual(mp99, 19.6, places=6)


class TestAarch64LinkerAndOuterScripts(unittest.TestCase):
    def test_linker_passthrough_spaced_paths_and_stub_permissions(self) -> None:
        with _exec_temp_dir() as td:
            root = Path(td) / "workspace with spaces"
            scripts = root / "scripts"
            sysroot = root / "arm64 sysroot" / "lib"
            runtime = root / "runtime dir"
            mock_bin = root / "mock bin"
            for d in (scripts, sysroot, runtime, mock_bin):
                d.mkdir(parents=True, exist_ok=True)

            linker_copy = scripts / "aarch64-linker.sh"
            shutil.copy2(SCRIPTS_DIR / "aarch64-linker.sh", linker_copy)
            linker_copy.chmod(0o755)
            (sysroot / "Scrt1.o").write_bytes(b"stub-crt")

            log_file = root / "gcc_invocations.log"
            mock_gcc = mock_bin / "mock-aarch64-gcc"
            mock_gcc.write_text(
                "#!/usr/bin/env bash\n"
                "set -euo pipefail\n"
                f"printf 'CALL:' >> '{log_file}'\n"
                "prev=''\n"
                "out=''\n"
                'for a in "$@"; do\n'
                f'  printf "<%s>" "$a" >> \'{log_file}\'\n'
                '  if [[ "$prev" == "-o" ]]; then out="$a"; fi\n'
                '  prev="$a"\n'
                "done\n"
                f"printf '\\n' >> '{log_file}'\n"
                'if [[ -n "$out" ]]; then printf "ELF" > "$out"; fi\n',
                encoding="utf-8",
            )
            mock_gcc.chmod(0o755)

            env = os.environ.copy()
            env["TB520FU_AARCH64_GCC"] = str(mock_gcc)
            env["TB520FU_ARM64_SYSROOT_LIB"] = str(sysroot)
            env["XDG_RUNTIME_DIR"] = str(runtime)

            out_bin = root / "out dir" / "my target bin"
            out_bin.parent.mkdir(parents=True, exist_ok=True)
            proc = subprocess.run(
                [str(linker_copy), "-Wl,--as-needed", "-o", str(out_bin), "main obj.o"],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(calls), 2, f"expected stub compile + final link, got {calls}")
            self.assertIn(f"<-B{sysroot}>", calls[1])
            self.assertIn(f"<-L{sysroot}>", calls[1])
            self.assertIn("<-Wl,--allow-shlib-undefined>", calls[1])
            self.assertIn(f"<-o><{out_bin}><main obj.o>", calls[1])

            stub_dir = runtime / f"tb520fu-arm64-fc-stub-{os.getuid()}"
            self.assertTrue((stub_dir / "libfontconfig.so").is_symlink())
            mode = stat.S_IMODE(stub_dir.stat().st_mode)
            self.assertEqual(mode, 0o700)

    def test_linker_errors_on_missing_sysroot_or_symlink_stub_dir(self) -> None:
        with _exec_temp_dir() as td:
            root = Path(td)
            env = os.environ.copy()
            env["TB520FU_ARM64_SYSROOT_LIB"] = str(root / "does-not-exist")
            env["XDG_RUNTIME_DIR"] = str(root)
            proc = subprocess.run(
                ["bash", str(SCRIPTS_DIR / "aarch64-linker.sh"), "-v"],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("missing Scrt1.o", proc.stderr)

            stub_dir = root / f"tb520fu-arm64-fc-stub-{os.getuid()}"
            target_dir = root / "elsewhere"
            target_dir.mkdir()
            stub_dir.symlink_to(target_dir)
            env2 = os.environ.copy()
            env2.pop("TB520FU_ARM64_SYSROOT_LIB", None)
            env2["XDG_RUNTIME_DIR"] = str(root)
            proc2 = subprocess.run(
                ["bash", str(SCRIPTS_DIR / "aarch64-linker.sh"), "-v"],
                env=env2,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc2.returncode, 0)
            self.assertIn("refusing symlink", proc2.stderr)

    def test_install_and_perf_run_argument_guards(self) -> None:
        help_res = subprocess.run(
            ["bash", str(DESKTOP_ROOT / "install-on-tablet.sh"), "--help"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(help_res.returncode, 0)
        self.assertIn("--rollback", help_res.stdout)

        typo_res = subprocess.run(
            ["bash", str(DESKTOP_ROOT / "install-on-tablet.sh"), "--rolback"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(typo_res.returncode, 2)
        self.assertIn("Unknown option", typo_res.stderr)

        bad_label = subprocess.run(
            ["bash", str(SCRIPTS_DIR / "perf-run.sh"), "bad;id"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(bad_label.returncode, 2)

        env = os.environ.copy()
        env["TB520FU_HOST"] = "-oProxyCommand=id"
        bad_host = subprocess.run(
            ["bash", str(SCRIPTS_DIR / "perf-run.sh"), "ok"],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(bad_host.returncode, 2)


class TestPolkitSystemdAndAddon(unittest.TestCase):
    def test_polkit_and_systemd_security_invariants(self) -> None:
        polkit_text = (DESKTOP_ROOT / "polkit" / "49-tb520fu-settings.rules").read_text(encoding="utf-8")
        self.assertIn("SPDX-License-Identifier: MIT", polkit_text)
        self.assertIn("subject.active", polkit_text)
        self.assertIn("subject.local", polkit_text)
        self.assertIn('subject.isInGroup("sudo")', polkit_text)
        self.assertIn("allowed.indexOf(action.id) !== -1", polkit_text)
        action_ids = re.findall(r'"(org\.freedesktop\.[^"]+)"', polkit_text)
        self.assertEqual(len(action_ids), 11)
        for aid in action_ids:
            self.assertNotIn("*", aid)

        def _parse_unit(rel_path: str) -> configparser.ConfigParser:
            raw = (DESKTOP_ROOT / rel_path).read_text(encoding="utf-8")
            self.assertIn("SPDX-License-Identifier: MIT", raw, f"missing SPDX in {rel_path}")
            cp = configparser.ConfigParser(interpolation=None, strict=False)
            cp.read_string(raw)
            return cp

        shell_u = _parse_unit("systemd/user/tb520fu-shell.service")
        self.assertEqual(shell_u.get("Service", "KillMode"), "process")
        self.assertNotEqual(shell_u.get("Service", "NoNewPrivileges", fallback="no"), "yes")

        asr_sock = _parse_unit("systemd/user/tb520fu-asr.socket")
        self.assertEqual(asr_sock.get("Socket", "SocketMode"), "0600")
        self.assertEqual(asr_sock.get("Socket", "Accept"), "no")
        self.assertEqual(asr_sock.get("Socket", "ListenStream"), "%t/tb520fu-asr.sock")

        asr_svc = _parse_unit("systemd/user/tb520fu-asr.service")
        self.assertEqual(asr_svc.get("Service", "NoNewPrivileges"), "yes")
        self.assertEqual(asr_svc.get("Service", "PrivateTmp"), "yes")

        for sys_unit in (
            "systemd/system/tb520fu-safetyd.service",
            "systemd/system/tb520fu-tuned.service",
        ):
            u = _parse_unit(sys_unit)
            self.assertEqual(u.get("Service", "NoNewPrivileges"), "yes")
            self.assertEqual(u.get("Service", "PrivateTmp"), "yes")
            self.assertEqual(u.get("Service", "ProtectKernelModules"), "yes")
            self.assertNotEqual(u.get("Service", "ProtectHome", fallback="no"), "yes")

    def test_fcitx5_addon_stub_compile_and_bounds(self) -> None:
        gxx = shutil.which("g++")
        if not gxx:
            self.skipTest("g++ unavailable in sandbox")

        with _exec_temp_dir() as td:
            inc = Path(td) / "include"
            (inc / "fcitx-utils" / "dbus").mkdir(parents=True)
            (inc / "fcitx").mkdir(parents=True)

            (inc / "fcitx-utils" / "dbus" / "bus.h").write_text(
                "#pragma once\n#include <stdexcept>\n#include <string>\n"
                "namespace fcitx { namespace dbus {\n"
                "class MethodCallError : public std::runtime_error {\n"
                "public: MethodCallError(const char*, const char* m) : std::runtime_error(m) {}\n"
                "};\n"
                "struct Bus { template<typename T> void addObjectVTable(const char*, const char*, T&) { added = true; } bool added = false; };\n"
                "} }\n",
                encoding="utf-8",
            )
            (inc / "fcitx-utils" / "dbus" / "objectvtable.h").write_text(
                "#pragma once\nnamespace fcitx { namespace dbus { template<typename T> class ObjectVTable {}; } }\n"
                "#define FCITX_OBJECT_VTABLE_METHOD(fn, name, sig, ret)\n",
                encoding="utf-8",
            )
            (inc / "fcitx-utils" / "key.h").write_text(
                "#pragma once\n#include <cstdint>\n#include <string>\n"
                "namespace fcitx { class Key {\n"
                "public:\n"
                '  explicit Key(const std::string &n) : valid_(!n.empty() && n != "Invalid"), sym_(valid_ ? 65 : 0), code_(0) {}\n'
                "  Key(uint32_t s, uint32_t, int c) : valid_(s != 0 && c >= 0), sym_(s), code_(c) {}\n"
                "  uint32_t sym() const { return sym_; }\n"
                "  uint32_t states() const { return 0; }\n"
                "  int code() const { return code_; }\n"
                "  bool isValid() const { return valid_; }\n"
                "private: bool valid_; uint32_t sym_; int code_;\n"
                "}; }\n",
                encoding="utf-8",
            )
            for empty_hdr in ("candidatelist.h", "event.h", "inputpanel.h"):
                (inc / "fcitx" / empty_hdr).write_text("#pragma once\n", encoding="utf-8")

            (inc / "fcitx" / "inputcontext.h").write_text(
                "#pragma once\n#include <string>\n#include <vector>\n#include <fcitx-utils/key.h>\n"
                "namespace fcitx { struct InputContext {\n"
                "  bool focused = true;\n"
                "  std::vector<std::string> commits;\n"
                "  int last_code = -1;\n"
                "  bool hasFocus() const { return focused; }\n"
                "  void commitString(const std::string &s) { commits.push_back(s); }\n"
                "  void forwardKey(const Key &k, bool) { last_code = k.code(); }\n"
                "}; }\n",
                encoding="utf-8",
            )
            (inc / "fcitx" / "inputcontextmanager.h").write_text(
                "#pragma once\n#include <fcitx/inputcontext.h>\n"
                "namespace fcitx { struct InputContextManager {\n"
                "  InputContext *ic = nullptr;\n"
                "  InputContext *lastFocusedInputContext() { return ic; }\n"
                "}; }\n",
                encoding="utf-8",
            )
            (inc / "fcitx" / "addoninstance.h").write_text(
                "#pragma once\nnamespace fcitx { class AddonInstance {\n"
                "public: virtual ~AddonInstance() = default;\n"
                "  template<typename M> typename M::Ret call() { return M::ptr; }\n"
                "}; }\n",
                encoding="utf-8",
            )
            (inc / "fcitx" / "addonmanager.h").write_text(
                "#pragma once\n#include <fcitx/addoninstance.h>\n"
                "namespace fcitx { class Instance; struct AddonManager {\n"
                "  Instance *inst = nullptr; AddonInstance *dbus_addon = nullptr;\n"
                "  Instance *instance() { return inst; }\n"
                "}; }\n"
                "#define FCITX_ADDON_DEPENDENCY_LOADER(name, mgr) AddonInstance *name() { return (mgr).dbus_addon; }\n",
                encoding="utf-8",
            )
            (inc / "fcitx" / "instance.h").write_text(
                "#pragma once\n#include <fcitx/addonmanager.h>\n#include <fcitx/inputcontextmanager.h>\n"
                "namespace fcitx { struct Instance {\n"
                "  InputContextManager icm; AddonManager am;\n"
                "  InputContextManager &inputContextManager() { return icm; }\n"
                "  AddonManager &addonManager() { return am; }\n"
                "}; }\n",
                encoding="utf-8",
            )
            (inc / "fcitx" / "addonfactory.h").write_text(
                "#pragma once\n#include <fcitx/addoninstance.h>\n#include <fcitx/addonmanager.h>\n"
                "namespace fcitx { struct AddonFactory { virtual ~AddonFactory() = default; virtual AddonInstance *create(AddonManager *) = 0; }; }\n"
                "#define FCITX_ADDON_FACTORY_V2(name, cls)\n",
                encoding="utf-8",
            )
            (inc / "dbus_public.h").write_text(
                "#pragma once\n#include <fcitx-utils/dbus/bus.h>\n"
                "namespace fcitx { struct IDBusModule { struct bus { using Ret = dbus::Bus *; inline static dbus::Bus *ptr = nullptr; }; }; }\n",
                encoding="utf-8",
            )

            harness_cpp = Path(td) / "harness.cpp"
            addon_cpp = DESKTOP_ROOT / "fcitx5-addon" / "y700osk.cpp"
            harness_cpp.write_text(
                f'#include "{addon_cpp}"\n'
                "#include <cassert>\n"
                "int main() {\n"
                "  fcitx::Instance inst; inst.am.inst = &inst;\n"
                "  fcitx::InputContext ic; inst.icm.ic = &ic;\n"
                "  fcitx::Y700OskAddon addon_null(&inst);\n"
                "  fcitx::OskCommitService svc(&inst);\n"
                '  assert(!svc.commitString(""));\n'
                '  std::string big; for (int i = 0; i < 2500; ++i) big += "\\xe4\\xb8\\xad";\n'
                "  assert(svc.commitString(big));\n"
                "  assert(ic.commits.size() == 3);\n"
                "  std::string joined; for (auto &c : ic.commits) { assert(c.size() <= 3072); joined += c; }\n"
                "  assert(joined == big);\n"
                "  bool threw_nul = false;\n"
                '  try { svc.commitString(std::string("ab\\0cd", 5)); } catch (const fcitx::dbus::MethodCallError &) { threw_nul = true; }\n'
                "  assert(threw_nul);\n"
                "  bool threw_huge = false;\n"
                "  try { svc.commitString(std::string(70000, 'a')); } catch (const fcitx::dbus::MethodCallError &) { threw_huge = true; }\n"
                "  assert(threw_huge);\n"
                "  bool threw_code = false;\n"
                '  try { svc.forwardKey("Return", 0x10000U, false); } catch (const fcitx::dbus::MethodCallError &) { threw_code = true; }\n'
                "  assert(threw_code);\n"
                '  assert(svc.forwardKey("Return", 36U, false));\n'
                "  assert(ic.last_code == 36);\n"
                "  return 0;\n"
                "}\n",
                encoding="utf-8",
            )
            bin_path = Path(td) / "y700osk_test"
            comp = subprocess.run(
                [gxx, "-std=c++17", "-Wall", "-Wextra", "-Werror", f"-I{inc}", str(harness_cpp), "-o", str(bin_path)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(comp.returncode, 0, f"g++ stub compile failed: {comp.stderr}")
            run_res = subprocess.run([str(bin_path)], capture_output=True, text=True)
            self.assertEqual(run_res.returncode, 0, run_res.stderr)


if __name__ == "__main__":
    unittest.main()
