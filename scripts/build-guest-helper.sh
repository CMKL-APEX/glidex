#!/usr/bin/env bash
# The guest programs as guests get them: glidex-meta, the metadata relay
# (spec/29-workload-identity.md W15, W16, W18), and glidex-agent, the guest
# agent (spec/33-agent-sandboxes.md D26). Static (musl) for x86_64 and
# aarch64, linked by Rust's rust-lld, each under its size limit. Writes
# <program>-<arch>, their units and their SHA256SUMS into <out> (default
# out/). CI's guest-helper job and the release workflow run it.
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:-out}
mkdir -p "$out"
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
# Each program and its limit in bytes: they go base64 into every seed.
declare -A limit=([glidex-meta]=1048576 [glidex-agent]=1048576)
for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    v="CARGO_TARGET_$(echo "$t" | tr 'a-z-' 'A-Z_')_LINKER"
    env "$v=rust-lld" cargo build --release --locked -p glidex-meta -p glidex-agent --target "$t"
    for p in glidex-meta glidex-agent; do
        b="target/$t/release/$p"
        file "$b"
        file "$b" | grep -Eq 'statically linked|static-pie linked' || { echo "$b is not static" >&2; exit 1; }
        size=$(stat -c %s "$b")
        [ "$size" -lt "${limit[$p]}" ] || { echo "$b is $size bytes" >&2; exit 1; }
        cp "$b" "$out/$p-${t%%-*}"
    done
done
cp crates/glidex-meta/glidex-meta.service crates/glidex-agent/glidex-agent.service "$out/"
(cd "$out" && sha256sum glidex-meta-* glidex-agent-* glidex-meta.service glidex-agent.service | tee SHA256SUMS)
