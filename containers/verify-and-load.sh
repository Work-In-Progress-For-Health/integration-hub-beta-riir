#!/usr/bin/env sh
# Standalone verification, load, and optional smoke-test script for a portable
# OCI release bundle (`spec/containerization-with-podman/index.md`).
#
# Needs only: sh, ssh-keygen, jq, tar, podman, and sha256sum (or shasum).
# Requires NO Rust toolchain and NO registry access.
#
#   containers/verify-and-load.sh \
#     --bundle <dir> \
#     --allowed-signers <file> \
#     --signer <identity> \
#     [--load-tag <tag>] \
#     [--smoke]
set -eu

NAMESPACE="ihb-oci-release-v1"
bundle=""
allowed_signers=""
signer=""
load_tag=""
do_smoke=0

while [ $# -gt 0 ]; do
    case "$1" in
        --bundle) bundle="$2"; shift 2 ;;
        --allowed-signers) allowed_signers="$2"; shift 2 ;;
        --signer) signer="$2"; shift 2 ;;
        --load-tag) load_tag="$2"; shift 2 ;;
        --smoke) do_smoke=1; shift ;;
        *) echo "usage: $0 --bundle <dir> --allowed-signers <file> --signer <id> [--load-tag <tag>] [--smoke]" >&2; exit 2 ;;
    esac
done

for req in bundle allowed_signers signer; do
    eval "val=\$$req"
    if [ -z "$val" ]; then
        echo "error: --${req} is required" >&2
        exit 2
    fi
done

for tool in ssh-keygen jq tar podman; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required tool '$tool' not found" >&2
        exit 1
    fi
done

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

digest_file="$(find "$bundle" -maxdepth 1 -name '*.digest.json' | head -n 1)"
if [ -z "$digest_file" ] || [ ! -f "$digest_file" ]; then
    echo "error: no *.digest.json found in $bundle" >&2
    exit 1
fi
prefix="${digest_file%.digest.json}"
archive="${prefix}.oci.tar"
sbom="${prefix}.sbom.cdx.json"
provenance="${prefix}.provenance.json"
digest_sig="${digest_file}.sig"
prov_sig="${provenance}.sig"

for f in "$archive" "$sbom" "$provenance" "$digest_sig" "$prov_sig" "$allowed_signers"; do
    if [ ! -f "$f" ]; then
        echo "error: missing required release material: $f" >&2
        exit 1
    fi
done

# 1. Verify detached OpenSSH signatures against the separately trusted public key.
ssh-keygen -Y verify -f "$allowed_signers" -I "$signer" -n "$NAMESPACE" -s "$digest_sig" < "$digest_file"
ssh-keygen -Y verify -f "$allowed_signers" -I "$signer" -n "$NAMESPACE" -s "$prov_sig" < "$provenance"

# 2. Verify archive, SBOM, provenance, and internal OCI manifest SHA-256 digests.
expected_archive_sha="$(jq -r '.oci_archive_sha256' "$digest_file")"
actual_archive_sha="$(sha256_of "$archive")"
if [ "$expected_archive_sha" != "$actual_archive_sha" ]; then
    echo "error: OCI archive SHA-256 mismatch (expected $expected_archive_sha, got $actual_archive_sha)" >&2
    exit 1
fi

expected_sbom_sha="$(jq -r '.sbom_sha256' "$digest_file")"
actual_sbom_sha="$(sha256_of "$sbom")"
if [ "$expected_sbom_sha" != "$actual_sbom_sha" ]; then
    echo "error: SBOM SHA-256 mismatch (expected $expected_sbom_sha, got $actual_sbom_sha)" >&2
    exit 1
fi

expected_prov_sha="$(jq -r '.provenance_sha256' "$digest_file")"
actual_prov_sha="$(sha256_of "$provenance")"
if [ "$expected_prov_sha" != "$actual_prov_sha" ]; then
    echo "error: provenance SHA-256 mismatch (expected $expected_prov_sha, got $actual_prov_sha)" >&2
    exit 1
fi

expected_manifest_digest="$(jq -r '.manifest_digest' "$digest_file")"
prov_manifest_digest="$(jq -r '.subject[0].digest.sha256' "$provenance")"
if [ "$expected_manifest_digest" != "sha256:${prov_manifest_digest}" ]; then
    echo "error: provenance subject digest mismatch ($expected_manifest_digest vs sha256:${prov_manifest_digest})" >&2
    exit 1
fi

# Verify internal OCI layout index.json digest matches signed manifest digest.
tmp_oci="$(mktemp -d)"
trap 'rm -rf "$tmp_oci"' EXIT
tar -xf "$archive" -C "$tmp_oci"
archive_manifest_digest="$(jq -r '.manifests[0].digest' "$tmp_oci/index.json")"
if [ "$archive_manifest_digest" != "$expected_manifest_digest" ]; then
    echo "error: archive index.json manifest digest mismatch ($archive_manifest_digest vs $expected_manifest_digest)" >&2
    exit 1
fi
blob_hex="${expected_manifest_digest#sha256:}"
if [ ! -f "$tmp_oci/blobs/sha256/${blob_hex}" ]; then
    echo "error: missing manifest blob in OCI archive: blobs/sha256/${blob_hex}" >&2
    exit 1
fi
actual_blob_hex="$(sha256_of "$tmp_oci/blobs/sha256/${blob_hex}")"
if [ "$actual_blob_hex" != "$blob_hex" ]; then
    echo "error: manifest blob hash mismatch ($actual_blob_hex vs $blob_hex)" >&2
    exit 1
fi

# The image config is content-addressed by the manifest. Compare the
# signed build claims with its labels before loading anything.
manifest="$tmp_oci/blobs/sha256/$blob_hex"
config_hex=$(jq -er '.config.digest | select(test("^sha256:[a-f0-9]{64}$")) | sub("^sha256:";"")' "$manifest")
config="$tmp_oci/blobs/sha256/$config_hex"
test "$(sha256_of "$config")" = "$config_hex"
jq -e '.manifests | length == 1' "$tmp_oci/index.json" >/dev/null
jq -e --slurpfile cfg "$config" --slurpfile doc "$digest_file" --arg bin "$(basename "$prefix")" '
    $cfg[0].config.Labels as $labels |
    .predicate.buildDefinition as $build |
    $build.externalParameters as $params |
    (.subject | length == 1) and .subject[0].name == $doc[0].image and
    $doc[0].bin == $bin and $params.bin == $bin and $labels["wales.nhs.ihb.bin"] == $bin and
    ($params.gitCommit | length > 0) and $params.gitCommit == $labels["org.opencontainers.image.revision"] and
    ($params.rustVersion | length > 0) and $params.rustVersion == $labels["wales.nhs.ihb.rust"] and
    $build.resolvedDependencies[0].uri == "file://Containerfile" and
    ($build.resolvedDependencies[0].digest.sha256 | length > 0) and
    $build.resolvedDependencies[0].digest.sha256 == $labels["wales.nhs.ihb.containerfile"] and
    $build.resolvedDependencies[1].uri == "file://Cargo.lock" and
    ($build.resolvedDependencies[1].digest.sha256 | length > 0) and
    $build.resolvedDependencies[1].digest.sha256 == $labels["wales.nhs.ihb.lock"] and
    ($cfg[0].created | length > 0) and .predicate.runDetails.metadata.finishedOn == $cfg[0].created
' "$provenance" >/dev/null || { echo "error: provenance does not describe the archived image" >&2; exit 1; }

# 3. Load OCI archive without touching any registry.
loaded_out="$(podman load -i "$archive")"
echo "$loaded_out"
loaded_ref="$(printf '%s\n' "$loaded_out" | awk '/Loaded image:/ {print $3; exit}')"
if [ -n "$load_tag" ] && [ -n "$loaded_ref" ]; then
    podman tag "$loaded_ref" "$load_tag"
    loaded_ref="$load_tag"
fi

echo "verified: digest=${expected_manifest_digest} signer=${signer} image=${loaded_ref}"

# 4. Optional offline runtime-restricted smoke test (bad config fails with exit 1).
if [ "$do_smoke" -eq 1 ]; then
    if [ -z "$loaded_ref" ]; then
        echo "error: could not determine loaded image reference for smoke test" >&2
        exit 1
    fi
    set +e
    podman run --rm --pull=never \
        --read-only \
        --tmpfs /tmp:rw,noexec,nosuid,size=64m \
        --cap-drop=ALL \
        --security-opt=no-new-privileges \
        --user 5678:5678 \
        --cpus=1.0 \
        --memory=256m \
        --pids-limit=128 \
        --network=none \
        -e HOST=not-an-ip \
        -e HEALTH_CHECK_HOST=not-an-ip \
        -e SSL_CERT_FILE=/nonexistent/ca.pem \
        "$loaded_ref" >/dev/null 2>&1
    rc=$?
    set -e
    if [ "$rc" -ne 1 ]; then
        echo "error: smoke test expected exit 1 for invalid configuration, got ${rc}" >&2
        exit 1
    fi
    echo "smoke ok: runtime-restricted startup failed fast on invalid config (exit 1)"
fi
