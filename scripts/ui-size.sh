#!/usr/bin/env bash
# Accepted production baselines for size reporting. Raw allows 3% for ordinary
# compiler/build variation; Brotli has an explicit user-approved ceiling below.
# Raising either ceiling needs a reason in the commit message.
set -euo pipefail
cd "$(dirname "$0")/.."
# Retain typed views: erase_components made ordinary live snapshots clear and
# rebuild attributes/SVG innerHTML. Accept the measured runtime/size tradeoff;
# the 8 MB / 2 MB targets below remain goals, not a reason to regress input.
# 2026-11-14: raised for the UI that landed since (126 UI commits: batch
# starts, capture and Up next, session goals, browser Back, transcript times
# and more), measured from the Linux release build.
# 2026-11-21: the release with recovery status and guarded controls measures
# 326,355 raw bytes and 1,319 Brotli bytes above their accepted baselines.
# After simplifying the banner and
# sharing JSON serialization, record the measured Linux release raw size;
# the compressed build still fits its existing allowance below.
# 2026-11-26: cache-lifetime/keep-warm settings, waiting status and cost
# breakdown, combined with quiet-turn trim controls, measure 11,528,007 raw
# bytes after sharing the existing Settings field renderers. Retain these
# controls rather than remove functionality to fit the previous allowance.
# 2026-11-28: versioned project-contract schemas, provenance and the revision
# editor add 117,414 raw / 21,876 Brotli bytes to the preceding integrated UI.
# Record the measured Linux release rather than remove typed policy validation
# or revision history to fit the older allowance.
# 2026-11-30: topology and throughput controls plus session/role subagent
# model choices measure 12,364,606 raw / 3,067,218 Brotli in Linux release.
# Share the form/menu picker and catalog loader; retain Transition so loading
# model suggestions does not detach the focused form. Keep the usual 3%.
# 2026-12-04: the integrated on-demand task process/file/tail inspector adds
# 51,975 raw bytes to the preceding UI. Its packaged Linux release measures
# 12,741,064 raw bytes (5,519 over the former allowance), while 3,147,963
# Brotli bytes still fit the existing compressed allowance. Retain the
# requested inspection controls and record the measured raw baseline.
accepted_raw=12741064
# 2026-11-26: adding worker compile-cache settings/statistics and confirmed
# build-folder cleanup to keep-warm measures 11,588,494 raw / 2,888,277 Brotli
# bytes in the Linux release build, within the existing allowance below.
# 2026-11-21: aliases add creation/switch controls and per-account transcript
# metadata. After sharing Settings renderers, the measured Linux release is
# 2,790,904 bytes Brotli (82,824 above the previous accepted build); raw WASM
# still fits its existing allowance, so retain that baseline.
# The same combined Linux release measures 2,874,984 Brotli bytes.
accepted_br=3067218
# 2026-12-06: deliberate user-approved increase for group-header launch and
# the next few features. Its measured Linux release is 3,166,871 Brotli bytes.
# This is the exact ceiling, not a baseline with another 3% added on top.
ceiling_br=3200000
dist=${UI_DIST:-crates/c6-ui/dist}
shopt -s nullglob
wasm=("$dist"/*_bg.wasm)
if ((${#wasm[@]} == 0)); then
    echo 'ui-size: no built UI; skipped (make ui to measure it)'
    exit 0
fi
if ((${#wasm[@]} != 1)); then
    echo "ui-size: expected one wasm in $dist; run make ui to replace stale output" >&2
    exit 1
fi
file=${wasm[0]}
if [[ ! -f "$file.br" ]]; then
    echo "ui-size: missing $file.br; run make ui to precompress the UI" >&2
    exit 1
fi
status=0
measure() {
    local label=$1 file=$2 accepted=$3 target=$4 bytes ceiling delta
    bytes=$(wc -c < "$file")
    ceiling=${5:-$(((accepted * 103 + 99) / 100))}
    delta=$((bytes - accepted))
    printf 'ui-size: %s %d bytes (%+d vs accepted %d; ceiling %d; target %d)\n' \
        "$label" "$bytes" "$delta" "$accepted" "$ceiling" "$target"
    if ((bytes > ceiling)); then
        echo "ui-size: $label exceeds the UI size ceiling; shrink it or explain a budget increase in the commit" >&2
        status=1
    fi
}
measure raw "$file" "$accepted_raw" 8000000
measure brotli "$file.br" "$accepted_br" 2000000 "$ceiling_br"
exit "$status"
