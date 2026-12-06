#!/usr/bin/env bash
# Stores and reads the fixture replays through a local S3-compatible server
# (SeaweedFS in a container), including two uploaders racing for one anchor.
# Usage: examples/s3-store/smoke-test.sh   (needs docker or podman)
set -euo pipefail
cd "$(dirname "$0")"
docker=$(command -v docker || command -v podman)
port=18333
name=s3-store-smoke-test

cargo build --locked --release
bin=target/release/s3-store
fixtures=../../tests/fixtures
work=$(mktemp -d)
cleanup() { "$docker" rm -f "$name" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT

"$docker" run -d --rm --name "$name" -p "127.0.0.1:$port:8333" \
    docker.io/chrislusf/seaweedfs:latest server -dir=/data -s3 >/dev/null
for _ in $(seq 60); do
    curl -sf -X PUT "http://127.0.0.1:$port/replays" >/dev/null && break
    sleep 1
done

export AWS_ENDPOINT=http://127.0.0.1:$port AWS_ALLOW_HTTP=true
export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_REGION=us-east-1

expect() { # expect <output> <pattern>
    grep -q "$2" <<<"$1" || { echo "expected '$2' in:"; echo "$1"; exit 1; }
}

out=$("$bin" put s3://replays/a "$fixtures/g1.aoe2record" "$fixtures/g2.aoe2record" "$fixtures/g1.aoe2record")
echo "$out"
expect "$out" "anchor"
expect "$out" "stored"
expect "$out" "duplicate"
for f in g1 g2; do
    id=$(sha256sum "$fixtures/$f.aoe2record" | cut -c1-64)
    "$bin" get s3://replays/a "$id" -o "$work/$f.aoe2record" # verifies the content
done

# A new anchor takes over; replays stored earlier still decode.
printf x | cat "$fixtures/g1.aoe2record" - >"$work/new.aoe2record"
printf y | cat "$fixtures/g2.aoe2record" - >"$work/later.aoe2record"
out=$("$bin" put --new-anchor s3://replays/a "$work/new.aoe2record" "$work/later.aoe2record")
echo "$out"
expect "$out" "anchor .*new.aoe2record"
expect "$out" "stored .*later.aoe2record"
for f in "$fixtures/g1.aoe2record" "$fixtures/g2.aoe2record" "$work/later.aoe2record"; do
    id=$(sha256sum "$f" | cut -c1-64)
    "$bin" get s3://replays/a "$id" -o "$work/out.aoe2record"
done

# Two uploaders race for a new build's anchor: exactly one wins.
"$bin" put s3://replays/b "$fixtures/g1.aoe2record" >"$work/1" &
"$bin" put s3://replays/b "$fixtures/g2.aoe2record" >"$work/2" &
wait
cat "$work/1" "$work/2"
[ "$(cat "$work/1" "$work/2" | grep -c anchor)" = 1 ] || { echo "expected one anchor"; exit 1; }
for f in g1 g2; do
    id=$(sha256sum "$fixtures/$f.aoe2record" | cut -c1-64)
    "$bin" get s3://replays/b "$id" -o "$work/b-$f.aoe2record"
done
echo "ok"
