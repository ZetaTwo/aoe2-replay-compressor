#!/usr/bin/env bash
# Benchmark each encoding step by building with increasing feature sets:
#   preflate (no features) -> +transpose -> +delta (default),
# then the default build with re-deflated instead of preflate headers.
# Usage: scripts/bench-steps.sh [paths...]   (default: testdata)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
PATHS=("${@:-testdata}")
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT

STEPS=(preflate transpose delta redeflate)
declare -A FEATURES=(
    [preflate]="--no-default-features --features cli"
    [transpose]="--no-default-features --features cli,transpose"
    [delta]=""
)

for step in "${STEPS[@]}"; do
    echo "== building and benchmarking: $step" >&2
    if [[ $step == redeflate ]]; then
        "target/steps-delta/release/aoe2-replay-compressor" bench --headers redeflate "${PATHS[@]}" |
            tee "$OUT/$step.txt" >&2
        continue
    fi
    # shellcheck disable=SC2086 # feature flags are intentionally word-split
    cargo build --release --quiet ${FEATURES[$step]} --target-dir "target/steps-$step"
    "target/steps-$step/release/aoe2-replay-compressor" bench "${PATHS[@]}" | tee "$OUT/$step.txt" >&2
done

# Totals rows look like: method plain% ... (bytes pct time) for plain, then the build's body.
echo
printf '%-14s %18s %18s %18s %18s %18s\n' method plain preflate +transpose +delta redeflate
for method in zstd-3 zstd-19 zstd-22-long xz-9e; do
    row=$(awk -v m="$method" '$1 == m && $2 ~ /^[0-9]+$/ { printf "%11d %6s", $2, $3 }' "$OUT/preflate.txt")
    for step in "${STEPS[@]}"; do
        row+=$(awk -v m="$method" '$1 == m && $2 ~ /^[0-9]+$/ { printf " %11d %6s", $5, $6 }' "$OUT/$step.txt")
    done
    printf '%-14s %s\n' "$method" "$row"
done
grep '^encode' "$OUT"/*.txt | sed "s|$OUT/||"
