# Shared Minimal Debian Base Recipe

Implements the shared base option in
[`spec/containerization-with-podman/index.md`](../../spec/containerization-with-podman/index.md)
("Choose the smallest practical runtime").

- **When to use it:** Integration Hub Rust service binaries are fully static
  musl executables and start from `FROM scratch` (root `Containerfile`). Use
  this `mmdebstrap` recipe only when a dynamically linked helper or non-Rust
  workload requires `libc6`, `libgcc-s1`, `tzdata`, or `/etc/ssl/certs`.
- **Verification:** `mmdebstrap --mode=unshare` installs only the explicit
  packages in [`packages.list`](packages.list) from `https://deb.debian.org/debian`
  using GPG verification against `/usr/share/keyrings/debian-archive-keyring.gpg`.
- **Security update ownership:** DHCW Integration Hub Platform Maintainers
  rebuild and rescan the imported base monthly and on any Debian DSA affecting
  a package in `packages.list`.

## Rebuild instructions

```sh
chmod +x containers/base/mmdebstrap-bookworm.sh
containers/base/mmdebstrap-bookworm.sh target/debian-bookworm-base.tar
podman import --change 'USER 5678:5678' target/debian-bookworm-base.tar localhost/ihb-rs/debian-base:bookworm
cargo xtask container scan --image localhost/ihb-rs/debian-base:bookworm
```
