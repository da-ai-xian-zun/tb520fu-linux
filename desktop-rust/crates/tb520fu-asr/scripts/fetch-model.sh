#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Download and SHA-256-verify the streaming ASR model + sherpa-onnx v2.0.3 shared CPU runtime
# for `tb520fu-asr` (default destination: /usr/share/tb520fu-asr/model).
set -euo pipefail

DEST_DIR="/usr/share/tb520fu-asr/model"
PRESET="x-asr-punct"
TARGET_ARCH="$(uname -m)"
WITH_RUNTIME=1
CACHE_DIR=""

usage() {
    cat <<'EOF'
Usage: fetch-model.sh [--model-dir DIR] [--preset NAME] [--arch x86_64|aarch64] [--cache-dir DIR] [--skip-runtime] [DEST_DIR]
Presets: x-asr-punct (default, 480ms Zh/En streaming + built-in punctuation) | zipformer-bilingual | zipformer-small | paraformer
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --model-dir) DEST_DIR="${2:?missing path}"; shift 2 ;;
        --preset) PRESET="${2:?missing preset}"; shift 2 ;;
        --arch) TARGET_ARCH="${2:?missing arch}"; shift 2 ;;
        --cache-dir) CACHE_DIR="${2:?missing path}"; shift 2 ;;
        --skip-runtime) WITH_RUNTIME=0; shift ;;
        -h|--help) usage; exit 0 ;;
        -*) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
        *) DEST_DIR="$1"; shift ;;
    esac
done

SHERPA_VER="2.0.3"
MODEL_BASE="https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models"
LIB_BASE="https://github.com/k2-fsa/sherpa-onnx/releases/download/v${SHERPA_VER}"

case "$PRESET" in
    zipformer-bilingual)
        MODEL_STEM="sherpa-onnx-streaming-zipformer-bilingual-zh-en-2023-02-20"
        MODEL_SHA="27ffbd9ee24ad186d99acc2f6354d7992b27bcab490812510665fa8f9389c5f8"
        KEEP_FILES=("encoder-epoch-99-avg-1.int8.onnx" "decoder-epoch-99-avg-1.onnx" "joiner-epoch-99-avg-1.int8.onnx" "tokens.txt" "bpe.vocab" "README.md")
        ;;
    zipformer-small)
        MODEL_STEM="sherpa-onnx-streaming-zipformer-small-bilingual-zh-en-2023-02-16"
        MODEL_SHA="2b7c63322b32e5e0f2526043a1103366119ca58dd615cd7105a37c01db9553d7"
        KEEP_FILES=("encoder-epoch-99-avg-1.int8.onnx" "decoder-epoch-99-avg-1.onnx" "joiner-epoch-99-avg-1.int8.onnx" "tokens.txt")
        ;;
    x-asr-punct)
        MODEL_STEM="sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-int8-2026-06-05"
        MODEL_SHA="fa5f63d618e5a01526e275a358bb7772e403f84808a4769fba52cffd8160bf74"
        KEEP_FILES=("encoder.int8.onnx" "decoder.onnx" "joiner.int8.onnx" "tokens.txt" "README.md")
        ;;
    paraformer)
        MODEL_STEM="sherpa-onnx-streaming-paraformer-bilingual-zh-en"
        MODEL_SHA="5462a1fce42693deae572af1e8c4687124b12aa85fe61ff4d3168bb5280e205f"
        KEEP_FILES=("encoder.int8.onnx" "decoder.int8.onnx" "tokens.txt" "README.md")
        ;;
    *) echo "Unsupported --preset '$PRESET'" >&2; exit 2 ;;
esac

case "$TARGET_ARCH" in
    x86_64|amd64)
        LIB_STEM="sherpa-onnx-v${SHERPA_VER}-linux-x64-shared-lib"
        LIB_SHA="898e710a00ae0ed64e82d8696f65e40969e18c65e664b41fa80c52c4d865bd33"
        ;;
    aarch64|arm64)
        LIB_STEM="sherpa-onnx-v${SHERPA_VER}-linux-aarch64-shared-cpu-lib"
        LIB_SHA="e67c22b1d06a20cd5e1577d14be2d80d9be7cf555dc0732b9af3dbc37843a5dc"
        ;;
    *) [[ "$WITH_RUNTIME" -eq 0 ]] || { echo "Unsupported arch '$TARGET_ARCH'" >&2; exit 2; } ;;
esac

CURL_ARGS=(-fL --retry 3 --connect-timeout 20)
[[ -n "${CURL_USER_AGENT:-${UA:-}}" ]] && CURL_ARGS+=(-A "${CURL_USER_AGENT:-${UA:-}}")

WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/tb520fu-asr-fetch.XXXXXX")"
trap 'rm -rf "$WORK_TMP"' EXIT

fetch_and_verify() {
    local url="$1" fname="$2" sha="$3" out="$WORK_TMP/$2"
    if [[ -n "$CACHE_DIR" && -f "$CACHE_DIR/$fname" ]]; then
        echo "==> Using cached $CACHE_DIR/$fname"
        out="$CACHE_DIR/$fname"
    else
        echo "==> Downloading $url"
        curl "${CURL_ARGS[@]}" -o "$out" "$url"
        [[ -n "$CACHE_DIR" ]] && { mkdir -p "$CACHE_DIR"; cp -f "$out" "$CACHE_DIR/$fname"; }
    fi
    echo "==> Verifying SHA-256 of $fname"
    echo "${sha}  ${out}" | sha256sum -c - >/dev/null
    FETCHED_PATH="$out"
}

fetch_and_verify "${MODEL_BASE}/${MODEL_STEM}.tar.bz2" "${MODEL_STEM}.tar.bz2" "$MODEL_SHA"
STAGE_DIR="$WORK_TMP/stage"
mkdir -p "$STAGE_DIR/test_wavs"

EXTRACT_PATHS=("${MODEL_STEM}/test_wavs/0.wav")
for f in "${KEEP_FILES[@]}"; do EXTRACT_PATHS+=("${MODEL_STEM}/${f}"); done
tar -xjf "$FETCHED_PATH" -C "$WORK_TMP" "${EXTRACT_PATHS[@]}"

for f in "${KEEP_FILES[@]}"; do install -m 0644 "$WORK_TMP/${MODEL_STEM}/${f}" "$STAGE_DIR/${f}"; done
install -m 0644 "$WORK_TMP/${MODEL_STEM}/test_wavs/0.wav" "$STAGE_DIR/test_wavs/0.wav"

if [[ "$WITH_RUNTIME" -eq 1 ]]; then
    fetch_and_verify "${LIB_BASE}/${LIB_STEM}.tar.bz2" "${LIB_STEM}.tar.bz2" "$LIB_SHA"
    tar -xjf "$FETCHED_PATH" -C "$WORK_TMP"
    mkdir -p "$STAGE_DIR/lib"
    install -m 0755 "$WORK_TMP/${LIB_STEM}/lib/libsherpa-onnx-c-api.so" "$STAGE_DIR/lib/libsherpa-onnx-c-api.so"
    install -m 0755 "$WORK_TMP/${LIB_STEM}/lib/libonnxruntime.so" "$STAGE_DIR/lib/libonnxruntime.so"
fi

mkdir -p "$DEST_DIR"
rm -f "$DEST_DIR"/*.onnx "$DEST_DIR/tokens.txt" "$DEST_DIR/bpe.vocab" "$DEST_DIR/README.md"
cp -rf "$STAGE_DIR"/. "$DEST_DIR"/
echo "==> Installed ${MODEL_STEM} into ${DEST_DIR}"
du -sh "$DEST_DIR"
