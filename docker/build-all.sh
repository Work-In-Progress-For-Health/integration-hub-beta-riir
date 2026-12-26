#!/usr/bin/env sh
# Build every OCI image from the shared root `Containerfile`
# (spec/containerization-with-podman/index.md, spec/18-deployment.md §2.4).
#
#   docker/build-all.sh [tag]
set -eu

tag="${1:-dev}"
cd "$(dirname "$0")/.."

toolchain_image="localhost/ihb-rs/toolchain:${tag}"
printf '=== toolchain (%s)\n' "$toolchain_image"
podman build \
    --format oci \
    -f Containerfile \
    --target toolchain \
    -t "$toolchain_image" \
    .

# The binary names, read from the manifests rather than listed here, so a
# new service cannot be forgotten.
binaries="$(awk '/^\[\[bin\]\]/{f=1; next} f&&/^name = /{gsub(/"/,""); print $3; f=0}' crates/*/Cargo.toml | sort)"

for binary in $binaries; do
    printf '=== %s\n' "$binary"
    podman build \
        --format oci \
        -f Containerfile \
        --build-arg "TOOLCHAIN_IMAGE=$toolchain_image" \
        --build-arg "BIN=$binary" \
        -t "ihb-rs/$binary:$tag" \
        .
done

printf '\nbuilt %s images\n' "$(printf '%s\n' "$binaries" | wc -l | tr -d ' ')"
