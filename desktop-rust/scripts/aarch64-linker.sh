#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
set -euo pipefail

# Optional arm64 sysroot: $TB520FU_ARM64_SYSROOT_LIB, or a (gitignored) .arm64-sysroot
# symlink at the repository root. Without one, the cross gcc's own libraries are used.
# If TB520FU_ARM64_SYSROOT_LIB is explicitly set (or .arm64-sysroot exists) but lacks
# Scrt1.o, fail immediately instead of silently linking against host libraries.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
DEFAULT_SYSROOT_MARKER="${REPO_ROOT}/.arm64-sysroot"
CC_BIN="${TB520FU_AARCH64_GCC:-aarch64-linux-gnu-gcc}"

USE_SYSROOT=0
if [[ -n "${TB520FU_ARM64_SYSROOT_LIB:-}" ]]; then
    SYSROOT_LIB="${TB520FU_ARM64_SYSROOT_LIB}"
    if [[ ! -d "${SYSROOT_LIB}" || ! -f "${SYSROOT_LIB}/Scrt1.o" ]]; then
        echo "aarch64-linker.sh: missing Scrt1.o in TB520FU_ARM64_SYSROOT_LIB='${SYSROOT_LIB}'" >&2
        exit 1
    fi
    USE_SYSROOT=1
elif [[ -e "${DEFAULT_SYSROOT_MARKER}" || -L "${DEFAULT_SYSROOT_MARKER}" ]]; then
    SYSROOT_LIB="${DEFAULT_SYSROOT_MARKER}/usr/aarch64-linux-gnu/lib"
    if [[ ! -d "${SYSROOT_LIB}" || ! -f "${SYSROOT_LIB}/Scrt1.o" ]]; then
        echo "aarch64-linker.sh: broken .arm64-sysroot (missing '${SYSROOT_LIB}/Scrt1.o')" >&2
        exit 1
    fi
    USE_SYSROOT=1
fi

RUNTIME_BASE="${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}"
UID_NUM="$(id -u)"
FC_STUB_DIR="${RUNTIME_BASE}/tb520fu-arm64-fc-stub-${UID_NUM}"

if [[ -L "${FC_STUB_DIR}" ]]; then
    echo "aarch64-linker.sh: refusing symlink stub directory '${FC_STUB_DIR}'" >&2
    exit 1
fi
mkdir -p -m 0700 "${FC_STUB_DIR}"
if [[ ! -O "${FC_STUB_DIR}" ]]; then
    echo "aarch64-linker.sh: stub directory '${FC_STUB_DIR}' is not owned by uid ${UID_NUM}" >&2
    exit 1
fi
chmod 0700 "${FC_STUB_DIR}"

if [[ ! -f "${FC_STUB_DIR}/libfontconfig.so" || ! -f "${FC_STUB_DIR}/libfontconfig.so.1" ]]; then
    TMP_C="${FC_STUB_DIR}/fc_stub.$$.c"
    TMP_SO="${FC_STUB_DIR}/libfontconfig.so.1.$$"
    TMP_LNK="${FC_STUB_DIR}/libfontconfig.so.$$"
    cat > "${TMP_C}" <<'EOF'
void FcCharSetAddChar(void) {}
void FcCharSetCreate(void) {}
void FcCharSetDestroy(void) {}
void FcConfigBuildFonts(void) {}
void FcConfigDestroy(void) {}
void FcConfigGetFonts(void) {}
void FcConfigSubstitute(void) {}
void FcFontMatch(void) {}
void FcFontRenderPrepare(void) {}
void FcFontSetDestroy(void) {}
void FcFontSort(void) {}
void FcInitLoadConfig(void) {}
void FcLangSetAdd(void) {}
void FcLangSetCreate(void) {}
void FcLangSetDestroy(void) {}
void FcPatternAddCharSet(void) {}
void FcPatternAddLangSet(void) {}
void FcPatternAddString(void) {}
void FcPatternCreate(void) {}
void FcPatternDestroy(void) {}
void FcPatternGetInteger(void) {}
void FcPatternGetString(void) {}
void FcPatternReference(void) {}
EOF
    "${CC_BIN}" -shared -nostdlib -fPIC -Wl,-soname,libfontconfig.so.1 \
        -o "${TMP_SO}" "${TMP_C}"
    rm -f "${TMP_C}"
    mv -f "${TMP_SO}" "${FC_STUB_DIR}/libfontconfig.so.1"
    ln -sf libfontconfig.so.1 "${TMP_LNK}"
    mv -Tf "${TMP_LNK}" "${FC_STUB_DIR}/libfontconfig.so"
fi

if [[ "${USE_SYSROOT}" -eq 1 ]]; then
    exec "${CC_BIN}" -B"${SYSROOT_LIB}" -L"${SYSROOT_LIB}" -L"${FC_STUB_DIR}" -Wl,--allow-shlib-undefined "$@"
else
    exec "${CC_BIN}" -L"${FC_STUB_DIR}" -Wl,--allow-shlib-undefined "$@"
fi
