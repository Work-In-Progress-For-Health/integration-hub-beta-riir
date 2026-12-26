#!/usr/bin/env sh
# Restore or migrate a signed OCI release bundle from portable archive storage
# into a new OCI registry (`spec/containerization-with-podman/index.md`).
#
#   containers/restore-release.sh \
#     --bundle <dir> \
#     --allowed-signers <file> \
#     --signer <id> \
#     --target <new-registry/repo:tag> \
#     [--tls-verify=true|false]
set -eu
script_dir="$(cd "$(dirname "$0")" && pwd)"
exec "${script_dir}/publish-release.sh" "$@"
