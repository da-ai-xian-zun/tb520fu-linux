#!/bin/bash
# SPDX-License-Identifier: MIT
# ufs-resume-stress.sh - repeat RTC-woken system suspends and check that UFS comes back
# after every resume. Written for the 2026-11-22 incident (UFS link stayed OFF after a
# resume, root went read-only). Stops at the first bad resume and leaves the system as it is.
#
# usage (root, detached):
#   systemd-run --unit=ufs-stress systemd-inhibit --what=idle:sleep:handle-lid-switch \
#       --who=ufs-stress --why=test --mode=block /usr/local/sbin/ufs-resume-stress.sh N MODE [SLEEP [ABORT]]
#   N      cycles; MODE deep|s2idle|alt (alt switches mem_sleep every cycle); SLEEP seconds asleep per cycle (default 15)
#   ABORT  abort: before each suspend arm a CLOCK_BOOTTIME_ALARM timer 1.5 s out, so
#          alarmtimer_suspend() refuses with -EBUSY (what Android alarms did in the incident);
#          abort-freeze: same, then retry at once with s2idle ("freeze"), like systemd's
#          default SuspendState=mem standby freeze fallback
# Log: /dev/shm/ufs-stress.log (tmpfs, so it is still readable with bash builtins after a
# failure). Copied to /var/log/ at the end if the disk is still fine.
#
# The cycle loop itself uses only bash builtins: once UFS is gone, any exec from disk hangs.
# Before each suspend the panel is powered off through niri (suspending while the compositor
# submits frames can hit an adreno -16 timeout) and iio-sensor-proxy is stopped (ADSP sensor
# samples wake the tablet at once).
set -u
N=${1:?cycles}; MODE=${2:?deep|s2idle|alt}; S=${3:-15}; ABORT=${4:-}
LOG=/dev/shm/ufs-stress.log
U=/sys/bus/platform/devices/1d84000.ufshc
RTC=/sys/class/rtc/rtc0/wakealarm
DBG=/sys/kernel/debug/ufshcd/1d84000.ufshc/stats
: > "$LOG"
log() { printf '%s\n' "$*" >> "$LOG"; }
rd() { local v; read -r v 2>/dev/null < "$1" && printf '%s' "$v" || printf '?'; }
up() { local a b; read -r a b < /proc/uptime; printf '%s' "$a"; }

# a never-written FIFO gives a builtin sleep: read -t on it just times out
F=/dev/shm/ufs-stress.fifo
[ -p "$F" ] || mkfifo "$F"
exec 8<>"$F"
nap() { read -t "$1" -u 8 _ 2>/dev/null; return 0; }

# kernel log: open now, drain what is there, then keep only new UFS/PM/SCSI lines per cycle
exec 3</dev/kmsg
# Read through a pipe: bash takes /dev/kmsg for seekable, reads a whole record with its
# " KEY=value" continuation lines into one static buffer and hands the rest to the next read of
# ANY fd (seen in ufs-watch.sh: /proc/uptime returning " SUBSYSTEM=ieee80211"). Through a pipe
# bash reads byte by byte. The reader skips the backlog at once (draining ~80k records with read
# takes minutes), passes on only records with the keywords below (cut to 400 bytes), buffers up
# to 32 MiB, and survives a ring overrun: read() fails once with EPIPE
# (cat exits on it, so the old reader went blind after an I/O error storm); this one writes
# "ufs-watch: kmsg overrun N" and goes on. Same reader as ufs-watch.sh.
KREADER='
import os, select, socket, threading
src, dst, cap = 3, 1, 32 << 20
# Zero-disk-I/O tmpfs log exporter on TCP 19999 (nftables restricts to usb0 peer 10.52.0.2).
# Keeps working even when root UFS is completely gone and sshd/agetty cannot exec.
def _log_server():
    log_path = os.environ.get("UFS_WATCH_LOG", "")
    port = int(os.environ.get("UFS_WATCH_DUMP_PORT", "0") or "0")
    if not log_path or port <= 0:
        return
    try:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv.bind(("0.0.0.0", port))
        srv.listen(2)
    except OSError:
        return
    while True:
        try:
            conn, _ = srv.accept()
            conn.settimeout(3.0)
            try:
                with open(log_path, "rb") as fh:
                    while True:
                        chunk = fh.read(16384)
                        if not chunk:
                            break
                        conn.sendall(chunk)
            except OSError:
                pass
            finally:
                conn.close()
        except OSError:
            pass
threading.Thread(target=_log_server, daemon=True).start()
# keep only what either script logs (bash still applies its own case list); bash reads a pipe
# byte by byte, far too slow for the whole log during an I/O error storm
KEEP = (b"ufs", b"UFS", b"sd 0:", b"scsi", b"I/O error", b"BTRFS", b"F2FS", b"EXT4-fs", b"PM: ",
        b"failed to suspend", b"returns -", b"alarmtimer", b"adreno", b"Some devices")
try:
    os.lseek(src, 0, os.SEEK_END)
except OSError:
    pass
os.set_blocking(dst, False)
buf = bytearray(); overruns = 0; dropped = 0
def note(msg):
    if len(buf) < cap + 4096:
        buf.extend(("0,0,0,-;ufs-watch: %s\n" % msg).encode())
P = select.poll()
P.register(src, select.POLLIN)
while True:
    P.register(dst, select.POLLOUT if buf else 0)   # POLLERR (bash gone) is reported either way
    ev = dict(P.poll())
    if ev.get(dst, 0) & (select.POLLERR | select.POLLHUP):
        break
    if ev.get(src, 0):
        try:
            rec = os.read(src, 8192)
        except BrokenPipeError:
            overruns += 1; note("kmsg overrun %d, records lost" % overruns); rec = None
        except InterruptedError:
            rec = None
        if rec == b"":
            break
        if rec:
            line = rec.split(b"\n", 1)[0]
            msg = line.partition(b";")[2]
            if any(k in msg for k in KEEP) and b"should not be sleeping" not in msg:
                if len(buf) < cap:
                    if dropped:
                        note("reader buffer was full, %d records dropped" % dropped); dropped = 0
                    buf += line[:400].decode("utf-8", "ignore").encode("utf-8") + b"\n"
                else:
                    dropped += 1
    if ev.get(dst, 0) & select.POLLOUT and buf:
        try:
            del buf[:os.write(dst, buf)]
        except BlockingIOError:
            pass
        except BrokenPipeError:
            break
'
if command -v python3 >/dev/null; then
	exec 4< <(exec python3 -I -c "$KREADER")
else   # fallback: blind after the first ring overrun
	while IFS= read -r -t 0.3 -u 3 _; do :; done
	exec 4< <(exec cat <&3)
fi
exec 3<&4 4<&-
drain() {
	local l
	while IFS= read -r -t 0.2 -u 3 l; do
		case "$l" in " "*) continue;; esac   # kmsg continuation line
		case "${l#*;}" in
		*ufs*|*UFS*|*sd\ 0:*|*scsi*|*"I/O error"*|*BTRFS*|*F2FS*|*EXT4-fs*|*"PM: "*|*"failed to suspend"*|*"returns -"*|*alarmtimer*|*adreno*|*"Some devices"*|*"ufs-watch:"*)
			log "  k: ${l:0:300}";;
		esac
	done
}

rootrw() {
	local d m t o r
	while read -r d m t o r; do
		[ "$m" = / ] && { case ",$o," in *,rw,*) return 0;; *) return 1;; esac; }
	done < /proc/mounts
	return 1
}

# O_DIRECT read of one 4 KiB block at a varying offset in the first 2 GiB of sda17, 10 s limit.
# dd is exec'd from disk, but by then it is in the page cache from the first cycle.
dio() {
	local pid i
	dd if=/dev/sda17 of=/dev/null bs=4k count=1 skip=$(( (RANDOM * 16) % 524288 )) iflag=direct status=none 3<&- 8<&- &
	pid=$!
	for ((i = 0; i < 20; i++)); do
		[ -d /proc/$pid ] || { wait $pid; return $?; }
		nap 0.5
	done
	log "  dio: dd pid $pid still running after 10 s"
	return 124
}

NIRI_SOCK=""
for s in /run/user/1000/niri.*.sock; do [ -S "$s" ] && NIRI_SOCK=$s; done
panel_off() {
	[ -n "$NIRI_SOCK" ] || return 0
	NIRI_SOCKET=$NIRI_SOCK runuser -u debian -- niri msg action power-off-monitors >/dev/null 2>&1
	nap 2
}
panel_on() {
	[ -n "$NIRI_SOCK" ] || return 0
	NIRI_SOCKET=$NIRI_SOCK runuser -u debian -- niri msg action power-on-monitors >/dev/null 2>&1
}

# abort mode: a short-lived python3 holds a CLOCK_BOOTTIME_ALARM (9) timerfd that fires 1.5 s
# after it prints "armed"; alarmtimer_suspend() returns -EBUSY for any alarm due within 2 s
AL_PID=""
arm_alarm() {
	local x
	coproc AL { exec python3 -u -c 'import os,time
fd=os.timerfd_create(9)
os.timerfd_settime(fd,initial=1.5)
print("armed",flush=True)
time.sleep(8)' 3<&- 8<&-; }
	read -t 3 -u "${AL[0]}" x || log "  alarm helper did not report armed"
}
disarm_alarm() {
	[ -n "$AL_PID" ] || return 0
	kill "$AL_PID" 2>/dev/null; wait "$AL_PID" 2>/dev/null; AL_PID=""
}

PROXY=0
if systemctl is-active -q iio-sensor-proxy; then systemctl stop iio-sensor-proxy; PROXY=1; fi
OLDMS=deep
case "$(rd /sys/power/mem_sleep)" in *"[s2idle]"*) OLDMS=s2idle;; esac
case "$MODE" in alt) echo deep;; *) echo "$MODE";; esac > /sys/power/mem_sleep

# reset counters from debugfs: every resume from link-off does one ufshcd_reset_and_restore(),
# i.e. +1 host reset and +1 device reset. More than +1 host reset in one resume means the
# re-init failed at least once and was retried (5 tries, then the link stays OFF).
stats() {
	local l
	HR=0; LR=0; LF=0
	while IFS= read -r -t 2 l; do
		case "$l" in
		"Host Resets: "*) HR=${l##*: };;
		"Logical Unit Resets: "*) LR=${l##*: };;
		"DME Link Startup errors: "*) LF=${l##*: };;
		esac
	done < "$DBG"
}
stats; HR0=$HR
IOE0=$(rd /sys/block/sda/device/ioerr_cnt)
log "### ufs-resume-stress $(rd /proc/sys/kernel/osrelease) mode=$MODE n=$N sleep=${S}s abort=${ABORT:-no} start_uptime=$(up)"
log "start: ufs=$(rd $U/auto_hibern8)/$(rd $U/clkgate_enable)/$(rd $U/clkscale_enable) link=$(rd $U/power_info/link_state) spm=$(rd $U/spm_lvl) ioerr=$IOE0 host_reset=$HR lu_reset=$LR link_fail=$LF ok=$(rd /sys/power/suspend_stats/success) fail=$(rd /sys/power/suspend_stats/fail)"
dio || { log "ABORT: direct read fails before the first cycle"; exit 2; }

ok=0; busy=0; bad=0; near=0; i=0; fz_ok=0; fz_busy=0; ufs_on_abort=0
while [ $i -lt "$N" ]; do
	i=$((i + 1))
	panel_off
	CM=$MODE
	[ "$MODE" = alt ] && { CM=deep; [ $((i % 2)) = 0 ] && CM=s2idle; echo $CM > /sys/power/mem_sleep; }
	echo "ufs-stress: cycle $i $CM" > /dev/kmsg
	echo 0 > "$RTC"; echo "+$S" > "$RTC"
	exp=1
	[ -n "$ABORT" ] && arm_alarm
	t0=$(up)
	if echo mem 2>/dev/null > /sys/power/state; then r=ok; else r=busy; busy=$((busy + 1)); fi
	if [ "$r" = busy ] && [ "$ABORT" = abort-freeze ]; then
		exp=2
		if echo freeze 2>/dev/null > /sys/power/state; then r=busy+freeze-ok; fz_ok=$((fz_ok + 1))
		else r=busy+freeze-busy; fz_busy=$((fz_busy + 1)); fi
	fi
	t1=$(up)
	disarm_alarm
	echo 0 > "$RTC" 2>/dev/null
	nap 3
	link=$(rd $U/power_info/link_state); ioe=$(rd /sys/block/sda/device/ioerr_cnt)
	why=""
	# HIBERN8 is the normal runtime-idle state (rpm_lvl 3); OFF is what the incident left
	case "$link" in ACTIVE|HIBERN8) ;; *) why="$why link=$link";; esac
	rootrw || why="$why root=ro"
	[ -z "$why" ] && { dio || why="$why direct-read-failed"; }
	stats; dh=$((HR - HR0)); HR0=$HR
	note=""
	# each attempt that got as far as suspending UFS costs one host reset on the way back
	[ $dh -gt $exp ] && { note=" NEAR-MISS(host_reset+$dh)"; near=$((near + 1)); }
	[ "$r" = busy ] && [ $dh -ge 1 ] && ufs_on_abort=$((ufs_on_abort + 1))
	log "cycle $i/$N $CM $r up=$t0->$t1 link=$link ioerr=$ioe host_reset=$HR(+$dh) lu_reset=$LR link_fail=$LF ok=$(rd /sys/power/suspend_stats/success) fail=$(rd /sys/power/suspend_stats/fail) last_fail=$(rd /sys/power/suspend_stats/last_failed_dev)/$(rd /sys/power/suspend_stats/last_failed_errno)$note"
	drain
	if [ -n "$why" ]; then
		bad=1
		log "FAIL at cycle $i:$why"
		log "--- ufs stats"
		while IFS= read -r -t 2 l; do log "  $l"; done < "$DBG"
		for f in $U/power_info/*; do log "  ${f##*/}=$(rd "$f")"; done
		log "  auto_hibern8=$(rd $U/auto_hibern8) clkgate=$(rd $U/clkgate_enable) clkscale=$(rd $U/clkscale_enable)"
		nap 5; drain
		break
	fi
	[ "$r" = ok ] && ok=$((ok + 1))
	nap 2
done

log "### end: cycles=$i resumed_ok=$ok busy=$busy ufs_cycled_on_abort=$ufs_on_abort freeze_ok=$fz_ok freeze_busy=$fz_busy near_miss=$near failed=$bad uptime=$(up)"
if [ $bad = 0 ]; then
	echo "$OLDMS" > /sys/power/mem_sleep
	[ $PROXY = 1 ] && systemctl start --no-block iio-sensor-proxy
	panel_on
	cp "$LOG" "/var/log/ufs-stress-$MODE-$(date +%Y%m%d-%H%M%S).log"
fi
exit $bad
