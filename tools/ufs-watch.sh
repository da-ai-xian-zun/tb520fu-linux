#!/bin/bash
# SPDX-License-Identifier: MIT
# ufs-watch.sh - passive companion to ufs-resume-stress.sh: it never suspends anything, it only
# follows the kernel log while the system suspends on its own (lid, idle, systemctl suspend) and
# records the UFS state after every resume. Written for the "container running + lid closed
# overnight" retest of the 2026-11-22 incident (UFS link stayed OFF after a resume, root went
# read-only, the kernel log of that night was lost).
#
# usage (root, detached):  systemd-run --unit=ufs-watch /usr/local/sbin/ufs-watch.sh
#   stop:                  systemctl stop ufs-watch
# Log: /dev/shm/ufs-watch.log (tmpfs: still readable with bash builtins after a failure,
#   e.g. while IFS= read -r l; do printf '%s\n' "$l"; done < /dev/shm/ufs-watch.log).
#   It is not copied to disk; copy it yourself once the disk is known to be fine.
#
# After start the main loop uses only bash builtins, so it keeps logging after UFS is gone.
# Testing: ufs-watch.sh KMSG_FILE LOG_FILE reads a saved kmsg dump instead of /dev/kmsg and
# stops at its end.
set -u
KMSG=${1:-/dev/kmsg}; LOG=${2:-/dev/shm/ufs-watch.log}
U=/sys/bus/platform/devices/1d84000.ufshc
DBG=/sys/kernel/debug/ufshcd/1d84000.ufshc/stats
MAXLINES=200000     # kernel lines kept; after a failure the I/O error storm can be endless
HEARTBEAT=1800      # seconds awake without a resume before an extra state line

: > "$LOG"
log() { printf '%s\n' "$*" >> "$LOG"; }
rd() { local v; read -r v 2>/dev/null < "$1" && printf '%s' "$v" || printf '?'; }
up() { local a b; read -r a b < /proc/uptime 2>/dev/null; printf '%s' "${a:-?}"; }
F=/dev/shm/ufs-watch.fifo
[ -p "$F" ] || mkfifo "$F"
exec 8<>"$F"
nap() { read -t "$1" -u 8 _ 2>/dev/null; return 0; }

rootrw() {
	local d m t o r
	while read -r d m t o r; do
		[ "$m" = / ] && { case ",$o," in *,rw,*) return 0;; *) return 1;; esac; }
	done < /proc/mounts
	return 1
}
HR=?; LR=?; LF=?
stats() {
	local l
	while IFS= read -r -t 2 l; do
		case "$l" in
		"Host Resets: "*) HR=${l##*: };;
		"Logical Unit Resets: "*) LR=${l##*: };;
		"DME Link Startup errors: "*) LF=${l##*: };;
		esac
	done 2>/dev/null < "$DBG"
}

# wakeup sources worth watching: who ends each sleep (RTC = script/Android alarms, hall = lid)
WK_NAMES=(); WK_PATHS=()
for w in /sys/class/wakeup/wakeup*; do
	n=$(rd "$w/name")
	case "$n" in
	*rtc@*) WK_NAMES+=(rtc);; alarmtimer*) WK_NAMES+=(alarm);; hall-keys) WK_NAMES+=(hall);;
	*pwrkey*) WK_NAMES+=(pwrkey);; gpio-keys) WK_NAMES+=(keys);; *) continue;;
	esac
	WK_PATHS+=("$w/event_count")
done
wk() {
	local i s=""
	for i in "${!WK_PATHS[@]}"; do s="$s ${WK_NAMES[$i]}=$(rd "${WK_PATHS[$i]}")"; done
	printf '%s' "${s# }"
}

state() {   # $1 = label
	local link
	link=$(rd $U/power_info/link_state)
	stats
	log "$1 up=$(up) link=$link root=$(rootrw && echo rw || echo RO) ioerr=$(rd /sys/block/sda/device/ioerr_cnt) host_reset=$HR lu_reset=$LR link_fail=$LF ok=$(rd /sys/power/suspend_stats/success) fail=$(rd /sys/power/suspend_stats/fail) last_fail=$(rd /sys/power/suspend_stats/last_failed_dev)/$(rd /sys/power/suspend_stats/last_failed_errno) wk: $(wk)"
	case "$link" in ACTIVE|HIBERN8|"?") ;; *) return 1;; esac
	rootrw || return 1
	return 0
}
dump() {
	local l f
	log "--- ufs stats"
	while IFS= read -r -t 2 l; do log "  $l"; done 2>/dev/null < "$DBG"
	for f in $U/power_info/*; do log "  ${f##*/}=$(rd "$f")"; done
	log "  auto_hibern8=$(rd $U/auto_hibern8) clkgate=$(rd $U/clkgate_enable) clkscale=$(rd $U/clkscale_enable) spm=$(rd $U/spm_lvl)"
}

# Reader between /dev/kmsg (fd 3) and bash. It skips the backlog (the ring holds ~80k records and
# the container's init keeps adding more, draining it with read takes minutes), then copies every
# matching record (the same keywords as below, cut to 400 bytes) into a
# memory buffer (32 MiB cap) and on to bash as bash keeps up. When the kernel ring
# overwrites records before they were read, read() fails once with EPIPE and then goes on from the
# oldest record left; cat exits on that error (the old reader: after an I/O error storm the script
# saw no kernel line or resume again), this one writes "ufs-watch: kmsg overrun N" and goes on.
# It is started once, before any failure, and never execs anything afterwards.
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
exec 3<"$KMSG" || { log "cannot open $KMSG"; exit 1; }
if [ "$KMSG" = /dev/kmsg ]; then
	# bash must not read /dev/kmsg itself: it takes the fd for seekable (SEEK_CUR gives EINVAL,
	# not ESPIPE), reads a whole record with its " KEY=value" continuation lines into one static
	# buffer, cannot seek back, and hands the rest to the next read of ANY fd (seen: /proc/uptime
	# returning " SUBSYSTEM=ieee80211"). Through a pipe bash reads byte by byte.
	if command -v python3 >/dev/null; then
		exec 4< <(UFS_WATCH_LOG="$LOG" UFS_WATCH_DUMP_PORT="${UFS_WATCH_DUMP_PORT:-19999}" exec python3 -I -c "$KREADER")
	else   # fallback: blind after the first ring overrun
		while IFS= read -r -t 0.3 -u 3 _; do :; done
		exec 4< <(exec cat <&3)
	fi
	exec 3<&4 4<&-
fi
log "### ufs-watch $(rd /proc/sys/kernel/osrelease) start mem_sleep=\"$(rd /sys/power/mem_sleep)\" container=$( [ -e /etc/tb520fu/zui-sleep-with-container ] && echo kept-on-sleep || echo stopped-on-sleep )"
state "start" || dump

n=0; resumes=0; failed=0; gone=0; last=$(up); last=${last%.*}
while :; do
	IFS= read -r -t 60 -u 3 l; rc=$?
	if [ $rc -ne 0 ]; then
		if [ $rc -le 128 ]; then
			[ -f "$KMSG" ] && break        # end of a test dump
			# the reader is gone (should not happen); keep the state lines going
			[ "$gone" = 1 ] || { log "kmsg reader ended (rc=$rc), only state lines from here on"; gone=1; }
			nap 60                         # EOF returns at once: pace like a timeout
		fi
		l=""                               # timeout or EOF
	fi
	case "$l" in " "*) l="";; esac       # kmsg continuation (" SUBSYSTEM=...", " DEVICE=...")
	if [ -n "$l" ]; then
		m=${l#*;}
		case "$m" in
		*"should not be sleeping"*) ;;
		*ufs*|*UFS*|*"sd 0:"*|*scsi*|*"I/O error"*|*BTRFS*|*F2FS*|*EXT4-fs*|*"PM: "*|*"failed to suspend"*|*"returns -"*|*alarmtimer*|*adreno*|*"Some devices"*|*"ufs-stress:"*|*"ufs-watch:"*)
			n=$((n + 1))
			if [ $n -le $MAXLINES ]; then log "  k: ${l:0:300}"
			elif [ $n = $((MAXLINES + 1)) ]; then log "  (kernel line cap $MAXLINES reached, only state lines from here on)"
			fi;;
		esac
		case "$m" in
		"PM: suspend exit"*)
			resumes=$((resumes + 1))
			nap 3                          # give the resume work queue time to finish
			if ! state "resume $resumes"; then
				[ $failed = 0 ] && { log "FAIL after resume $resumes"; dump; }
				failed=1
			fi
			last=$(up); last=${last%.*};;
		esac
	fi
	now=$(up); now=${now%.*}
	if [ $((now - last)) -ge $HEARTBEAT ]; then
		state "awake" || { [ $failed = 0 ] && { log "FAIL while awake"; dump; }; failed=1; }
		last=$now
	fi
done
log "### end resumes=$resumes failed=$failed kernel_lines=$n"
exit $(( failed > 0 ? 1 : 0 ))
