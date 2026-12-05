# SPDX-License-Identifier: MIT
"""tools/ufs-watch.sh 与 tools/ufs-resume-stress.sh 内嵌 kmsg 读取器及脚本离线单元测试。"""

import os
import re
import select
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock


TOOLS_DIR = Path(__file__).resolve().parent
UFS_WATCH = TOOLS_DIR / "ufs-watch.sh"
UFS_STRESS = TOOLS_DIR / "ufs-resume-stress.sh"


def extract_kreader(script_path: Path) -> str:
    text = script_path.read_text(encoding="utf-8")
    m = re.search(r"^KREADER='\n(.*?\n)'$", text, re.M | re.S)
    if not m:
        raise RuntimeError(f"未能在 {script_path} 中定位 KREADER 代码块")
    return m.group(1)


class FakePoll:
    """确定性模拟 select.poll，用于离线驱动 KREADER 单步状态机（含 EPIPE / 反压 / POLLHUP）。"""

    def __init__(self, steps):
        self._steps = list(steps)
        self.registered = {}

    def register(self, fd, eventmask=0):
        self.registered[fd] = eventmask

    def poll(self):
        if not self._steps:
            # 默认通知下游关闭（POLLHUP）使 KREADER 干净退出循环
            return [(1, select.POLLHUP)]
        step = self._steps.pop(0)
        return step(self.registered) if callable(step) else step


def run_kreader_in_memory(kreader_src: str, read_actions: list, cap_override: int | None = None,
                          write_chunk_limit: int = 65536, stall_writes_until_reads_done: bool = False) -> bytes:
    """在受控桩环境中执行原样提取的 KREADER 源码，可注入 BrokenPipeError(EPIPE) 与写端反压。"""
    src_code = kreader_src
    if cap_override is not None:
        src_code = src_code.replace("32 << 20", str(cap_override), 1)

    actions = list(read_actions)
    written = bytearray()

    def fake_poll_step(reg):
        dst_mask = reg.get(1, 0)
        if actions:
            if not stall_writes_until_reads_done and (dst_mask & select.POLLOUT):
                return [(3, select.POLLIN), (1, select.POLLOUT)]
            return [(3, select.POLLIN)]
        if dst_mask & select.POLLOUT:
            return [(1, select.POLLOUT)]
        return [(1, select.POLLHUP)]

    class DynamicPoll:
        def __init__(self):
            self.reg = {}

        def register(self, fd, mask=0):
            self.reg[fd] = mask

        def poll(self):
            return fake_poll_step(self.reg)

    def fake_read(fd, n):
        assert fd == 3
        if not actions:
            return b""
        act = actions.pop(0)
        if isinstance(act, BaseException):
            raise act
        return act

    def fake_write(fd, data):
        assert fd == 1
        if stall_writes_until_reads_done and actions:
            raise BlockingIOError(11, "Resource temporarily unavailable")
        take = min(len(data), write_chunk_limit)
        written.extend(data[:take])
        return take

    with mock.patch("os.lseek") as lseek_mock, \
            mock.patch("os.set_blocking") as nonblock_mock, \
            mock.patch("select.poll", side_effect=DynamicPoll), \
            mock.patch("os.read", side_effect=fake_read), \
            mock.patch("os.write", side_effect=fake_write):
        exec(compile(src_code, "<KREADER>", "exec"), {"__name__": "__main__"})

    lseek_mock.assert_called_once_with(3, 0, os.SEEK_END)
    nonblock_mock.assert_called_once_with(1, False)
    return bytes(written)


class BashSyntaxAndParityTests(unittest.TestCase):
    """验证两份 shell 脚本通过 bash -n 语法检查且内嵌 KREADER 保持一致。"""

    def test_bash_syntax_check(self):
        for script in (UFS_WATCH, UFS_STRESS):
            with self.subTest(script=script.name):
                res = subprocess.run(["bash", "-n", str(script)], capture_output=True, text=True)
                self.assertEqual(res.returncode, 0, msg=res.stderr)

    def test_embedded_kreader_identical_between_watch_and_stress(self):
        k1 = extract_kreader(UFS_WATCH)
        k2 = extract_kreader(UFS_STRESS)
        self.assertEqual(k1, k2)


class KmsgReaderUnitTests(unittest.TestCase):
    """验证 KREADER 的 EPIPE 溢出续读、400B 截断、关键字过滤、反压丢弃计数与父进程退出清理。"""

    def setUp(self):
        self.kreader = extract_kreader(UFS_WATCH)

    def test_epipe_overrun_logs_marker_and_continues_reading(self):
        actions = [
            b"6,100,1000,-;ufshcd 1d84000.ufshc: link active\n",
            BrokenPipeError(32, "Broken pipe"),
            InterruptedError(4, "Interrupted system call"),
            b"4,250,2000,-;PM: suspend exit 2026-11-26\n",
            BrokenPipeError(32, "Broken pipe"),
            b"3,300,3000,-;Buffer I/O error on dev sda17\n",
        ]
        out = run_kreader_in_memory(self.kreader, actions).decode("utf-8")
        lines = out.splitlines()
        self.assertEqual(
            lines,
            [
                "6,100,1000,-;ufshcd 1d84000.ufshc: link active",
                "0,0,0,-;ufs-watch: kmsg overrun 1, records lost",
                "4,250,2000,-;PM: suspend exit 2026-11-26",
                "0,0,0,-;ufs-watch: kmsg overrun 2, records lost",
                "3,300,3000,-;Buffer I/O error on dev sda17",
            ],
        )

    def test_long_line_truncation_at_400_bytes_and_strips_continuation_lines(self):
        prefix = b"6,101,1234,-;ufshcd 1d84000.ufshc: "
        long_rec = prefix + (b"X" * 600) + b"\n SUBSYSTEM=platform\n DEVICE=+platform:1d84000.ufshc\n"
        out = run_kreader_in_memory(self.kreader, [long_rec])
        lines = out.split(b"\n")
        self.assertEqual(lines[-1], b"")
        self.assertEqual(len(lines) - 1, 1, "SUBSYSTEM=... 续行应在首行换行处被剥离")
        self.assertEqual(len(lines[0]), 400)
        self.assertTrue(lines[0].startswith(prefix))

    def test_multibyte_utf8_at_400_byte_boundary_safe_truncation(self):
        # 回归：line[:400] 经 UTF-8 安全解码再编码，不在多字节 UTF-8 字符中间截断
        prefix = b"6,102,1234,-;PM: " + (b"a" * (399 - len(b"6,102,1234,-;PM: ")))
        assert len(prefix) == 399
        rec = prefix + "中".encode("utf-8") + b"\n"  # "中" 占 399,400,401 三字节
        out = run_kreader_in_memory(self.kreader, [rec]).rstrip(b"\n")
        self.assertEqual(len(out), 399)
        self.assertEqual(out.decode("utf-8"), prefix.decode("utf-8"))

    def test_keyword_filtering_and_should_not_be_sleeping_exclusion(self):
        records = [
            b"6,1,1,-;systemd[1]: Started foo.service\n",
            b"6,2,2,-;ufs_qcom 1d84000.ufshc: init\n",
            b"6,3,3,-;UFS link state HIBERN8\n",
            b"6,4,4,-;sd 0:0:0:0: [sda] Synchronizing SCSI cache\n",
            b"6,5,5,-;scsi host0: runtime PM\n",
            b"3,6,6,-;blk_update_request: I/O error, dev sda\n",
            b"4,7,7,-;BTRFS warning: csum failed\n",
            b"4,8,8,-;F2FS-fs (dm-5): checkpoint\n",
            b"4,9,9,-;EXT4-fs (sda17): mounted\n",
            b"6,10,10,-;PM: suspend entry (deep)\n",
            b"3,11,11,-;dpm_run_callback(): failed to suspend\n",
            b"3,12,12,-;pci_pm_suspend(): returns -16\n",
            b"6,13,13,-;alarmtimer.0.auto: alarm due\n",
            b"3,14,14,-;msm_dpu: adreno timeout\n",
            b"3,15,15,-;Some devices failed to suspend\n",
            b"4,16,16,-;PM: task should not be sleeping on CPU0\n",
        ]
        out = run_kreader_in_memory(self.kreader, records).decode("utf-8")
        lines = out.splitlines()
        self.assertEqual(len(lines), 14)
        self.assertTrue(all("systemd" not in l and "should not be sleeping" not in l for l in lines))

    def test_backpressure_buffer_cap_drops_excess_and_reports_count_after_drain(self):
        rec = b"6,1,1,-;ufshcd: storm_record_0123456789\n"
        # cap 设为 120B（只够放 3 条 40B 记录），后续 5 条触发计数丢弃，最后恢复读取后再来 1 条触发丢弃汇总行
        first_wave = [rec] * 8
        out = run_kreader_in_memory(
            self.kreader,
            first_wave,
            cap_override=120,
            write_chunk_limit=17,
            stall_writes_until_reads_done=True,
        )
        # 在 stall 期间前 3 条填满 120B，后 5 条被计入 dropped；接着喂入恢复后的新记录验证汇总输出
        # 用两阶段队列精确触发 dropped 汇报分支
        stage = {"phase": 0}
        seq = [rec, rec, rec, rec, rec, b"AFTER_DRAIN"]

        class TwoPhasePoll:
            def __init__(self):
                self.reg = {}

            def register(self, fd, mask=0):
                self.reg[fd] = mask

            def poll(self):
                if seq:
                    if seq[0] == b"AFTER_DRAIN":
                        if self.reg.get(1, 0) & select.POLLOUT:
                            return [(1, select.POLLOUT)]
                        seq.pop(0)
                        seq.append(b"6,9,9,-;PM: suspend exit\n")
                        return [(3, select.POLLIN)]
                    return [(3, select.POLLIN)]
                if self.reg.get(1, 0) & select.POLLOUT:
                    return [(1, select.POLLOUT)]
                return [(1, select.POLLHUP)]

        collected = bytearray()

        def rfn(fd, n):
            return seq.pop(0) if seq else b""

        def wfn(fd, b):
            collected.extend(b)
            return len(b)

        src_small = self.kreader.replace("32 << 20", "120", 1)
        with mock.patch("os.lseek"), mock.patch("os.set_blocking"), \
                mock.patch("select.poll", side_effect=TwoPhasePoll), \
                mock.patch("os.read", side_effect=rfn), \
                mock.patch("os.write", side_effect=wfn):
            exec(compile(src_small, "<KREADER>", "exec"), {"__name__": "__main__"})

        text = collected.decode("utf-8")
        self.assertIn("0,0,0,-;ufs-watch: reader buffer was full, 2 records dropped\n", text)
        self.assertIn("6,9,9,-;PM: suspend exit\n", text)
        self.assertEqual(len(out.splitlines()), 3)

    def test_fifo_subprocess_streams_records_and_exits_promptly_when_parent_closes_pipe(self):
        with tempfile.TemporaryDirectory() as td:
            fifo_path = Path(td) / "kmsg.fifo"
            os.mkfifo(fifo_path)
            # O_RDWR 打开 FIFO 使写端在测试期间保持连接，不会立即触发 EOF
            src_fd = os.open(fifo_path, os.O_RDWR | os.O_NONBLOCK)
            r_pipe, w_pipe = os.pipe()
            # 子进程入口直接把传入的 src_fd dup2 到 fd=3，避免 preexec_fn 与 Popen fd 分配顺序冲突
            boot = (
                f"import os as _o\n"
                f"if {src_fd} != 3:\n"
                f"    _o.dup2({src_fd}, 3)\n"
                f"    _o.close({src_fd})\n"
            ) + self.kreader
            proc = subprocess.Popen(
                [sys.executable, "-I", "-c", boot],
                stdin=subprocess.DEVNULL,
                stdout=w_pipe,
                stderr=subprocess.PIPE,
                pass_fds=(src_fd,),
            )
            os.close(w_pipe)
            try:
                # 先等子进程就绪再分批写入，确保 FIFO 不会把两条记录并入同一 read()
                time.sleep(0.15)
                os.write(src_fd, b"6,1,1,-;systemd: noise_ignored\n")
                time.sleep(0.1)
                os.write(src_fd, b"6,2,2,-;ufshcd: fresh_live_record\n SUBSYSTEM=platform\n")
                rlist, _, _ = select.select([r_pipe], [], [], 2.0)
                self.assertTrue(rlist, "KREADER 未在超时内从 FIFO 转发匹配记录")
                chunk = os.read(r_pipe, 4096).decode("utf-8")
                self.assertNotIn("noise_ignored", chunk)
                self.assertIn("ufshcd: fresh_live_record", chunk)

                # 模拟父 bash 退出关闭管道读端：KREADER 应收到 POLLERR 立即退出而非变孤儿常驻
                os.close(r_pipe)
                r_pipe = -1
                rc = proc.wait(timeout=2.0)
                self.assertEqual(rc, 0)
            finally:
                os.close(src_fd)
                if r_pipe >= 0:
                    os.close(r_pipe)
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                if proc.stderr is not None:
                    proc.stderr.close()


class UfsWatchOfflineDumpIntegrationTests(unittest.TestCase):
    """使用 ufs-watch.sh 原生支持的离线 KMSG_FILE LOG_FILE 参数测试 bash 主循环。"""

    def test_ufs_watch_parses_saved_kmsg_dump_and_counts_resume(self):
        with tempfile.TemporaryDirectory() as td:
            dump_file = Path(td) / "kmsg.dump"
            log_file = Path(td) / "ufs-watch.log"
            fifo_file = Path(td) / "ufs-watch.fifo"
            os.mkfifo(fifo_file)

            dump_file.write_text(
                "6,10,100,-;ufshcd 1d84000.ufshc: link startup ok\n"
                " SUBSYSTEM=platform\n"
                "4,11,200,-;PM: task should not be sleeping\n"
                "6,12,300,-;PM: suspend exit 2026-11-26 07:00:00\n",
                encoding="utf-8",
            )

            # 将固定 /dev/shm/ufs-watch.fifo 与 nap 3 替换为临时目录内无等待测试副本（仅在内存中通过 bash -c 注入）
            script_text = UFS_WATCH.read_text(encoding="utf-8")
            script_text = script_text.replace("F=/dev/shm/ufs-watch.fifo", f'F="{fifo_file}"', 1)
            script_text = script_text.replace("nap 3", "nap 0.05", 1)

            res = subprocess.run(
                ["bash", "-c", script_text, "ufs-watch.sh", str(dump_file), str(log_file)],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, msg=res.stderr)
            log_text = log_file.read_text(encoding="utf-8")
            self.assertIn("### ufs-watch ", log_text)
            self.assertIn("  k: 6,10,100,-;ufshcd 1d84000.ufshc: link startup ok", log_text)
            self.assertNotIn("SUBSYSTEM=platform", log_text)
            self.assertNotIn("should not be sleeping", log_text)
            self.assertIn("resume 1 up=", log_text)
            self.assertIn("### end resumes=1 ", log_text)


if __name__ == "__main__":
    unittest.main()
