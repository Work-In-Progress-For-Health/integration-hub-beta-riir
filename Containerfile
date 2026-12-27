# One OCI image per binary, built with rootless Podman, `FROM scratch`, and
# zero Docker or Google dependencies.
#
# Implements `spec/containerization-with-podman/index.md` and `spec/18-deployment.md`.
#
#   podman build --format oci -f Containerfile --build-arg BIN=hl7-server -t ihb-rs/hl7-server:dev .
#
# Offline rebuild using a pre-cached toolchain image and `cargo vendor --locked`:
#
#   podman build --format oci --no-cache --network=none --pull=never \
#     -f Containerfile \
#     --build-arg TOOLCHAIN_IMAGE=localhost/ihb-rs/toolchain:dev \
#     --build-arg CARGO_NET_OFFLINE=true \
#     --build-arg BIN=hl7-server \
#     --volume "$PWD/target/container-vendor:/vendor:ro" \
#     -t ihb-rs/hl7-server:offline .

# Optional pre-built Stage 1 image reference for offline/multi-binary builds.
ARG TOOLCHAIN_IMAGE=toolchain

# ---------------------------------------------------------------------------
# Stage 1: Independent toolchain image
# ---------------------------------------------------------------------------
# Debian 12 (bookworm-slim) — official Debian image mirrored on AWS Public ECR
# (no Docker Hub, no Google registries).
# version: Debian 12 (bookworm-slim)
FROM public.ecr.aws/debian/debian:12-slim@sha256:b2f0829bff1217e9f86a5b2c4104f09b1fdcd85290b07f0107bbb4685a28ff28 AS toolchain

ARG RUST_VERSION=1.101.0
ARG CARGO_AUDITABLE_VERSION=0.7.8

ENV DEBIAN_FRONTEND=noninteractive
ENV CARGO_HOME=/usr/local/cargo
ENV PATH="/usr/local/cargo/bin:/usr/local/bin:${PATH}"

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      binutils \
      ca-certificates \
      cmake \
      curl \
      g++ \
      gcc \
      libc6-dev \
      linux-libc-dev \
      make \
      musl-dev \
      musl-tools \
      tzdata \
      xz-utils \
 && rm -rf /var/lib/apt/lists/*

# Debian's `musl-dev` omits Linux UAPI headers, which `aws-lc-sys` and `ring`
# include (`<linux/random.h>`, `<asm/unistd.h>`) while `musl-gcc` searches
# only `/usr/include/<arch>-linux-musl`. Link the verified Debian kernel
# headers into the musl include directory.
RUN arch="$(uname -m)" \
 && mkdir -p "/usr/include/${arch}-linux-musl" \
 && ln -sfn /usr/include/linux "/usr/include/${arch}-linux-musl/linux" \
 && ln -sfn /usr/include/asm-generic "/usr/include/${arch}-linux-musl/asm-generic" \
 && ln -sfn "/usr/include/${arch}-linux-gnu/asm" "/usr/include/${arch}-linux-musl/asm"

# Install pinned Rust toolchain matching `rust-toolchain.toml` directly from
# `static.rust-lang.org`, verified by SHA-256 checksum (no `curl | sh`, no
# Docker Hub `rust` image).
RUN set -eux; \
    arch="$(uname -m)"; \
    case "$arch" in \
      x86_64) \
        rust_triple="x86_64-unknown-linux-gnu"; \
        rust_sha256="1ca5a637c974ee38f38baf6d2bc697d87dc9c221579982d00b44a179f67a8858"; \
        musl_triple="x86_64-unknown-linux-musl"; \
        musl_sha256="51845309afbdfe1f5b4139f82c9843ad848ad3f909a54feb7ed5f5d28f60d368"; \
        auditable_sha256="6de0005fc0d414551da45d679bca258565d521ff8ee51c9da10ceed6b957a033"; \
        ;; \
      aarch64) \
        rust_triple="aarch64-unknown-linux-gnu"; \
        rust_sha256="e220bb96590b2916669dc431dda267366907fdedfc5a9e6877cf47cb70e93d17"; \
        musl_triple="aarch64-unknown-linux-musl"; \
        musl_sha256="3202ef1435128e17bfea24abbd542467c1028b9769682b9868f0142b37c85b74"; \
        auditable_sha256="3a84e9242f1309e519e7eeb941e08c7857ca62ce663913c222a73481120461a5"; \
        ;; \
      *) \
        echo "unsupported architecture: $arch" >&2; exit 1; \
        ;; \
    esac; \
    work="$(mktemp -d)"; \
    curl -fsSL -o "${work}/rust.tar.xz" \
      "https://static.rust-lang.org/dist/rust-${RUST_VERSION}-${rust_triple}.tar.xz"; \
    echo "${rust_sha256}  ${work}/rust.tar.xz" | sha256sum -c -; \
    tar -xJf "${work}/rust.tar.xz" -C "$work"; \
    "${work}/rust-${RUST_VERSION}-${rust_triple}/install.sh" --prefix=/usr/local --disable-ldconfig \
      --components=rustc,cargo,rust-std-"${rust_triple}"; \
    curl -fsSL -o "${work}/rust-std-musl.tar.xz" \
      "https://static.rust-lang.org/dist/rust-std-${RUST_VERSION}-${musl_triple}.tar.xz"; \
    echo "${musl_sha256}  ${work}/rust-std-musl.tar.xz" | sha256sum -c -; \
    tar -xJf "${work}/rust-std-musl.tar.xz" -C "$work"; \
    "${work}/rust-std-${RUST_VERSION}-${musl_triple}/install.sh" --prefix=/usr/local --disable-ldconfig; \
    # Embed `.dep-v0` Rust dependency metadata inside every static binary so
    # vulnerability scanners (Trivy) report all compiled crates instead of 0.
    curl -fsSL -o "${work}/cargo-auditable.tar.xz" \
      "https://github.com/rust-secure-code/cargo-auditable/releases/download/v${CARGO_AUDITABLE_VERSION}/cargo-auditable-${musl_triple}.tar.xz"; \
    echo "${auditable_sha256}  ${work}/cargo-auditable.tar.xz" | sha256sum -c -; \
    mkdir -p "${work}/auditable"; \
    tar -xJf "${work}/cargo-auditable.tar.xz" -C "${work}/auditable"; \
    bin_path="$(find "${work}/auditable" -type f -name cargo-auditable | head -n 1)"; \
    test -n "$bin_path"; \
    install -m 0755 "$bin_path" /usr/local/bin/cargo-auditable; \
    rm -rf "$work"; \
    mkdir -p "${CARGO_HOME}"; \
    rustc --version; \
    cargo --version; \
    cargo auditable --version

# ---------------------------------------------------------------------------
# Stage 2: Build static musl executables and verify linkage + audit metadata
# ---------------------------------------------------------------------------
FROM ${TOOLCHAIN_IMAGE} AS build

ARG BIN
ARG CARGO_NET_OFFLINE=false

RUN test -n "$BIN" || (echo "build with --build-arg BIN=<binary>" >&2; exit 1)

WORKDIR /src

# Every dependency resolves from crates.io (or `/vendor` when mounted for an
# offline build). See spec/18-deployment.md §2.6.
COPY Cargo.toml Cargo.lock ./
COPY patches/ patches/
COPY xtask/ xtask/
COPY crates/ crates/

# Two binaries compile a file from `local/` into themselves with
# `include_str!`:
#
#   local/ServiceBusEmulatorConfig.json      buswatch (spec/14 §2.2)
#   local/sample_messages/*.xml              hl7-soap-server
#
# See spec/18-deployment.md §2.9.
COPY local/ServiceBusEmulatorConfig.json local/
COPY local/sample_messages/ local/sample_messages/

RUN --mount=type=cache,id=ihb-rs-cargo-registry-v1,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=ihb-rs-cargo-target-v1,target=/src/target,sharing=locked \
    set -eux; \
    if [ -d /vendor ]; then \
      printf '[source.crates-io]\nreplace-with = "vendored-sources"\n\n[source.vendored-sources]\ndirectory = "/vendor"\n' \
        > "${CARGO_HOME}/config.toml"; \
    fi; \
    arch="$(uname -m)"; \
    musl_target="${arch}-unknown-linux-musl"; \
    musl_env_key="CC_${arch}_unknown_linux_musl"; \
    linker_env_key="CARGO_TARGET_$(echo "$musl_target" | tr 'a-z-' 'A-Z_')_LINKER"; \
    rustflags_env_key="CARGO_TARGET_$(echo "$musl_target" | tr 'a-z-' 'A-Z_')_RUSTFLAGS"; \
    export "${musl_env_key}=musl-gcc"; \
    # Debian's musl-gcc specs inject an interpreter for -static-pie.
    # Compile C with musl-gcc, then link with Rust's bundled musl CRT and LLD.
    export "${linker_env_key}=rust-lld"; \
    export "${rustflags_env_key}=-C target-feature=+crt-static -C link-self-contained=yes"; \
    export CARGO_NET_OFFLINE="${CARGO_NET_OFFLINE}"; \
    cargo auditable build --release --locked --target "${musl_target}" --bin "${BIN}" --bin health-probe; \
    cp "target/${musl_target}/release/${BIN}" /usr/local/bin/service; \
    cp "target/${musl_target}/release/health-probe" /usr/local/bin/health-probe; \
    # Verify actual static linkage (no dynamic interpreter, no NEEDED libs)
    # and embedded `.dep-v0` audit metadata for both executables.
    for exe in /usr/local/bin/service /usr/local/bin/health-probe; do \
      if readelf -l "$exe" | grep -q 'INTERP'; then \
        echo "error: ${exe} is dynamically linked (PT_INTERP present)" >&2; exit 1; \
      fi; \
      if readelf -d "$exe" | grep -q '(NEEDED)'; then \
        echo "error: ${exe} declares dynamic library dependencies (DT_NEEDED)" >&2; exit 1; \
      fi; \
      if ! readelf -S "$exe" | grep -q '\.dep-v0'; then \
        echo "error: ${exe} is missing .dep-v0 audit metadata (cargo-auditable)" >&2; exit 1; \
      fi; \
    done; \
    # Build minimal runtime root filesystem for `FROM scratch`.
    rm -rf /rootfs; \
    mkdir -p /rootfs/etc/ssl/certs /rootfs/usr/share /rootfs/tmp; \
    chmod 1777 /rootfs/tmp; \
    printf 'root:x:0:0:root:/root:/sbin/nologin\nnonroot:x:5678:5678:Integration Hub service:/nonexistent:/sbin/nologin\n' \
      > /rootfs/etc/passwd; \
    printf 'root:x:0:\nnonroot:x:5678:\n' \
      > /rootfs/etc/group; \
    cp -r /usr/share/zoneinfo /rootfs/usr/share/zoneinfo; \
    rm -f "${CARGO_HOME}/config.toml"

# ---------------------------------------------------------------------------
# Stage 3: Minimal runtime (`FROM scratch`)
# ---------------------------------------------------------------------------
FROM scratch

COPY --from=build /rootfs/ /
COPY --from=build /usr/local/bin/service /usr/local/bin/service
COPY --from=build /usr/local/bin/health-probe /usr/local/bin/health-probe

# Non-root UID/GID 5678, matching the Python images so mounted volume
# ownership does not change on cutover (spec/18-deployment.md §1.3).
USER 5678:5678

# spec/05-health-check.md §2.2 & spec/18-deployment.md §2.8, §2.8.1.
ENV HEALTH_CHECK_HOST=0.0.0.0
ENV HOST=0.0.0.0

# spec/18-deployment.md §4.2-§4.7: Mozilla CA roots are compiled into the
# static binary via `webpki-roots`. Blank `SSL_CERT_FILE` means unset; when
# an operator mounts a corporate CA bundle and sets `SSL_CERT_FILE`, it is
# added to the compiled-in roots and startup fails if unreadable.
ENV SSL_CERT_FILE=""

# Executable-form entrypoint that requires no shell. Binaries install their
# own SIGTERM handler (`ihb_runtime::shutdown`).
ENTRYPOINT ["/usr/local/bin/service"]
