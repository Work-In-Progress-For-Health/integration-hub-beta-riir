# Container Supply Chain & Independence Guide

Human-readable companion to
[`spec/containerization-with-podman/index.md`](../spec/containerization-with-podman/index.md)
and the machine-checked inventory at
[`containers/supply-chain-inventory.json`](../containers/supply-chain-inventory.json).

---

## 1. Public contributor workflow (no credentials required)

Contributors can build, scan, package, and verify every service OCI image
without Docker Hub, Google, or Azure Container Registry credentials:

```sh
cargo xtask verify-containers
podman build --format oci -f Containerfile --build-arg BIN=hl7-soap-server -t localhost/ihb-rs/hl7-soap-server:dev .
cargo xtask container scan --image localhost/ihb-rs/hl7-soap-server:dev
cargo xtask container smoke --image localhost/ihb-rs/hl7-soap-server:dev
```

Publishing to Azure Container Registry or a production registry is restricted
to authorized maintainers or release pipeline jobs (`pipeline-ado/`).

---

## 2. Dependency inventory and replacement procedures

| Category | Current source | Requires Docker/Google | Replacement / mirror path |
| --- | --- | --- | --- |
| Build stage image | `public.ecr.aws/debian/debian:12-slim` (SHA-256 pinned) | No | Rebuild from signed Debian packages via `containers/base/mmdebstrap-bookworm.sh` or mirror in self-hosted `zot`. |
| Runtime base | OCI `scratch` | No | Built-in empty filesystem; holds only static musl executables + minimal `/etc/passwd`, `/etc/group`, `zoneinfo`, `/etc/ssl/certs`, `/tmp`. |
| CI helper image | `public.ecr.aws/ubuntu/ubuntu:24.04` (SHA-256 pinned) | No | Substitute a Debian bookworm base built via `containers/base/mmdebstrap-bookworm.sh`. |
| Rust toolchain | `https://static.rust-lang.org/dist/` `1.101.0` (SHA-256 verified) | No | Mirror tarballs internally or cache the stage-1 `toolchain` OCI image. |
| Dependency metadata | `cargo-auditable v0.7.8` (SHA-256 verified) | No | Build from crates.io source (`cargo install cargo-auditable --version 0.7.8 --locked`). |
| Rust crates | `https://index.crates.io` (`Cargo.lock`) | No | Run `cargo vendor --locked target/container-vendor` and mount read-only at `/vendor`. |
| APT packages | `https://deb.debian.org/debian` (GPG-verified) | No | Internal Debian mirror or `snapshot.debian.org` with `debian-archive-keyring`. |
| Vulnerability DB | `ghcr.io/aquasecurity/trivy-db:2` | No | Mirror into self-hosted `zot` or distribute DB tarball offline with `--skip-db-update`. Never use `mirror.gcr.io`. |
| Advisory DB | `https://github.com/rustsec/advisory-db` | No | Mirror internally and pass `--db-path` to `cargo deny check advisories`. |
| Signing | OpenSSH Ed25519 (`ssh-keygen -Y`, namespace `ihb-oci-release-v1`) | No | Offline or HSM-backed keys with separately distributed `allowed_signers`. |
| OCI registry | Self-hosted `zot` (`--profile registry`) or ACR | No | Any OCI 1.1 registry (Harbor, Quay, ACR) or portable `.oci.tar` archives via `containers/publish-release.sh` / `containers/restore-release.sh`. |
| Local test emulators | `mcr.microsoft.com` (Service Bus, SQL Edge, SQL Server 2022, Cosmos) | No | Mirror digests into `zot`; unit/integration suites use `FakeBus` without any emulator. |
| Identity provider | None for build/test; Entra ID only in Azure runtime | No | Any OIDC token endpoint or secret-file mounts (`<NAME>_FILE`). |

---

## 3. Runtime privilege matrix

| Workload | User | Root FS | Writable paths | Capabilities | `no-new-privileges` | Limits |
| --- | --- | --- | --- | --- | --- | --- |
| All Rust service containers (`ihb-rs/*`) | `5678:5678` | `read_only: true` | `tmpfs /tmp` (`noexec,nosuid,size=64m`) | `ALL` dropped | enabled | `1.0` CPU, `256m` RAM, `128` PIDs |
| Self-hosted `zot` registry (`--profile registry`) | `10001:10001` | `read_only: true` | named volume `zot-data:/var/lib/registry` | `ALL` dropped | enabled | `1.0` CPU, `256m` RAM, `128` PIDs |
| Third-party Microsoft emulators (local dev/test only) | vendor image default | vendor default | emulator volume mounts | vendor default | vendor default | loopback-only published ports (`127.0.0.1:`) |

No service runs privileged and no host engine socket (`podman.sock` or
`docker.sock`) is mounted anywhere.

---

## 4. Security update ownership & cadence

- **Owner:** DHCW Integration Hub Platform Maintainers.
- **Automated digest updates:** `.github/dependabot.yml` (`package-ecosystem: docker`)
  and `cargo xtask container check-digests`.
- **Weekly rescan:** `.github/workflows/containers.yml` and
  `pipeline-ado/container-rescan.yml` run every Monday even when application
  code has not changed.
- **Exceptions:** Recorded in `containers/vulnerability-exceptions.json` with
  `id`, `reason`, `owner`, `mitigation`, and `expires` (`YYYY-MM-DD`). Expired
  or incomplete exceptions fail `cargo xtask verify-containers`.
- **Shared Debian base (`containers/base/`):** Rebuild and rescan monthly and
  on any Debian DSA affecting packages in `containers/base/packages.list`.

---

## 5. Offline transfer, restore, and migration

On any target host (requiring only `sh`, `ssh-keygen`, `jq`, `tar`, `podman`,
and `sha256sum`/`shasum` — no Rust toolchain):

```sh
containers/verify-and-load.sh \
  --bundle ./release-bundle \
  --allowed-signers ./trusted_allowed_signers \
  --signer release-signer@dhcw.nhs.wales \
  --smoke

containers/restore-release.sh \
  --bundle ./release-bundle \
  --allowed-signers ./trusted_allowed_signers \
  --signer release-signer@dhcw.nhs.wales \
  --target registry.example.internal/ihb-rs/hl7-server:0.2.3
```
