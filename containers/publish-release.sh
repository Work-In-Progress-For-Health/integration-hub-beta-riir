#!/usr/bin/env sh
# Verify and publish a signed OCI release bundle to any replaceable OCI registry
# (e.g. self-hosted `zot` or Azure Container Registry).
#
# Implements `spec/containerization-with-podman/index.md` ("Verify and publish").
#
#   containers/publish-release.sh \
#     --bundle <dir> \
#     --allowed-signers <file> \
#     --signer <id> \
#     --target <registry/repo:tag> \
#     [--tls-verify=true|false]
set -eu

script_dir="$(cd "$(dirname "$0")" && pwd)"
bundle=""
allowed_signers=""
signer=""
target=""
tls_verify="true"

while [ $# -gt 0 ]; do
    case "$1" in
        --bundle) bundle="$2"; shift 2 ;;
        --allowed-signers) allowed_signers="$2"; shift 2 ;;
        --signer) signer="$2"; shift 2 ;;
        --target) target="$2"; shift 2 ;;
        --tls-verify=*) tls_verify="${1#--tls-verify=}"; shift ;;
        *) echo "usage: $0 --bundle <dir> --allowed-signers <file> --signer <id> --target <registry/repo:tag> [--tls-verify=true|false]" >&2; exit 2 ;;
    esac
done

if [ -z "$bundle" ] || [ -z "$allowed_signers" ] || [ -z "$signer" ] || [ -z "$target" ]; then
    echo "error: --bundle, --allowed-signers, --signer, and --target are required" >&2
    exit 2
fi

temp_tag="localhost/ihb-rs/publish-stage:$$"
"${script_dir}/verify-and-load.sh" \
    --bundle "$bundle" \
    --allowed-signers "$allowed_signers" \
    --signer "$signer" \
    --load-tag "$temp_tag"

trap 'podman rmi "$temp_tag" >/dev/null 2>&1 || true' EXIT

podman push --format oci "--tls-verify=${tls_verify}" "$temp_tag" "$target"
echo "published: ${target}"
