#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# 上机测帧时间（docs/REWORK.md「怎么测」）。
#
#   scripts/perf-run.sh <标签>                          # 默认：只统计，不同步等 GPU
#   EXTRA_ENV=TB520FU_PERF_SYNC=1 scripts/perf-run.sh x  # 每帧提交后等 GPU，得到 gpu_time[id]（会改变节奏，只用于诊断）
#   scripts/perf-run.sh x | python3 -I scripts/perf-agg.py   # 汇总成一张表
#
# 做的事：把本机刚编出来的 target/.../tb520fu-shell 拷到平板 ~/tb520fu-shell.perf，
# 若会话锁着先解锁（锁屏时下拉面板根本不显示，测不到），停掉正式外壳服务，
# 用 systemd-run 临时单元带 TB520FU_PERF=1 跑测试版，开合控制台 5 次、开一个 foot 再开合一次并 grim 截两张图，
# 然后停测试版、启动正式服务、按原样重新锁屏，最后把测试版的 journal 打出来。
# 截图存到 $OUT（默认 target/perf-shots/，target/ 不进 git）。
# GOV=xxx 可临时换 GPU devfreq 调频器；这台只有 userspace / simple_ondemand，没有 performance。
set -euo pipefail

LABEL="${1:-run}"
TARGET_USER="${TB520FU_USER:-debian}"
TARGET_HOST="${TB520FU_HOST:-yoga-tb520fu.local}"
SSH_STRICT="${TB520FU_SSH_STRICT:-accept-new}"
EXTRA_ENV_VAL="${EXTRA_ENV:-}"
GOV_VAL="${GOV:-}"

if [[ ! "${LABEL}" =~ ^[A-Za-z0-9._-]+$ || "${LABEL}" == *..* ]]; then
    echo "perf-run.sh: invalid LABEL='${LABEL}' (allowed: [A-Za-z0-9._-]+, no '..')" >&2
    exit 2
fi
if [[ ! "${TARGET_USER}" =~ ^[a-z_][a-z0-9_-]*$ ]]; then
    echo "perf-run.sh: invalid TB520FU_USER='${TARGET_USER}'" >&2
    exit 2
fi
if [[ "${TARGET_HOST}" == -* || ! "${TARGET_HOST}" =~ ^[A-Za-z0-9._:-]+$ ]]; then
    echo "perf-run.sh: invalid TB520FU_HOST='${TARGET_HOST}'" >&2
    exit 2
fi
if [[ -n "${GOV_VAL}" && ! "${GOV_VAL}" =~ ^[A-Za-z0-9_-]+$ ]]; then
    echo "perf-run.sh: invalid GOV='${GOV_VAL}'" >&2
    exit 2
fi
if [[ -n "${EXTRA_ENV_VAL}" && ! "${EXTRA_ENV_VAL}" =~ ^[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_.:/-]+$ ]]; then
    echo "perf-run.sh: invalid EXTRA_ENV='${EXTRA_ENV_VAL}' (expected KEY=VALUE)" >&2
    exit 2
fi
case "${SSH_STRICT}" in
    yes|accept-new|no) ;;
    *)
        echo "perf-run.sh: invalid TB520FU_SSH_STRICT='${SSH_STRICT}'" >&2
        exit 2
        ;;
esac

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-${REPO}/target/perf-shots}"
mkdir -p "${OUT}"

SSH_OPTS=(
    -i "${HOME}/.ssh/tb520fu_debug"
    -o ConnectTimeout=6
    -o BatchMode=yes
    -o "StrictHostKeyChecking=${SSH_STRICT}"
    -o LogLevel=ERROR
)
REMOTE_DST="${TARGET_USER}@${TARGET_HOST}"

scp "${SSH_OPTS[@]}" "${REPO}/target/aarch64-unknown-linux-gnu/release/tb520fu-shell" "${REMOTE_DST}:/home/${TARGET_USER}/tb520fu-shell.perf"
timeout 110 ssh "${SSH_OPTS[@]}" "${REMOTE_DST}" \
    "LABEL=${LABEL}" "EXTRA_ENV=${EXTRA_ENV_VAL}" "GOV=${GOV_VAL}" "TARGET_USER=${TARGET_USER}" bash -s <<'REMOTE'
set -u
UID_NUM="$(id -u)"
HOME_DIR="/home/${TARGET_USER}"
export XDG_RUNTIME_DIR="/run/user/${UID_NUM}"
export DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/${UID_NUM}/bus"
export NIRI_SOCKET="$(ls "/run/user/${UID_NUM}"/niri.*.sock 2>/dev/null | head -1)"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}"

S="$(loginctl list-sessions --no-legend | awk -v u="${TARGET_USER}" '$3==u && /seat0/ {print $1; exit}')"
WAS_LOCKED="$(loginctl show-session "$S" -p LockedHint --value 2>/dev/null || echo no)"
U="tb520fu-shell-perf-${LABEL}-$$"
GPU="/sys/class/devfreq/3d00000.gpu"
OLDGOV="$(cat "${GPU}/governor")"
CLEANED=0

cleanup_remote() {
    if [ "${CLEANED}" -eq 1 ]; then
        return
    fi
    CLEANED=1
    if [ -n "${GOV:-}" ] && [ -n "${OLDGOV:-}" ]; then
        echo "${OLDGOV}" | sudo -n tee "${GPU}/governor" >/dev/null 2>&1 || true
    fi
    systemctl --user stop "${U}.service" 2>/dev/null || true
    systemctl --user start tb520fu-shell.service 2>/dev/null || true
    sleep 2
    if [ "${WAS_LOCKED}" = "yes" ]; then
        /usr/local/bin/tb520fu-shell lock 2>/dev/null || true
        sleep 1
    fi
}
trap cleanup_remote EXIT INT TERM HUP

if [ "${WAS_LOCKED}" = "yes" ]; then
    /usr/local/bin/tb520fu-shell unlock
    sleep 2.5
fi
if [ -n "${GOV:-}" ]; then
    echo "${GOV}" | sudo -n tee "${GPU}/governor" >/dev/null
fi
systemctl --user stop tb520fu-shell.service
if [ -n "${EXTRA_ENV:-}" ]; then
    systemd-run --user --quiet "--unit=${U}" -E TB520FU_PERF=1 -E "${EXTRA_ENV}" "${HOME_DIR}/tb520fu-shell.perf"
else
    systemd-run --user --quiet "--unit=${U}" -E TB520FU_PERF=1 "${HOME_DIR}/tb520fu-shell.perf"
fi
sleep 3
for i in 1 2 3 4; do
    "${HOME_DIR}/tb520fu-shell.perf" console
    sleep 1.6
    "${HOME_DIR}/tb520fu-shell.perf" console
    sleep 1.4
done
niri msg action spawn -- foot -e sh -c 'ls --color=always -la /usr/bin | head -120; sleep 9'
sleep 1.5
"${HOME_DIR}/tb520fu-shell.perf" console
sleep 1.5
grim "${XDG_RUNTIME_DIR}/shot-open.png" 2>/dev/null || true
sleep 0.3
"${HOME_DIR}/tb520fu-shell.perf" console
sleep 1.2
grim "${XDG_RUNTIME_DIR}/shot-closed.png" 2>/dev/null || true
echo "gpu governor during run: $(cat "${GPU}/governor") cur_freq=$(cat "${GPU}/cur_freq")"
systemctl --user is-active "${U}.service" || echo "!!! test shell died"
cleanup_remote
echo "gpu governor restored: $(cat "${GPU}/governor")"
echo "restored: shell=$(systemctl --user is-active tb520fu-shell.service) locked=$(loginctl show-session "$S" -p LockedHint --value) (was ${WAS_LOCKED})"
journalctl --user -u "${U}.service" --no-pager -o cat --since "-70s" | grep -v -E '^(Started|Stopp)' || true
REMOTE

REMOTE_UID="$(ssh "${SSH_OPTS[@]}" "${REMOTE_DST}" 'id -u' 2>/dev/null || echo 1000)"
scp "${SSH_OPTS[@]}" \
    "${REMOTE_DST}:/run/user/${REMOTE_UID}/shot-open.png" \
    "${REMOTE_DST}:/run/user/${REMOTE_UID}/shot-closed.png" \
    "${OUT}/" 2>/dev/null \
  && for f in open closed; do mv -f "${OUT}/shot-${f}.png" "${OUT}/${LABEL}-${f}.png"; done \
  && echo "截图：${OUT}/${LABEL}-open.png  ${OUT}/${LABEL}-closed.png" >&2
