#!/usr/bin/env bash
# Size telemetry only. Asset completeness and provenance are enforced separately
# by ui-artifact.py; no raw or compressed byte count can fail this report.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 0
dist=${UI_DIST:-crates/c6-ui/dist}
shopt -s nullglob
wasm=("$dist"/*_bg.wasm)
if ((${#wasm[@]} != 1)) || [[ ! -f "${wasm[0]}.br" ]]; then
    echo 'ui-size: measurement unavailable (need one WASM and its Brotli sidecar); not gated'
    exit 0
fi

# Last recorded accepted production build, used offline or when CI cannot
# retrieve the previous successful main build. These are measurements, not limits.
previous_raw=12948602
previous_br=3199549
previous_label='recorded accepted build 73967bb6 (fallback, not necessarily the latest)'
if [[ -n ${UI_SIZE_PREVIOUS_DIST:-} ]]; then
    previous=("$UI_SIZE_PREVIOUS_DIST"/*_bg.wasm)
    if ((${#previous[@]} == 1)) && [[ -f "${previous[0]}.br" ]]; then
        previous_raw=$(wc -c < "${previous[0]}")
        previous_br=$(wc -c < "${previous[0]}.br")
        previous_label="previous accepted build ${UI_SIZE_PREVIOUS_COMMIT:-unknown}"
    else
        echo 'ui-size: previous artifact unavailable; using recorded measurements'
    fi
fi

measure() {
    local label=$1 file=$2 previous=$3 bytes
    if ! bytes=$(wc -c < "$file"); then
        echo "ui-size: $label measurement unavailable; not gated"
        return 0
    fi
    printf 'ui-size: %s %d bytes (%+d vs %s: %d bytes); tracked, not gated\n' \
        "$label" "$bytes" "$((bytes - previous))" "$previous_label" "$previous"
}
measure raw "${wasm[0]}" "$previous_raw"
measure brotli "${wasm[0]}.br" "$previous_br"
exit 0
