#!/usr/bin/env sh
# Build a minimal Debian 12 (bookworm) rootfs tarball using `mmdebstrap` and a
# GPG-verified Debian mirror (`spec/containerization-with-podman/index.md`).
#
#   containers/base/mmdebstrap-bookworm.sh [output-tar]
#
# Owner for security updates: DHCW Integration Hub Platform Maintainers.
set -eu

script_dir="$(cd "$(dirname "$0")" && pwd)"
out_tar="${1:-${script_dir}/debian-bookworm-base.tar}"
suite="${DEBIAN_SUITE:-bookworm}"
mirror="${DEBIAN_MIRROR:-https://deb.debian.org/debian}"
keyring="${DEBIAN_KEYRING:-/usr/share/keyrings/debian-archive-keyring.gpg}"
include_list="$(grep -vE '^(#|[[:space:]]*$)' "${script_dir}/packages.list" | paste -sd, -)"

if ! command -v mmdebstrap >/dev/null 2>&1; then
    echo "error: mmdebstrap is required (apt install mmdebstrap debian-archive-keyring)" >&2
    exit 1
fi
if [ ! -f "$keyring" ]; then
    echo "error: Debian archive keyring not found at $keyring" >&2
    exit 1
fi

mmdebstrap \
    --mode=unshare \
    --variant=custom \
    --include="$include_list" \
    --keyring="$keyring" \
    --dpkgopt='path-exclude=/usr/share/doc/*' \
    --dpkgopt='path-exclude=/usr/share/man/*' \
    --dpkgopt='path-exclude=/usr/share/locale/*' \
    "$suite" \
    "$out_tar" \
    "$mirror"

echo "Built $out_tar from $mirror ($suite)"
echo "Import into Podman with: podman import --change 'USER 5678:5678' '$out_tar' localhost/ihb-rs/debian-base:${suite}"
