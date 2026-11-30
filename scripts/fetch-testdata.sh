#!/usr/bin/env bash
# Download a small subset of real replays into testdata/ (gitignored).
# Usage: scripts/fetch-testdata.sh [count] [gs-prefix]
set -euo pipefail

COUNT="${1:-5}"
PREFIX="${2:-gs://aoe2-tournament-replays/tcc3/}"
MARKER="cea459b105db7b43"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/testdata"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$OUT"
mapfile -t urls < <(gsutil ls "$PREFIX" | grep '\.zip$' | head -n "$COUNT")
for url in "${urls[@]}"; do
    name="$(basename "$url" .zip)"
    gsutil -q cp "$url" "$TMP/$name.zip"
    mkdir -p "$TMP/$name"
    unzip -qo "$TMP/$name.zip" '*.aoe2record' -d "$TMP/$name" || true
    find "$TMP/$name" -name '*.aoe2record' -print0 | while IFS= read -r -d '' f; do
        # Padded fake replays from the replay packer lack the end marker.
        if [[ "$(tail -c 8 "$f" | xxd -p)" != "$MARKER" ]]; then
            echo "skip (no end marker): $(basename "$f")"
            continue
        fi
        mv "$f" "$OUT/${name}__$(basename "$f")"
    done
done

# Multi-chapter sample from aoe2rec.
curl -sSfL -o "$OUT/Fallingstar_vs_Eden_multichapter.aoe2record" \
    https://raw.githubusercontent.com/aoe2ct/aoe2rec/main/crates/aoe2rec/Fallingstar_vs_Eden_multichapter.aoe2record

ls -la "$OUT"
