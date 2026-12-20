#!/usr/bin/env bash
# glidex-meta, the guest helper, as guests get it (spec/29-workload-identity.md
# W15, W16, W18): static (musl) for x86_64 and aarch64, linked by Rust's
# rust-lld, under 1 MiB each. Writes glidex-meta-<arch>, its unit
# glidex-meta.service and their SHA256SUMS into <out> (default out/).
# CI's guest-helper job and the release workflow run it.
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:-out}
mkdir -p "$out"
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    v="CARGO_TARGET_$(echo "$t" | tr 'a-z-' 'A-Z_')_LINKER"
    env "$v=rust-lld" cargo build --release --locked -p glidex-meta --target "$t"
    b="target/$t/release/glidex-meta"
    file "$b"
    file "$b" | grep -Eq 'statically linked|static-pie linked' || { echo "$b is not static" >&2; exit 1; }
    size=$(stat -c %s "$b")
    [ "$size" -lt 1048576 ] || { echo "$b is $size bytes" >&2; exit 1; }
    cp "$b" "$out/glidex-meta-${t%%-*}"
done
cp crates/glidex-meta/glidex-meta.service "$out/"
(cd "$out" && sha256sum glidex-meta-* glidex-meta.service | tee SHA256SUMS)
