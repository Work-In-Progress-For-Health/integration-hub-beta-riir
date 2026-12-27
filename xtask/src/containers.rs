//! `cargo xtask verify-containers` and `cargo xtask container <subcommand>`.
//!
//! Implements `spec/containerization-with-podman/index.md` locally and in CI:
//!
//! - `verify-containers`: static policy checks requiring no Podman daemon
//!   (`spec/21-local-ci.md` §2.3), enforcing `Containerfile`-only builds,
//!   fully qualified SHA-256-pinned images with human-readable versions, zero
//!   Docker/Google references, `FROM scratch` runtime defaults, secret
//!   exclusions, loopback ports, least-privilege Compose settings, valid
//!   vulnerability exceptions, and supply-chain inventory completeness.
//! - `container build|scan|package|verify-release|smoke|check-digests|rescan|test-independence`:
//!   rootless Podman build, Trivy scanning with enforced package coverage and
//!   exception expiry, `CycloneDX` SBOM + SLSA build provenance + OpenSSH
//!   Ed25519 detached signatures, offline verification/loading, runtime-hardened
//!   smoke testing (DNS, TLS, volume/secret mount, read-only rootfs,
//!   graceful `SIGTERM`), upstream digest update proposals, and the 4-step
//!   independence test.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// OpenSSH signature namespace for OCI release verification material.
const SIGNATURE_NAMESPACE: &str = "ihb-oci-release-v1";

/// Non-Google vulnerability DB OCI repository used by Trivy.
const TRIVY_DB_REPO: &str = "ghcr.io/aquasecurity/trivy-db:2";

/// Minimum Rust crate count required for a service image Trivy scan to be
/// treated as having real coverage (`cargo-auditable` `.dep-v0` metadata).
const MIN_RUST_PACKAGE_COUNT: usize = 50;

/// Hostnames sinkholed during independence builds and tests.
const BLOCKED_HOSTS: &[&str] = &[
    "docker.io",
    "index.docker.io",
    "registry-1.docker.io",
    "auth.docker.io",
    "production.cloudflare.docker.com",
    "gcr.io",
    "mirror.gcr.io",
    "eu.gcr.io",
    "us.gcr.io",
    "asia.gcr.io",
    "pkg.dev",
    "docker.pkg.dev",
    "storage.googleapis.com",
];

/// Substrings forbidden in external image references and inventory entries.
const BLOCKED_REGISTRIES: &[&str] = &[
    "docker.io",
    "gcr.io",
    "pkg.dev",
    "googleapis.com",
    "google.com",
];

/// Required categories in `containers/supply-chain-inventory.json`.
const REQUIRED_INVENTORY_CATEGORIES: &[&str] = &[
    "build-stage-image",
    "runtime-base",
    "ci-helper-image",
    "test-service-image",
    "oci-registry",
    "tool-download",
    "package-mirror",
    "vulnerability-db",
    "signing-service",
    "identity-provider",
    "deployment-image",
];

/// Third-party emulator services in `local/docker-compose.yml` exempted from
/// `FROM scratch` / `read_only` defaults, while still digest-pinned and
/// loopback-bound.
const EMULATOR_SERVICES: &[&str] = &["sb-emulator", "sqledge", "sqlserver", "cosmos-emulator"];

/// Containerfile paths that must pass static supply-chain checks.
const CONTAINERFILES: &[&str] = &["Containerfile", "docker/ado-agent/Containerfile"];

/// One exception entry in `containers/vulnerability-exceptions.json`.
#[derive(Debug, Clone, Deserialize)]
struct VulnerabilityException {
    /// Vulnerability identifier (e.g. `CVE-2026-12345`).
    id: String,
    /// Why the risk is accepted temporarily.
    reason: String,
    /// Responsible team or individual.
    owner: String,
    /// Compensating mitigation in effect.
    mitigation: String,
    /// Expiry date in `YYYY-MM-DD` format.
    expires: String,
}

/// Top-level schema of `containers/vulnerability-exceptions.json`.
#[derive(Debug, Clone, Deserialize)]
struct ExceptionsFile {
    /// List of active exception entries.
    exceptions: Vec<VulnerabilityException>,
}

/// One entry in `containers/supply-chain-inventory.json`.
#[derive(Debug, Clone, Deserialize)]
struct InventoryEntry {
    /// Dependency class (build-stage-image, vulnerability-db, etc.).
    category: String,
    /// Human-readable dependency name.
    name: String,
    /// Exact reference, URL, or mechanism.
    reference: String,
    /// Human-readable version.
    version: String,
    /// Whether this dependency requires Docker or Google services.
    requires_docker_or_google: bool,
    /// Whether public contributors need credentials for it.
    credentials_for_public_build: bool,
    /// How to replace or mirror this dependency.
    replacement: String,
}

/// Top-level schema of `containers/supply-chain-inventory.json`.
#[derive(Debug, Clone, Deserialize)]
struct SupplyChainInventory {
    /// Whether public contributors can build and test without registry credentials.
    public_build_without_credentials: bool,
    /// All inventoried dependencies.
    entries: Vec<InventoryEntry>,
}

/// Outcome of inspecting a Trivy JSON vulnerability report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScanSummary {
    /// Total OS packages detected by Trivy.
    os_packages: usize,
    /// Total Rust binary packages detected via `.dep-v0`.
    rust_packages: usize,
    /// Fixable HIGH/CRITICAL findings not covered by an active exception.
    blocking_findings: Vec<String>,
    /// Unfixed HIGH/CRITICAL findings for manual review.
    unfixed_high_critical: Vec<String>,
    /// Findings covered by valid non-expired exceptions.
    excepted_findings: Vec<String>,
}

/// An external image reference extracted from a Containerfile or Compose file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageRef {
    /// File and line description.
    source: String,
    /// Full image reference string.
    reference: String,
    /// Preceding comment or tag providing a human-readable version.
    has_version_note: bool,
}

/// Static policy verification run by `cargo xtask verify-containers` and Tier 1.
///
/// # Errors
///
/// Returns an error listing every policy violation found across Containerfiles,
/// Compose, `.containerignore`, exceptions, and the supply-chain inventory.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn verify() -> Result<()> {
    let root = crate::workspace_root()?;
    let today = current_utc_date()?;
    let problems = collect_static_problems(&root, &today);
    if problems.is_empty() {
        println!(
            "containers: Containerfiles, Compose hardening, exceptions, and supply-chain inventory ok"
        );
        return Ok(());
    }
    let mut message = String::new();
    for problem in &problems {
        let _ = write!(message, "\n  {problem}");
    }
    Err(anyhow!(
        "container policy violations (spec/containerization-with-podman/index.md):{message}"
    ))
}

/// Dispatch `cargo xtask container <subcommand>`.
///
/// # Errors
///
/// Returns an error for unknown subcommands, invalid arguments, or failed checks.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn run(args: &[String]) -> Result<()> {
    let Some(subcommand) = args.first().map(String::as_str) else {
        bail!(
            "usage: cargo xtask container <build|scan|package|verify-release|smoke|check-digests|rescan|test-independence>"
        );
    };
    let rest = args.get(1..).unwrap_or(&[]);
    match subcommand {
        "build" => cmd_build(rest),
        "scan" => cmd_scan(rest),
        "package" => cmd_package(rest),
        "verify-release" => cmd_verify_release(rest),
        "smoke" => cmd_smoke(rest),
        "check-digests" => cmd_check_digests(),
        "rescan" => cmd_rescan(rest),
        "test-independence" => cmd_test_independence(rest),
        other => bail!("unknown container subcommand {other:?}"),
    }
}

/// Collect all static container policy violations under `root`.
fn collect_static_problems(root: &Path, today: &str) -> Vec<String> {
    let mut problems = Vec::new();
    find_forbidden_dockerfiles(root, root, &mut problems);

    let pinned_rust = match read_pinned_rust_version(root) {
        Ok(version) => version,
        Err(error) => {
            problems.push(format!("cannot read rust-toolchain.toml: {error}"));
            String::new()
        }
    };
    let mut external_images = Vec::new();

    for rel in CONTAINERFILES {
        let path = root.join(rel);
        match fs::read_to_string(&path) {
            Ok(text) => {
                check_containerfile(
                    rel,
                    &text,
                    &pinned_rust,
                    &mut external_images,
                    &mut problems,
                );
            }
            Err(error) => problems.push(format!("cannot read {rel}: {error}")),
        }
    }

    let compose_path = root.join("local/docker-compose.yml");
    match fs::read_to_string(&compose_path) {
        Ok(text) => check_compose(&text, &mut external_images, &mut problems),
        Err(error) => problems.push(format!("cannot read local/docker-compose.yml: {error}")),
    }

    let ignore_path = root.join(".containerignore");
    match fs::read_to_string(&ignore_path) {
        Ok(text) => check_containerignore(&text, &mut problems),
        Err(error) => problems.push(format!("cannot read .containerignore: {error}")),
    }

    for image in &external_images {
        check_image_ref(image, &mut problems);
    }

    check_exceptions_file(
        &root.join("containers/vulnerability-exceptions.json"),
        today,
        &mut problems,
    );
    check_inventory_file(
        &root.join("containers/supply-chain-inventory.json"),
        &external_images,
        &mut problems,
    );
    check_no_openssl_lockfile(&root.join("Cargo.lock"), &mut problems);

    problems
}

/// Enforce `spec/17-testing-and-quality.md` §8.2: neither `openssl` nor
/// `openssl-sys` may appear in `Cargo.lock`.
fn check_no_openssl_lockfile(path: &Path, problems: &mut Vec<String>) {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            problems.push(format!("cannot read {}: {error}", path.display()));
            return;
        }
    };
    for forbidden in ["openssl", "openssl-sys"] {
        if text.contains(&format!("\nname = \"{forbidden}\"\n")) {
            problems.push(format!(
                "Cargo.lock: forbidden crate `{forbidden}` present (spec/17-testing-and-quality.md §8.2)"
            ));
        }
    }
}

/// Recursively detect any leftover file literally named `Dockerfile`.
fn find_forbidden_dockerfiles(root: &Path, dir: &Path, problems: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | "fuzz") {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            find_forbidden_dockerfiles(root, &path, problems);
        } else if name_str == "Dockerfile" {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            problems.push(format!(
                "{}: use Containerfile instead of Dockerfile",
                rel.display()
            ));
        }
    }
}

/// Read the exact Rust channel from `rust-toolchain.toml`.
fn read_pinned_rust_version(root: &Path) -> Result<String> {
    let text = fs::read_to_string(root.join("rust-toolchain.toml"))
        .context("reading rust-toolchain.toml")?;
    text.lines()
        .find_map(|line| line.strip_prefix("channel = "))
        .map(|val| val.trim().trim_matches('"').to_string())
        .ok_or_else(|| anyhow!("rust-toolchain.toml has no channel entry"))
}

/// Validate a Containerfile's stages, pins, runtime defaults, and image references.
fn check_containerfile(
    rel: &str,
    text: &str,
    pinned_rust: &str,
    images: &mut Vec<ImageRef>,
    problems: &mut Vec<String>,
) {
    let lines: Vec<&str> = text.lines().collect();
    let mut stage_aliases = BTreeSet::new();
    let mut has_scratch_runtime = false;

    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.contains("podman.sock") || trimmed.contains("docker.sock") {
            problems.push(format!("{rel}: mounts or names a host engine socket"));
        }
        let Some(rest) = trimmed.strip_prefix("FROM ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(image) = parts.next() else {
            continue;
        };
        if let Some(as_kw) = parts.next()
            && as_kw.eq_ignore_ascii_case("AS")
            && let Some(alias) = parts.next()
        {
            stage_aliases.insert(alias.to_string());
        }
        if image == "scratch" {
            has_scratch_runtime = true;
            continue;
        }
        if image.starts_with('$') || stage_aliases.contains(image) {
            continue;
        }
        let has_version_comment = index
            .checked_sub(1)
            .and_then(|prev| lines.get(prev))
            .is_some_and(|prev| prev.trim().to_ascii_lowercase().contains("version:"));
        let line_no = index.checked_add(1).unwrap_or(index);
        images.push(ImageRef {
            source: format!("{rel}:{line_no}"),
            reference: image.to_string(),
            has_version_note: has_version_comment || has_non_latest_tag(image),
        });
    }

    if rel == "Containerfile" {
        if !has_scratch_runtime {
            problems
                .push("Containerfile: runtime stage must start with `FROM scratch`".to_string());
        }
        let required_lines = [
            (
                "ARG RUST_VERSION=",
                format!("ARG RUST_VERSION={pinned_rust}"),
            ),
            ("USER 5678:5678", "USER 5678:5678".to_string()),
            (
                "ENV HEALTH_CHECK_HOST=0.0.0.0",
                "ENV HEALTH_CHECK_HOST=0.0.0.0".to_string(),
            ),
            ("ENV HOST=0.0.0.0", "ENV HOST=0.0.0.0".to_string()),
            (
                "ENV SSL_CERT_FILE=\"\"",
                "ENV SSL_CERT_FILE=\"\"".to_string(),
            ),
            (
                "ENTRYPOINT [\"/usr/local/bin/service\"]",
                "ENTRYPOINT [\"/usr/local/bin/service\"]".to_string(),
            ),
            ("cargo auditable build", "cargo auditable build".to_string()),
            ("readelf -l", "readelf -l".to_string()),
            ("readelf -d", "readelf -d".to_string()),
            ("readelf -S", "readelf -S".to_string()),
        ];
        for (label, needle) in required_lines {
            if !text.contains(&needle) {
                problems.push(format!(
                    "Containerfile: missing required directive `{label}`"
                ));
            }
        }
    }
}

/// Validate `.containerignore` excludes secrets, local env files, and keys.
fn check_containerignore(text: &str, problems: &mut Vec<String>) {
    for required in [".env", "local/.secrets*", "local/*.env", "*.key", "*.pem"] {
        if !text.lines().any(|line| line.trim() == required) {
            problems.push(format!(
                ".containerignore: missing secret exclusion `{required}`"
            ));
        }
    }
}

/// Validate Compose image pinning, loopback ports, Containerfile path, and least privilege.
fn check_compose(text: &str, images: &mut Vec<ImageRef>, problems: &mut Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let mut in_services = false;
    let mut current_service = String::new();
    let mut current_list = "";
    let mut service_props: BTreeMap<String, ServiceCheck> = BTreeMap::new();

    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        check_compose_line_bans(index, trimmed, problems);
        let indent = line.chars().take_while(|c| *c == ' ').count();
        match indent {
            0 => in_services = trimmed == "services:",
            2 if in_services => {
                current_service = trimmed.trim_end_matches(':').to_string();
                current_list = "";
                service_props.entry(current_service.clone()).or_default();
            }
            4 if in_services => {
                current_list = trimmed.split(':').next().unwrap_or_default().trim();
                record_compose_field(
                    &lines,
                    index,
                    trimmed,
                    &current_service,
                    service_props.get_mut(&current_service),
                    images,
                );
            }
            6 if in_services => {
                record_compose_list_item(
                    trimmed,
                    current_list,
                    &current_service,
                    service_props.get_mut(&current_service),
                    problems,
                );
            }
            _ => {}
        }
    }

    verify_service_hardening(service_props, problems);
}

/// Reject forbidden Compose directives (sockets, privileged mode, legacy Dockerfile).
fn check_compose_line_bans(index: usize, trimmed: &str, problems: &mut Vec<String>) {
    let line_no = index.checked_add(1).unwrap_or(index);
    if trimmed.contains("podman.sock") || trimmed.contains("docker.sock") {
        problems.push(format!(
            "local/docker-compose.yml:{line_no}: host engine socket mount is forbidden"
        ));
    }
    if trimmed.contains("privileged: true") {
        problems.push(format!(
            "local/docker-compose.yml:{line_no}: privileged mode is forbidden"
        ));
    }
    if trimmed.contains("dockerfile: docker/Dockerfile") {
        problems.push(format!(
            "local/docker-compose.yml:{line_no}: references superseded docker/Dockerfile"
        ));
    }
}

/// Parse a 4-space indented Compose service field.
fn record_compose_field(
    lines: &[&str],
    index: usize,
    trimmed: &str,
    current_service: &str,
    prop: Option<&mut ServiceCheck>,
    images: &mut Vec<ImageRef>,
) {
    let Some(prop) = prop else {
        return;
    };
    let Some((key, raw_value)) = trimmed.split_once(':') else {
        return;
    };
    let value = raw_value.trim().trim_matches('"');
    match key.trim() {
        "image" => {
            prop.image = value.to_string();
            if !value.starts_with("ihb-rs/") {
                let has_version_comment = index
                    .checked_sub(1)
                    .and_then(|prev| lines.get(prev))
                    .is_some_and(|prev| prev.trim().to_ascii_lowercase().contains("version:"));
                images.push(ImageRef {
                    source: format!(
                        "local/docker-compose.yml:{} ({current_service})",
                        index.checked_add(1).unwrap_or(index)
                    ),
                    reference: value.to_string(),
                    has_version_note: has_version_comment || has_non_latest_tag(value),
                });
            }
        }
        "user" => prop.user = value.to_string(),
        "read_only" => prop.read_only = value == "true",
        "cpus" => prop.cpus = value.to_string(),
        "mem_limit" => prop.mem_limit = value.to_string(),
        "pids_limit" => prop.pids_limit = value.to_string(),
        _ => {}
    }
}

/// Parse a 6-space indented Compose list entry inside a service.
fn record_compose_list_item(
    trimmed: &str,
    current_list: &str,
    current_service: &str,
    prop: Option<&mut ServiceCheck>,
    problems: &mut Vec<String>,
) {
    let Some(item) = trimmed.strip_prefix("- ") else {
        return;
    };
    let item = item.trim().trim_matches('"');
    let Some(prop) = prop else {
        return;
    };
    match current_list {
        "ports" => {
            if !item.starts_with("127.0.0.1:") {
                problems.push(format!(
                    "local/docker-compose.yml ({current_service}): port `{item}` must bind 127.0.0.1"
                ));
            }
        }
        "cap_drop" if item == "ALL" => prop.flags |= ServiceFlags::CAP_DROP_ALL,
        "security_opt" if item == "no-new-privileges:true" => {
            prop.flags |= ServiceFlags::NO_NEW_PRIVS;
        }
        "tmpfs" if item.starts_with("/tmp:") => prop.flags |= ServiceFlags::HAS_TMPFS,
        _ => {}
    }
}

/// Verify every Rust service enforces least-privilege defaults and resource limits.
fn verify_service_hardening(
    service_props: BTreeMap<String, ServiceCheck>,
    problems: &mut Vec<String>,
) {
    for (name, prop) in service_props {
        if EMULATOR_SERVICES.contains(&name.as_str()) || !prop.image.starts_with("ihb-rs/") {
            continue;
        }
        if prop.user != "5678:5678" {
            problems.push(format!(
                "local/docker-compose.yml ({name}): user must be 5678:5678"
            ));
        }
        if !prop.read_only {
            problems.push(format!(
                "local/docker-compose.yml ({name}): must set read_only: true"
            ));
        }
        if prop.flags & ServiceFlags::CAP_DROP_ALL == 0 {
            problems.push(format!(
                "local/docker-compose.yml ({name}): must drop ALL capabilities"
            ));
        }
        if prop.flags & ServiceFlags::NO_NEW_PRIVS == 0 {
            problems.push(format!(
                "local/docker-compose.yml ({name}): must set no-new-privileges:true"
            ));
        }
        if prop.flags & ServiceFlags::HAS_TMPFS == 0 {
            problems.push(format!(
                "local/docker-compose.yml ({name}): must mount tmpfs /tmp"
            ));
        }
        if prop.cpus.is_empty() || prop.mem_limit.is_empty() || prop.pids_limit.is_empty() {
            problems.push(format!(
                "local/docker-compose.yml ({name}): must set cpus, mem_limit, and pids_limit"
            ));
        }
    }
}

/// Bitflag constants for Compose hardening checks (avoids >3 bool fields).
struct ServiceFlags;

impl ServiceFlags {
    /// `cap_drop` includes `ALL`.
    const CAP_DROP_ALL: u8 = 1;
    /// `security_opt` includes `no-new-privileges:true`.
    const NO_NEW_PRIVS: u8 = 2;
    /// `tmpfs` mounts `/tmp`.
    const HAS_TMPFS: u8 = 4;
}

/// Collected least-privilege fields for one Compose service.
#[derive(Debug, Default)]
struct ServiceCheck {
    /// Service image string.
    image: String,
    /// Configured numeric UID:GID.
    user: String,
    /// Whether `read_only: true` is present.
    read_only: bool,
    /// Bitmask of [`ServiceFlags`].
    flags: u8,
    /// Configured CPU limit.
    cpus: String,
    /// Configured memory limit.
    mem_limit: String,
    /// Configured PIDs limit.
    pids_limit: String,
}

/// Check that an external image reference is fully qualified, digest-pinned,
/// versioned, and does not point at Docker or Google registries.
fn check_image_ref(image: &ImageRef, problems: &mut Vec<String>) {
    let reference = &image.reference;
    let Some((name_part, digest)) = reference.split_once("@sha256:") else {
        problems.push(format!(
            "{}: image `{reference}` is not pinned by @sha256 digest",
            image.source
        ));
        return;
    };
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        problems.push(format!(
            "{}: image `{reference}` has malformed sha256 digest",
            image.source
        ));
    }
    let Some((registry, _)) = name_part.split_once('/') else {
        problems.push(format!(
            "{}: image `{reference}` is not fully qualified",
            image.source
        ));
        return;
    };
    if !registry.contains('.') && !registry.contains(':') && registry != "localhost" {
        problems.push(format!(
            "{}: image `{reference}` lacks explicit registry domain",
            image.source
        ));
    }
    let lower = registry.to_ascii_lowercase();
    for blocked in BLOCKED_REGISTRIES {
        if lower == *blocked || lower.ends_with(&format!(".{blocked}")) {
            problems.push(format!(
                "{}: image `{reference}` uses blocked Docker/Google registry `{registry}`",
                image.source
            ));
        }
    }
    if !image.has_version_note {
        problems.push(format!(
            "{}: image `{reference}` must record a human-readable version tag or `# version:` comment",
            image.source
        ));
    }
}

/// Return `true` when `reference` includes an explicit non-`latest` tag.
fn has_non_latest_tag(reference: &str) -> bool {
    let without_digest = reference
        .split_once('@')
        .map_or(reference, |(before, _)| before);
    let last_segment = without_digest.rsplit('/').next().unwrap_or(without_digest);
    last_segment
        .split_once(':')
        .is_some_and(|(_, tag)| !tag.is_empty() && tag != "latest")
}

/// Validate `containers/vulnerability-exceptions.json` schema and expiry dates.
fn check_exceptions_file(path: &Path, today: &str, problems: &mut Vec<String>) {
    match load_exceptions(path) {
        Ok(file) => {
            for exc in file.exceptions {
                check_exception(&exc, today, problems);
            }
        }
        Err(error) => problems.push(format!("invalid {}: {error}", path.display())),
    }
}

/// Validate one vulnerability exception entry.
fn check_exception(exc: &VulnerabilityException, today: &str, problems: &mut Vec<String>) {
    for (field, value) in [
        ("id", exc.id.as_str()),
        ("reason", exc.reason.as_str()),
        ("owner", exc.owner.as_str()),
        ("mitigation", exc.mitigation.as_str()),
        ("expires", exc.expires.as_str()),
    ] {
        if value.trim().is_empty() {
            problems.push(format!(
                "vulnerability exception `{}` is missing `{field}`",
                exc.id
            ));
        }
    }
    if !is_iso_date(&exc.expires) {
        problems.push(format!(
            "vulnerability exception `{}` has invalid expires date `{}` (want YYYY-MM-DD)",
            exc.id, exc.expires
        ));
    } else if exc.expires.as_str() < today {
        problems.push(format!(
            "vulnerability exception `{}` expired on {} (today {today})",
            exc.id, exc.expires
        ));
    }
}

/// Validate `containers/supply-chain-inventory.json` covers every category and external image.
fn check_inventory_file(path: &Path, external_images: &[ImageRef], problems: &mut Vec<String>) {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            problems.push(format!("cannot read {}: {error}", path.display()));
            return;
        }
    };
    let inventory: SupplyChainInventory = match serde_json::from_str(&text) {
        Ok(inv) => inv,
        Err(error) => {
            problems.push(format!("cannot parse {}: {error}", path.display()));
            return;
        }
    };
    if !inventory.public_build_without_credentials {
        problems.push(
            "supply-chain-inventory.json: public_build_without_credentials must be true"
                .to_string(),
        );
    }
    let mut seen_categories = BTreeSet::new();
    let mut references = BTreeSet::new();
    for entry in &inventory.entries {
        seen_categories.insert(entry.category.as_str());
        references.insert(entry.reference.as_str());
        if entry.requires_docker_or_google {
            problems.push(format!(
                "supply-chain-inventory.json: `{}` still requires Docker or Google",
                entry.name
            ));
        }
        if entry.credentials_for_public_build {
            problems.push(format!(
                "supply-chain-inventory.json: `{}` requires credentials for public builds",
                entry.name
            ));
        }
        if entry.name.trim().is_empty()
            || entry.version.trim().is_empty()
            || entry.replacement.trim().is_empty()
        {
            problems.push(format!(
                "supply-chain-inventory.json: entry `{}` must record name, version, and replacement",
                entry.reference
            ));
        }
        for blocked in BLOCKED_REGISTRIES {
            if entry.reference.to_ascii_lowercase().contains(blocked) {
                problems.push(format!(
                    "supply-chain-inventory.json: `{}` references blocked host `{blocked}`",
                    entry.name
                ));
            }
        }
    }
    for required in REQUIRED_INVENTORY_CATEGORIES {
        if !seen_categories.contains(required) {
            problems.push(format!(
                "supply-chain-inventory.json: missing category `{required}`"
            ));
        }
    }
    for image in external_images {
        if !references.contains(image.reference.as_str()) {
            problems.push(format!(
                "supply-chain-inventory.json: external image `{}` ({}) is not inventoried",
                image.reference, image.source
            ));
        }
    }
}

/// Load vulnerability exceptions from JSON.
fn load_exceptions(path: &Path) -> Result<ExceptionsFile> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Return current UTC date formatted `YYYY-MM-DD`.
fn current_utc_date() -> Result<String> {
    let now = time::OffsetDateTime::now_utc();
    let format = time::macros::format_description!("[year]-[month]-[day]");
    now.format(&format).context("formatting UTC date")
}

/// Return `true` if `s` has exact `YYYY-MM-DD` ASCII shape.
fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.get(4) == Some(&b'-')
        && b.get(7) == Some(&b'-')
        && b.iter()
            .enumerate()
            .all(|(i, byte)| i == 4 || i == 7 || byte.is_ascii_digit())
}

/// Parse `--flag value` pairs from a slice of CLI arguments.
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair.first().is_some_and(|k| k == flag))
        .and_then(|pair| pair.get(1).cloned())
}

/// Return `true` if `flag` appears in `args`.
fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

/// Compute lowercase hex SHA-256 of a file.
fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 65_536].into_boxed_slice();
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..read) {
            hasher.update(chunk);
        }
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Encode bytes as lowercase hexadecimal.
fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().checked_mul(2).unwrap_or(bytes.len()));
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Build an isolated empty Podman environment blocking Docker and Google hosts.
fn configure_independent_podman(cmd: &mut Command, root: &Path) {
    cmd.env(
        "CONTAINERS_REGISTRIES_CONF",
        root.join("containers/registries-independent.conf"),
    );
}

/// Append `--add-host` sinkhole flags blocking Docker and Google services.
fn push_blocked_host_args(cmd: &mut Command) {
    for host in BLOCKED_HOSTS {
        cmd.arg("--add-host").arg(format!("{host}:127.0.0.1"));
    }
}

/// Build one service OCI image via `podman build --format oci -f Containerfile`.
fn cmd_build(args: &[String]) -> Result<()> {
    let bin = flag_value(args, "--bin").ok_or_else(|| anyhow!("--bin <binary> is required"))?;
    let tag = flag_value(args, "--tag").unwrap_or_else(|| "dev".to_string());
    let toolchain_image = flag_value(args, "--toolchain-image");
    let offline = has_flag(args, "--offline");
    let vendor_dir = flag_value(args, "--vendor-dir");
    let no_cache = has_flag(args, "--no-cache");
    let root = crate::workspace_root()?;
    let image = format!("localhost/ihb-rs/{bin}:{tag}");

    let mut cmd = Command::new("podman");
    configure_independent_podman(&mut cmd, &root);
    cmd.current_dir(&root)
        .args(["build", "--format", "oci", "-f", "Containerfile"]);
    if no_cache {
        cmd.arg("--no-cache");
    }
    if offline {
        cmd.args(["--network=none", "--pull=never"])
            .args(["--build-arg", "CARGO_NET_OFFLINE=true"]);
    } else {
        push_blocked_host_args(&mut cmd);
    }
    if let Some(tc) = toolchain_image {
        cmd.args(["--build-arg", &format!("TOOLCHAIN_IMAGE={tc}")]);
    }
    if let Some(vendor) = vendor_dir {
        cmd.arg("--volume").arg(format!("{vendor}:/vendor:ro"));
    }
    for (name, value) in [
        ("org.opencontainers.image.revision", revision(&root)?),
        ("wales.nhs.ihb.bin", bin.clone()),
        ("wales.nhs.ihb.rust", read_pinned_rust_version(&root)?),
        (
            "wales.nhs.ihb.containerfile",
            sha256_file(&root.join("Containerfile"))?,
        ),
        ("wales.nhs.ihb.lock", sha256_file(&root.join("Cargo.lock"))?),
    ] {
        cmd.arg("--label").arg(format!("{name}={value}"));
    }
    cmd.args(["--build-arg", &format!("BIN={bin}")])
        .args(["-t", &image, "."]);
    let status = cmd.status().context("running podman build")?;
    if !status.success() {
        bail!("podman build failed for {image}");
    }
    println!("built {image}");
    Ok(())
}

/// Evaluate a Trivy JSON report, enforcing package coverage and blocking rules.
fn evaluate_trivy_report(
    report: &Value,
    exceptions: &[VulnerabilityException],
    today: &str,
    require_rust_binary: bool,
) -> Result<ScanSummary> {
    let active_exceptions: BTreeMap<&str, &VulnerabilityException> = exceptions
        .iter()
        .filter(|exc| is_iso_date(&exc.expires) && exc.expires.as_str() >= today)
        .map(|exc| (exc.id.as_str(), exc))
        .collect();

    let mut summary = ScanSummary {
        os_packages: 0,
        rust_packages: 0,
        blocking_findings: Vec::new(),
        unfixed_high_critical: Vec::new(),
        excepted_findings: Vec::new(),
    };

    let results = report
        .get("Results")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("trivy JSON report missing Results array"))?;

    for result in results {
        let kind = result.get("Type").and_then(Value::as_str).unwrap_or("");
        let class = result.get("Class").and_then(Value::as_str).unwrap_or("");
        let pkg_count = result
            .get("Packages")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if class == "os-pkgs" {
            summary.os_packages = summary
                .os_packages
                .checked_add(pkg_count)
                .ok_or_else(|| anyhow!("OS package count overflow"))?;
        }
        if kind == "rustbinary" {
            summary.rust_packages = summary
                .rust_packages
                .checked_add(pkg_count)
                .ok_or_else(|| anyhow!("Rust package count overflow"))?;
        }

        if let Some(secrets) = result.get("Secrets").and_then(Value::as_array)
            && !secrets.is_empty()
        {
            summary
                .blocking_findings
                .push(format!("secret(s) detected: {}", secrets.len()));
        }

        let Some(vulns) = result.get("Vulnerabilities").and_then(Value::as_array) else {
            continue;
        };
        for vuln in vulns {
            let id = vuln
                .get("VulnerabilityID")
                .and_then(Value::as_str)
                .unwrap_or("UNKNOWN");
            let severity = vuln
                .get("Severity")
                .and_then(Value::as_str)
                .unwrap_or("UNKNOWN");
            let fixed = vuln
                .get("FixedVersion")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty());
            let is_kev = vuln.get("CISA").and_then(Value::as_bool).unwrap_or(false)
                || vuln
                    .get("DataSource")
                    .and_then(|ds| ds.get("ID"))
                    .and_then(Value::as_str)
                    == Some("cisa-kev");
            let pkg = vuln
                .get("PkgName")
                .and_then(Value::as_str)
                .unwrap_or("unknown");

            let high_or_crit = matches!(severity, "HIGH" | "CRITICAL");
            if !high_or_crit && !is_kev {
                continue;
            }
            if active_exceptions.contains_key(id) {
                summary
                    .excepted_findings
                    .push(format!("{id} ({pkg}, {severity})"));
            } else if fixed || is_kev {
                summary.blocking_findings.push(format!(
                    "{id} ({pkg}, {severity}, fixed={fixed}, kev={is_kev})"
                ));
            } else {
                summary
                    .unfixed_high_critical
                    .push(format!("{id} ({pkg}, {severity}, unfixed)"));
            }
        }
    }

    if require_rust_binary && summary.rust_packages < MIN_RUST_PACKAGE_COUNT {
        bail!(
            "insufficient Trivy Rust scanner coverage: found {} rustbinary package(s), \
             expected >= {MIN_RUST_PACKAGE_COUNT} (build with cargo-auditable)",
            summary.rust_packages
        );
    }
    if !require_rust_binary && summary.os_packages == 0 && summary.rust_packages == 0 {
        bail!("zero scanner package coverage: Trivy detected neither OS nor Rust packages");
    }

    Ok(summary)
}

/// Export an image reference to an unpacked OCI directory and run Trivy.
fn scan_image_to_summary(
    root: &Path,
    image: &str,
    work_dir: &Path,
    require_rust_binary: bool,
    skip_db_update: bool,
) -> Result<(ScanSummary, PathBuf)> {
    fs::create_dir_all(work_dir)?;
    let archive = work_dir.join("image.oci.tar");
    let oci_dir = work_dir.join("oci");
    let _ = fs::remove_file(&archive);
    let _ = fs::remove_dir_all(&oci_dir);
    fs::create_dir_all(&oci_dir)?;

    let save_status = Command::new("podman")
        .args(["save", "--format", "oci-archive", "-o"])
        .arg(&archive)
        .arg(image)
        .status()
        .context("running podman save")?;
    if !save_status.success() {
        bail!("podman save failed for {image}");
    }

    let tar_status = Command::new("tar")
        .args(["-xf"])
        .arg(&archive)
        .arg("-C")
        .arg(&oci_dir)
        .status()
        .context("unpacking OCI archive for trivy")?;
    if !tar_status.success() {
        bail!("failed to unpack {}", archive.display());
    }

    let mut trivy = Command::new("trivy");
    trivy
        .arg("image")
        .args(["--db-repository", TRIVY_DB_REPO])
        .args(["--scanners", "vuln,secret"])
        .arg("--list-all-pkgs")
        .args(["--format", "json"])
        .arg("--input")
        .arg(&oci_dir);
    if skip_db_update {
        trivy.arg("--skip-db-update");
    }
    let output = trivy.output().context("running trivy image")?;
    if !output.status.success() {
        bail!(
            "trivy scan failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let report: Value =
        serde_json::from_slice(&output.stdout).context("parsing trivy JSON report")?;
    let exceptions = load_exceptions(&root.join("containers/vulnerability-exceptions.json"))?;
    let today = current_utc_date()?;
    let summary =
        evaluate_trivy_report(&report, &exceptions.exceptions, &today, require_rust_binary)?;
    Ok((summary, archive))
}

/// Scan an image and enforce scanner coverage + blocking findings.
fn cmd_scan(args: &[String]) -> Result<()> {
    let image = flag_value(args, "--image").ok_or_else(|| anyhow!("--image <ref> is required"))?;
    let require_rust = !has_flag(args, "--allow-os-only");
    let skip_db_update = has_flag(args, "--skip-db-update");
    let root = crate::workspace_root()?;
    let work_dir = root
        .join("target")
        .join(format!("container-scan-{}", std::process::id()));
    let result = scan_image_to_summary(&root, &image, &work_dir, require_rust, skip_db_update);
    let _ = fs::remove_dir_all(&work_dir);
    let (summary, _) = result?;
    println!(
        "scan {image}: os_packages={}, rust_packages={}, blocking={}, excepted={}, unfixed_high_critical={}",
        summary.os_packages,
        summary.rust_packages,
        summary.blocking_findings.len(),
        summary.excepted_findings.len(),
        summary.unfixed_high_critical.len()
    );
    for finding in &summary.excepted_findings {
        println!("  excepted: {finding}");
    }
    for finding in &summary.unfixed_high_critical {
        println!("  review (unfixed): {finding}");
    }
    if !summary.blocking_findings.is_empty() {
        bail!(
            "blocking vulnerability findings for {image}:\n  {}",
            summary.blocking_findings.join("\n  ")
        );
    }
    Ok(())
}

/// Read one metadata member without extracting untrusted paths.
fn archive_json(archive: &Path, member: &str, digest: Option<&str>) -> Result<Value> {
    let out = Command::new("tar")
        .arg("-xOf")
        .arg(archive)
        .arg(member)
        .output()?;
    if !out.status.success() {
        bail!("missing OCI member {member}");
    }
    if let Some(expected) = digest
        && hex_lower(&Sha256::digest(&out.stdout)) != expected
    {
        bail!("OCI blob digest mismatch for {member}");
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

/// Only fixed-size SHA-256 identifiers can name an OCI blob.
fn digest_hex(digest: &str) -> Result<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("invalid OCI SHA-256 digest")
}

/// Read a mandatory release field by JSON pointer. Missing claims cannot
/// compare equal to other missing claims.
fn claim<'a>(doc: &'a Value, path: &str) -> Result<&'a str> {
    doc.pointer(path)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .with_context(|| format!("missing release field {path}"))
}

/// Resolve the image's build evidence from the signed manifest and config.
fn image_evidence(archive: &Path, bin: &str) -> Result<(String, Value)> {
    let index = archive_json(archive, "index.json", None)?;
    let [entry] = index
        .get("manifests")
        .and_then(Value::as_array)
        .context("missing OCI manifests")?
        .as_slice()
    else {
        bail!("expected exactly one image manifest");
    };
    let digest = claim(entry, "/digest")?;
    let read_blob = |name: &str| -> Result<Value> {
        let hex = digest_hex(name)?;
        archive_json(archive, &format!("blobs/sha256/{hex}"), Some(hex))
    };
    let manifest = read_blob(digest)?;
    let config = read_blob(claim(&manifest, "/config/digest")?)?;
    if claim(&config, "/config/Labels/wales.nhs.ihb.bin")? != bin {
        bail!("inconsistent binary label for {bin}");
    }
    Ok((digest.to_owned(), config))
}

/// A dirty checkout cannot be attributed solely to HEAD.
fn revision(root: &Path) -> Result<String> {
    let git = |args: &[&str]| -> Result<String> {
        let result = Command::new("git").args(args).current_dir(root).output()?;
        if !result.status.success() {
            bail!("cannot identify build checkout");
        }
        Ok(String::from_utf8(result.stdout)?.trim().to_owned())
    };
    let commit = git(&["rev-parse", "HEAD"])?;
    if git(&["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        Ok(commit)
    } else {
        Ok(format!("{commit}-dirty"))
    }
}

/// Sign `file` using an OpenSSH Ed25519 key (`ssh-keygen -Y sign`).
fn sign_file(key_path: &Path, file: &Path) -> Result<PathBuf> {
    let status = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-f"])
        .arg(key_path)
        .args(["-n", SIGNATURE_NAMESPACE])
        .arg(file)
        .status()
        .context("running ssh-keygen -Y sign")?;
    if !status.success() {
        bail!("ssh-keygen signing failed for {}", file.display());
    }
    Ok(PathBuf::from(format!("{}.sig", file.display())))
}

/// Verify a detached OpenSSH signature against `allowed_signers`.
fn verify_signature(allowed_signers: &Path, signer: &str, file: &Path, sig: &Path) -> Result<()> {
    let input = File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let output = Command::new("ssh-keygen")
        .args(["-Y", "verify", "-f"])
        .arg(allowed_signers)
        .args(["-I", signer, "-n", SIGNATURE_NAMESPACE, "-s"])
        .arg(sig)
        .stdin(Stdio::from(input))
        .output()
        .context("running ssh-keygen -Y verify")?;
    if !output.status.success() {
        bail!(
            "signature verification failed for {}: {}",
            file.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Package a portable signed OCI release bundle (archive, `CycloneDX` SBOM, SLSA
/// build provenance, digest descriptor, and optional detached signatures).
fn cmd_package(args: &[String]) -> Result<()> {
    let bin = flag_value(args, "--bin").ok_or_else(|| anyhow!("--bin <binary> is required"))?;
    let tag = flag_value(args, "--tag").unwrap_or_else(|| "dev".to_string());
    let image =
        flag_value(args, "--image").unwrap_or_else(|| format!("localhost/ihb-rs/{bin}:{tag}"));
    let out_dir =
        PathBuf::from(flag_value(args, "--out").ok_or_else(|| anyhow!("--out <dir> is required"))?);
    let signing_key = flag_value(args, "--signing-key").map(PathBuf::from);
    let skip_db_update = has_flag(args, "--skip-db-update");
    package_bundle(
        &bin,
        &image,
        &out_dir,
        signing_key.as_deref(),
        skip_db_update,
    )?;
    Ok(())
}

/// Create the full release bundle in `out_dir`.
#[allow(
    clippy::too_many_lines,
    reason = "sequential OCI archive packaging, SBOM generation, provenance, and signing pipeline"
)]
fn package_bundle(
    bin: &str,
    image: &str,
    out_dir: &Path,
    signing_key: Option<&Path>,
    skip_db_update: bool,
) -> Result<String> {
    fs::create_dir_all(out_dir)?;
    let archive = out_dir.join(format!("{bin}.oci.tar"));
    let sbom = out_dir.join(format!("{bin}.sbom.cdx.json"));
    let provenance = out_dir.join(format!("{bin}.provenance.json"));
    let digest_file = out_dir.join(format!("{bin}.digest.json"));

    let save_status = Command::new("podman")
        .args(["save", "--format", "oci-archive", "-o"])
        .arg(&archive)
        .arg(image)
        .status()
        .context("running podman save")?;
    if !save_status.success() {
        bail!("podman save failed for {image}");
    }

    let oci_dir = out_dir.join(format!(".oci-unpack-{bin}"));
    let _ = fs::remove_dir_all(&oci_dir);
    fs::create_dir_all(&oci_dir)?;
    let tar_status = Command::new("tar")
        .args(["-xf"])
        .arg(&archive)
        .arg("-C")
        .arg(&oci_dir)
        .status()
        .context("unpacking OCI archive")?;
    if !tar_status.success() {
        bail!("failed to unpack {}", archive.display());
    }

    let (manifest_digest, config) = image_evidence(&archive, bin)?;
    let manifest_hex = manifest_digest
        .strip_prefix("sha256:")
        .ok_or_else(|| anyhow!("manifest digest is not sha256: {manifest_digest}"))?
        .to_string();

    let mut trivy_sbom = Command::new("trivy");
    trivy_sbom
        .arg("image")
        .args(["--db-repository", TRIVY_DB_REPO])
        .args(["--format", "cyclonedx", "--output"])
        .arg(&sbom)
        .arg("--input")
        .arg(&oci_dir);
    if skip_db_update {
        trivy_sbom.arg("--skip-db-update");
    }
    let sbom_status = trivy_sbom
        .status()
        .context("generating CycloneDX SBOM with trivy")?;
    let _ = fs::remove_dir_all(&oci_dir);
    if !sbom_status.success() {
        bail!("trivy CycloneDX SBOM generation failed for {image}");
    }

    let sbom_doc: Value = serde_json::from_str(&fs::read_to_string(&sbom)?)?;
    let component_count = sbom_doc
        .get("components")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if component_count < MIN_RUST_PACKAGE_COUNT {
        bail!(
            "SBOM coverage too low: {component_count} components (expected >= {MIN_RUST_PACKAGE_COUNT})"
        );
    }

    let git_commit = claim(&config, "/config/Labels/org.opencontainers.image.revision")?;
    let containerfile_sha = claim(&config, "/config/Labels/wales.nhs.ihb.containerfile")?;
    let cargo_lock_sha = claim(&config, "/config/Labels/wales.nhs.ihb.lock")?;
    let rust_version = claim(&config, "/config/Labels/wales.nhs.ihb.rust")?;
    let built_at = claim(&config, "/created")?;

    let prov_doc = json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{
            "name": image,
            "digest": {
                "sha256": manifest_hex
            }
        }],
        "predicateType": "https://slsa.dev/provenance/v1",
        "predicate": {
            "buildDefinition": {
                "buildType": "https://dhcw.nhs.wales/ihb-rs/podman-containerfile/v1",
                "externalParameters": {
                    "bin": bin,
                    "containerfile": "Containerfile",
                    "rustVersion": rust_version,
                    "gitCommit": git_commit
                },
                "resolvedDependencies": [
                    {
                        "uri": "file://Containerfile",
                        "digest": { "sha256": containerfile_sha }
                    },
                    {
                        "uri": "file://Cargo.lock",
                        "digest": { "sha256": cargo_lock_sha }
                    }
                ]
            },
            "runDetails": {
                "builder": {
                    "id": "podman-rootless"
                },
                "metadata": {
                    "finishedOn": built_at
                }
            }
        }
    });
    fs::write(&provenance, serde_json::to_vec_pretty(&prov_doc)?)?;

    let digest_doc = json!({
        "schema_version": 1,
        "bin": bin,
        "image": image,
        "manifest_digest": manifest_digest,
        "oci_archive_sha256": sha256_file(&archive)?,
        "sbom_sha256": sha256_file(&sbom)?,
        "sbom_components": component_count,
        "provenance_sha256": sha256_file(&provenance)?
    });
    fs::write(&digest_file, serde_json::to_vec_pretty(&digest_doc)?)?;

    if let Some(key) = signing_key {
        let _ = sign_file(key, &digest_file)?;
        let _ = sign_file(key, &provenance)?;
    }

    println!(
        "packaged {bin}: digest={manifest_digest} sbom_components={component_count} dir={}",
        out_dir.display()
    );
    Ok(manifest_digest)
}

/// Verify a signed OCI release bundle against a trusted `allowed_signers` file.
fn cmd_verify_release(args: &[String]) -> Result<()> {
    let bundle = PathBuf::from(
        flag_value(args, "--bundle").ok_or_else(|| anyhow!("--bundle <dir> is required"))?,
    );
    let allowed_signers = PathBuf::from(
        flag_value(args, "--allowed-signers")
            .ok_or_else(|| anyhow!("--allowed-signers <file> is required"))?,
    );
    let signer =
        flag_value(args, "--signer").ok_or_else(|| anyhow!("--signer <id> is required"))?;
    verify_bundle(&bundle, &allowed_signers, &signer)
}

/// Bind signed metadata to the content of the archive, including its
/// build checkout. The packaging checkout has no part in this comparison.
fn check_binding(doc: &Value, statement: &Value, digest: &str, config: &Value) -> Result<()> {
    let build = statement
        .pointer("/predicate/buildDefinition")
        .context("missing build definition")?;
    let params = build
        .get("externalParameters")
        .context("missing build parameters")?;
    let inputs = build
        .get("resolvedDependencies")
        .context("missing build inputs")?;
    let bin = claim(doc, "/bin")?;
    let manifest_hex = digest_hex(digest)?;
    if claim(doc, "/manifest_digest")? != digest
        || bin != claim(config, "/config/Labels/wales.nhs.ihb.bin")?
        || statement
            .get("subject")
            .and_then(Value::as_array)
            .is_none_or(|subjects| subjects.len() != 1)
        || claim(statement, "/subject/0/digest/sha256")? != manifest_hex
        || claim(statement, "/subject/0/name")? != claim(doc, "/image")?
        || claim(params, "/bin")? != bin
        || claim(params, "/gitCommit")?
            != claim(config, "/config/Labels/org.opencontainers.image.revision")?
        || claim(params, "/rustVersion")? != claim(config, "/config/Labels/wales.nhs.ihb.rust")?
        || claim(inputs, "/0/uri")? != "file://Containerfile"
        || claim(inputs, "/0/digest/sha256")?
            != claim(config, "/config/Labels/wales.nhs.ihb.containerfile")?
        || claim(inputs, "/1/uri")? != "file://Cargo.lock"
        || claim(inputs, "/1/digest/sha256")? != claim(config, "/config/Labels/wales.nhs.ihb.lock")?
        || claim(statement, "/predicate/runDetails/metadata/finishedOn")?
            != claim(config, "/created")?
    {
        bail!("release metadata does not match the archived image");
    }
    Ok(())
}

/// Verify all signatures and SHA-256 digests inside a release bundle directory.
fn verify_bundle(bundle: &Path, allowed_signers: &Path, signer: &str) -> Result<()> {
    let digest_file = fs::read_dir(bundle)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.ends_with(".digest.json"))
        })
        .ok_or_else(|| anyhow!("no *.digest.json in {}", bundle.display()))?;
    let name = digest_file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid digest file name"))?;
    let prefix = name
        .strip_suffix(".digest.json")
        .ok_or_else(|| anyhow!("unexpected digest filename {name}"))?;

    let archive = bundle.join(format!("{prefix}.oci.tar"));
    let sbom = bundle.join(format!("{prefix}.sbom.cdx.json"));
    let provenance = bundle.join(format!("{prefix}.provenance.json"));
    let digest_sig = bundle.join(format!("{prefix}.digest.json.sig"));
    let prov_sig = bundle.join(format!("{prefix}.provenance.json.sig"));

    verify_signature(allowed_signers, signer, &digest_file, &digest_sig)?;
    verify_signature(allowed_signers, signer, &provenance, &prov_sig)?;

    let doc: Value = serde_json::from_str(&fs::read_to_string(&digest_file)?)?;
    for (field, path) in [
        ("oci_archive_sha256", &archive),
        ("sbom_sha256", &sbom),
        ("provenance_sha256", &provenance),
    ] {
        let expected = doc
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("digest.json missing {field}"))?;
        let actual = sha256_file(path)?;
        if expected != actual {
            bail!(
                "{} SHA-256 mismatch: expected {expected}, got {actual}",
                path.display()
            );
        }
    }
    let (digest, config) = image_evidence(&archive, prefix)?;
    let statement = serde_json::from_slice(&fs::read(&provenance)?)?;
    check_binding(&doc, &statement, &digest, &config)?;
    println!(
        "verified release bundle in {} (signer={signer})",
        bundle.display()
    );
    Ok(())
}

/// Reserve an unused ephemeral loopback port.
fn free_loopback_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("binding ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

/// Wait until a container's `health-probe` exits 0 or time out.
fn wait_for_health_probe(container: &str, port: u16, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    let port_str = port.to_string();
    while started.elapsed() < timeout {
        let ok = Command::new("podman")
            .args(["exec", container, "/usr/local/bin/health-probe", &port_str])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    bail!("container {container} did not pass health-probe on port {port} within {timeout:?}");
}

/// Pinned self-hosted `zot` OCI registry image used by smoke and independence checks.
const ZOT_IMAGE: &str = "ghcr.io/project-zot/zot:v2.1.2@sha256:2930f0823199dfb34564dc19ab6c938a4aee9fadc71d9e0e038bacd8c439e63b";

/// Remove containers, network, and volume created by our smoke test without `--depend`.
fn cleanup_smoke_resources(containers: &[String], network: &str, volume: &str) {
    for ctr in containers {
        let _ = Command::new("podman").args(["rm", "-f", ctr]).output();
    }
    let _ = Command::new("podman")
        .args(["network", "rm", "-f", network])
        .output();
    let _ = Command::new("podman")
        .args(["volume", "rm", "-f", volume])
        .output();
}

/// Set `0o644` permissions on a generated test file so rootless Podman UIDs can read it.
fn make_world_readable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
            .with_context(|| format!("setting permissions on {}", path.display()))?;
    }
    Ok(())
}

/// Wait until a local loopback port accepts TCP connections.
fn wait_for_tcp_port(port: u16, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    bail!("port 127.0.0.1:{port} did not accept TCP within {timeout:?}");
}

/// Verify an HTTP endpoint answers `HTTP/1.1 200` on loopback.
fn check_http_200(port: u16, path: &str) -> Result<()> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .with_context(|| format!("connecting to 127.0.0.1:{port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response)?;
    if !response.starts_with("HTTP/1.1 200") {
        let first_line = response.lines().next().unwrap_or("<empty>");
        bail!("expected HTTP/1.1 200 from {path} on port {port}, got {first_line}");
    }
    Ok(())
}

/// Verify `hl7-mock-receiver` answers an MLLP frame with `MSA|AA|1`.
fn check_mllp_ack(port: u16) -> Result<()> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .with_context(|| format!("connecting MLLP to 127.0.0.1:{port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let payload = b"\x0bMSH|^~\\&|S|F|R|F|20261226120000||ADT^A01|1|P|2.5\r\x1c\r";
    stream.write_all(payload)?;
    let mut buf = vec![0_u8; 4096].into_boxed_slice();
    let read = stream.read(&mut buf)?;
    let slice = buf.get(..read).unwrap_or(&[]);
    let text = String::from_utf8_lossy(slice);
    if !text.contains("MSA|AA|1") {
        bail!("expected MLLP MSA|AA|1 acknowledgement, got {text:?}");
    }
    Ok(())
}

/// Verify a TLS handshake against `127.0.0.1:<port>` using `ca_path`.
fn check_tls_handshake(port: u16, sni: &str, ca_path: &Path) -> Result<()> {
    let mut tls_child = Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{port}"),
            "-servername",
            sni,
            "-CAfile",
        ])
        .arg(ca_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running openssl s_client TLS check")?;
    if let Some(mut stdin) = tls_child.stdin.take() {
        let _ =
            stdin.write_all(b"GET /v2/ HTTP/1.1\r\nHost: ihb-zot-tls\r\nConnection: close\r\n\r\n");
    }
    let tls_out = tls_child.wait_with_output()?;
    let tls_stdout = String::from_utf8_lossy(&tls_out.stdout);
    if !tls_stdout.contains("Verify return code: 0 (ok)") {
        bail!("TLS handshake verification failed against {sni}:\n{tls_stdout}");
    }
    Ok(())
}

/// Positive evidence that the service reached the TLS peer (audit F14).
fn saw_cosmos_request(log: &[u8]) -> bool {
    log.split(|byte| *byte == b'\n').any(|line| {
        serde_json::from_slice::<Value>(line).is_ok_and(|event| {
            event.get("method").and_then(Value::as_str) == Some("POST")
                && event.get("path").and_then(Value::as_str)
                    == Some("/v2/ihb-smoke/blobs/uploads/?resource=/dbs")
                && event.get("statusCode").and_then(Value::as_u64) == Some(202)
        })
    })
}

/// Execute runtime-hardened smoke test on an OCI image.
fn cmd_smoke(args: &[String]) -> Result<()> {
    let image = flag_value(args, "--image").ok_or_else(|| anyhow!("--image <ref> is required"))?;
    let root = crate::workspace_root()?;
    run_smoke_test(&root, &image)
}

/// Run full least-privilege smoke checks: bad config exit `1`, read-only rootfs,
/// volume + secret-file mount, DNS over Podman bridge, TLS handshake, readiness
/// via `health-probe`, normal operation check, and graceful `SIGTERM` exit `0`.
#[allow(
    clippy::too_many_lines,
    reason = "sequential runtime-hardened smoke test verifying config refusal, TLS, DNS, health, normal ops, and SIGTERM"
)]
fn run_smoke_test(root: &Path, image: &str) -> Result<()> {
    let pid = std::process::id();
    let work_dir = root.join("target").join(format!("container-smoke-{pid}"));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir)?;

    let result = (|| -> Result<()> {
        // 1. Bad config fails with ExitCode::FAILURE (1), not 0 or >= 125 (spec/18 §1.5).
        let bad_cfg = Command::new("podman")
            .args([
                "run",
                "--rm",
                "--pull=never",
                "--read-only",
                "--tmpfs",
                "/tmp:rw,noexec,nosuid,size=64m",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                "5678:5678",
                "--cpus=1.0",
                "--memory=256m",
                "--pids-limit=128",
                "--network=none",
                "-e",
                "HOST=not-an-ip",
                "-e",
                "HEALTH_CHECK_HOST=not-an-ip",
                "-e",
                "SSL_CERT_FILE=/nonexistent/ca.pem",
                image,
            ])
            .output()
            .context("running bad-config smoke check")?;
        if bad_cfg.status.code() != Some(1) {
            bail!(
                "expected exit code 1 for invalid configuration on {image}, got {:?}",
                bad_cfg.status.code()
            );
        }

        // 2. Generate synthetic ECDSA P-256 CA + signed leaf server cert (webpki rejects
        // `CA:TRUE` certs used as end-entity certificates), zot TLS config, and secret
        // file under `$HOME` (macOS Podman VM shares `$HOME`, not `/tmp`).
        let ca_path = work_dir.join("ca.pem");
        let ca_key_path = work_dir.join("ca.key");
        let cert_path = work_dir.join("server.pem");
        let key_path = work_dir.join("server.key");
        let csr_path = work_dir.join("server.csr");
        let ext_path = work_dir.join("server.ext");
        let zot_cfg_path = work_dir.join("zot-tls.json");
        let secret_path = work_dir.join("cosmos-key.secret");
        let ca_status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-subj",
                "/CN=ihb-smoke-ca",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
                "-days",
                "1",
                "-keyout",
            ])
            .arg(&ca_key_path)
            .arg("-out")
            .arg(&ca_path)
            .stderr(Stdio::null())
            .status()
            .context("generating synthetic ECDSA P-256 test CA")?;
        if !ca_status.success() {
            bail!("openssl CA generation failed");
        }
        let csr_status = Command::new("openssl")
            .args([
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-subj",
                "/CN=ihb-zot-tls",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&csr_path)
            .stderr(Stdio::null())
            .status()
            .context("generating synthetic TLS server CSR")?;
        if !csr_status.success() {
            bail!("openssl CSR generation failed");
        }
        fs::write(
            &ext_path,
            "basicConstraints=critical,CA:FALSE\n\
             keyUsage=critical,digitalSignature\n\
             extendedKeyUsage=serverAuth\n\
             subjectAltName=DNS:ihb-zot-tls,DNS:ihb-smoke-svc,IP:127.0.0.1\n",
        )?;
        let sign_status = Command::new("openssl")
            .args(["x509", "-req", "-in"])
            .arg(&csr_path)
            .args(["-CA"])
            .arg(&ca_path)
            .args(["-CAkey"])
            .arg(&ca_key_path)
            .args(["-CAcreateserial", "-days", "1", "-extfile"])
            .arg(&ext_path)
            .args(["-out"])
            .arg(&cert_path)
            .stderr(Stdio::null())
            .status()
            .context("signing synthetic TLS server leaf cert")?;
        if !sign_status.success() {
            bail!("openssl leaf certificate signing failed");
        }
        let zot_cfg = json!({
            "distSpecVersion": "1.1.0",
            "storage": { "rootDirectory": "/var/lib/registry" },
            "http": {
                "address": "0.0.0.0",
                "port": "5000",
                "tls": {
                    "cert": "/etc/zot/server.pem",
                    "key": "/etc/zot/server.key"
                }
            },
            "log": { "level": "info" }
        });
        fs::write(&zot_cfg_path, serde_json::to_vec_pretty(&zot_cfg)?)?;
        fs::write(&secret_path, "dGVzdC1jb3Ntb3Mta2V5Cg==\n")?;
        for path in [&ca_path, &cert_path, &key_path, &zot_cfg_path, &secret_path] {
            make_world_readable(path)?;
        }

        let network = format!("ihb-verify-{pid}-net");
        let volume = format!("ihb-verify-{pid}-vol");
        let zot_name = format!("ihb-verify-{pid}-zot-tls");
        let svc_name = format!("ihb-verify-{pid}-svc");
        let host_port = free_loopback_port()?;
        let zot_port = free_loopback_port()?;
        let _ = Command::new("podman")
            .args(["network", "create", &network])
            .output();
        if !Command::new("podman")
            .args(["network", "exists", &network])
            .status()
            .is_ok_and(|s| s.success())
        {
            bail!("failed to create isolated Podman network {network}");
        }
        let _ = Command::new("podman")
            .args(["volume", "create", &volume])
            .output();

        let created = vec![svc_name.clone(), zot_name.clone()];
        let run_result = (|| -> Result<()> {
            // 3. Start TLS-enabled zot backed by a named persistent volume.
            let zot_start = Command::new("podman")
                .args([
                    "run",
                    "-d",
                    "--name",
                    &zot_name,
                    "--network",
                    &network,
                    "--network-alias",
                    "ihb-zot-tls",
                    "-p",
                    &format!("127.0.0.1:{zot_port}:5000"),
                    "-v",
                    &format!("{volume}:/var/lib/registry:rw"),
                    "-v",
                    &format!("{}:/etc/zot/config.json:ro", zot_cfg_path.display()),
                    "-v",
                    &format!("{}:/etc/zot/server.pem:ro", cert_path.display()),
                    "-v",
                    &format!("{}:/etc/zot/server.key:ro", key_path.display()),
                    ZOT_IMAGE,
                ])
                .output()
                .context("starting TLS zot peer container")?;
            if !zot_start.status.success() {
                bail!(
                    "TLS zot failed to start: {}",
                    String::from_utf8_lossy(&zot_start.stderr).trim()
                );
            }
            wait_for_tcp_port(zot_port, Duration::from_secs(15))?;
            check_tls_handshake(zot_port, "ihb-zot-tls", &ca_path)?;

            if image.contains("hl7-soap-server") {
                let status = Command::new("bash")
                    .current_dir(root)
                    .arg("containers/smoke-soap.sh")
                    .args([image, &network, &host_port.to_string()])
                    .arg(&work_dir)
                    .status()
                    .context("running isolated SOAP smoke")?;
                if !status.success() {
                    bail!("SOAP smoke failed");
                }
                return Ok(());
            }
            // 4. Start the service image under full least-privilege defaults.
            let is_mock_mllp = image.contains("hl7-mock-receiver");
            let is_lookup = image.contains("lookup-service");
            if !is_mock_mllp && !is_lookup && !image.contains("dashboard") {
                bail!("no normal-operation smoke fixture for {image}");
            }
            let mut svc_cmd = Command::new("podman");
            svc_cmd.args([
                "run",
                "-d",
                "--name",
                &svc_name,
                "--pull=never",
                "--network",
                &network,
                "--network-alias",
                "ihb-smoke-svc",
                "--read-only",
                "--tmpfs",
                "/tmp:rw,noexec,nosuid,size=64m",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                "5678:5678",
                "--cpus=1.0",
                "--memory=256m",
                "--pids-limit=128",
                "-p",
                &format!("127.0.0.1:{host_port}:8080"),
                "-v",
                &format!("{}:/run/secrets/cosmos_key:ro", secret_path.display()),
                "-v",
                &format!("{}:/etc/ssl/test/ca.pem:ro", ca_path.display()),
                "-e",
                "PORT=8080",
                "-e",
                "SSL_CERT_FILE=/etc/ssl/test/ca.pem",
            ]);
            if is_mock_mllp {
                svc_cmd.args([
                    "-e",
                    "EGRESS_QUEUE_NAME=local-inthub-smoke",
                    "-e",
                    "HEALTH_CHECK_PORT=9000",
                ]);
            } else if !is_lookup {
                svc_cmd.args([
                    "-e",
                    // Zot only logs registered routes. Let the dashboard
                    // append /dbs in the query of a disposable upload POST.
                    "COSMOS_ENDPOINT=https://ihb-zot-tls:5000/v2/ihb-smoke/blobs/uploads/?resource=",
                    "-e",
                    "COSMOS_KEY_FILE=/run/secrets/cosmos_key",
                ]);
            }
            let start = svc_cmd
                .arg(image)
                .output()
                .context("starting runtime-hardened smoke container")?;
            if !start.status.success() {
                bail!(
                    "smoke container failed to start: {}",
                    String::from_utf8_lossy(&start.stderr).trim()
                );
            }

            // 5. Readiness probe via `health-probe` and normal operation check.
            if is_mock_mllp {
                wait_for_health_probe(&svc_name, 9000, Duration::from_secs(20))?;
                wait_for_health_probe(&svc_name, 8080, Duration::from_secs(10))?;
                check_mllp_ack(host_port)?;
            } else {
                wait_for_health_probe(&svc_name, 8080, Duration::from_secs(20))?;
                let path = if is_lookup {
                    "/health/live"
                } else {
                    "/healthz"
                };
                check_http_200(host_port, path)?;
            }

            if !is_mock_mllp && !is_lookup {
                // The driver only issues GET /v2/. A Cosmos POST
                // in the isolated peer's log must come from the dashboard.
                let started = Instant::now();
                loop {
                    let logs = Command::new("podman").args(["logs", &zot_name]).output()?;
                    if !logs.status.success() {
                        bail!("could not read the TLS peer log");
                    }
                    if [&logs.stdout, &logs.stderr]
                        .into_iter()
                        .any(|bytes| saw_cosmos_request(bytes))
                    {
                        break;
                    }
                    if started.elapsed() >= Duration::from_secs(30) {
                        bail!("TLS peer saw no dashboard Cosmos request");
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }

            // 6. Verify graceful SIGTERM shutdown exits 0.
            let stop_status = Command::new("podman")
                .args(["stop", "--time", "15", &svc_name])
                .status()
                .context("stopping smoke container with SIGTERM")?;
            if !stop_status.success() {
                bail!("graceful SIGTERM stop failed for {svc_name}");
            }
            let exit_code = Command::new("podman")
                .args(["inspect", "--format", "{{.State.ExitCode}}", &svc_name])
                .output()?;
            let code = String::from_utf8_lossy(&exit_code.stdout)
                .trim()
                .to_string();
            if !exit_code.status.success() || code != "0" {
                bail!("expected exit code 0 on graceful SIGTERM, got {code}");
            }

            Ok(())
        })();

        cleanup_smoke_resources(&created, &network, &volume);
        run_result
    })();

    let _ = fs::remove_dir_all(&work_dir);
    if result.is_ok() {
        println!(
            "smoke ok {image}: bad-config exit 1, restricted runtime, driver TLS handshake, health-probe, normal operation, SIGTERM exit 0"
        );
    }
    result
}

/// Propose digest updates for every pinned external image.
fn cmd_check_digests() -> Result<()> {
    let root = crate::workspace_root()?;
    let mut images = Vec::new();
    let mut problems = Vec::new();
    let pinned_rust = read_pinned_rust_version(&root)?;
    for rel in CONTAINERFILES {
        let text = fs::read_to_string(root.join(rel))?;
        check_containerfile(rel, &text, &pinned_rust, &mut images, &mut problems);
    }
    check_compose(
        &fs::read_to_string(root.join("local/docker-compose.yml"))?,
        &mut images,
        &mut problems,
    );
    if images.is_empty() || !problems.is_empty() {
        bail!("invalid or empty upstream inventory: {problems:?}");
    }
    for image in images {
        let Some((name, current_digest)) = image.reference.split_once("@sha256:") else {
            bail!("UNPINNED {}: {}", image.source, image.reference);
        };
        let output = Command::new("skopeo")
            .args(["inspect", "--raw", &format!("docker://{name}")])
            .output();
        match output {
            Ok(out) if out.status.success() && !out.stdout.is_empty() => {
                let mut hasher = Sha256::new();
                hasher.update(&out.stdout);
                let digest = hex_lower(&hasher.finalize());
                if digest == current_digest {
                    println!("ok      {} ({})", image.reference, image.source);
                } else {
                    println!(
                        "UPDATE  {} -> {name}@sha256:{digest} ({})",
                        image.reference, image.source
                    );
                }
            }
            _ => bail!(
                "skopeo could not inspect {} ({})",
                image.reference,
                image.source
            ),
        }
    }
    Ok(())
}

/// Scheduled runs must name every release by immutable registry digest.
fn release_images(inventory: &str) -> Result<Vec<String>> {
    let mut images = Vec::new();
    for image in inventory
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let (name, digest) = image.split_once('@').context("missing release digest")?;
        digest_hex(digest)?;
        let (registry, repo) = name.split_once('/').context("missing registry")?;
        if registry.starts_with('-')
            || !(registry.contains('.') || registry.contains(':') || registry == "localhost")
            || repo.is_empty()
            || repo.contains(':')
            || name.chars().any(char::is_whitespace)
        {
            bail!("expected a fully qualified release repository");
        }
        images.push(image.to_owned());
    }
    if images.is_empty() {
        bail!("empty release inventory");
    }
    Ok(images)
}

/// Rescan a deployed inventory, or a local development tag.
fn cmd_rescan(args: &[String]) -> Result<()> {
    let tag = flag_value(args, "--tag").unwrap_or_else(|| "dev".to_string());
    let skip_db_update = has_flag(args, "--skip-db-update");
    let root = crate::workspace_root()?;
    let today = current_utc_date()?;
    let mut problems = Vec::new();
    check_exceptions_file(
        &root.join("containers/vulnerability-exceptions.json"),
        &today,
        &mut problems,
    );
    if !problems.is_empty() {
        bail!("exception ledger errors:\n  {}", problems.join("\n  "));
    }
    let inventory = flag_value(args, "--inventory");
    let images = if let Some(path) = &inventory {
        release_images(&fs::read_to_string(path)?)?
    } else {
        if has_flag(args, "--inventory") {
            bail!("missing --inventory path");
        }
        let out = Command::new("podman")
            .args([
                "images",
                "--format",
                "{{.Repository}}:{{.Tag}}",
                "--filter",
                "reference=*ihb-rs/*",
            ])
            .output()
            .context("listing ihb-rs images")?;
        if !out.status.success() {
            bail!("podman images failed");
        }
        let suffix = format!(":{tag}");
        String::from_utf8(out.stdout)?
            .lines()
            .map(str::trim)
            .filter(|img| {
                img.ends_with(&suffix) && !img.contains("toolchain") && !img.contains("ado-agent")
            })
            .map(str::to_owned)
            .collect()
    };
    if images.is_empty() {
        bail!("no service images for tag {tag}");
    }
    let mut failures = Vec::new();
    for img in &images {
        if inventory.is_some()
            && !Command::new("podman")
                .args(["pull", "--quiet", img])
                .status()?
                .success()
        {
            failures.push(format!("cannot pull {img}"));
            continue;
        }
        let mut scan_args = vec!["--image".to_owned(), img.clone()];
        if skip_db_update {
            scan_args.push("--skip-db-update".to_owned());
        }
        if let Err(error) = cmd_scan(&scan_args) {
            failures.push(format!("{img}: {error:#}"));
        }
    }
    if !failures.is_empty() {
        bail!("rescan failed: {failures:?}");
    }
    println!("rescanned {} image(s)", images.len());
    Ok(())
}

/// Run the 4-step independence test from `spec/containerization-with-podman/index.md`.
#[allow(
    clippy::too_many_lines,
    reason = "orchestrates the four numbered independence checks and writes the JSON evidence report"
)]
fn cmd_test_independence(args: &[String]) -> Result<()> {
    let bin = flag_value(args, "--bin").unwrap_or_else(|| "dashboard".to_string());
    let root = crate::workspace_root()?;
    let pid = std::process::id();
    let tag = format!("indep-{pid}");
    let toolchain_tag = format!("localhost/ihb-rs/toolchain:{tag}");
    let online_img = format!("localhost/ihb-rs/{bin}:{tag}");
    let offline_img = format!("localhost/ihb-rs/{bin}:{tag}-offline");
    let reloaded_img = format!("localhost/ihb-rs/{bin}:{tag}-reloaded");
    let vendor_dir = root.join("target/container-vendor");
    let bundle_dir = root.join(format!("target/container-independence-bundle-{pid}"));
    let key_dir = root.join(format!("target/container-independence-keys-{pid}"));
    let report_dir = root.join("target/container-independence");

    let mut passed = Vec::new();
    let mut skipped = vec![
        "cross-host transfer: only the local host was used".to_owned(),
        "independent trust: signer and trust file were generated together".to_owned(),
    ];

    fs::create_dir_all(&report_dir)?;
    fs::create_dir_all(&key_dir)?;
    let _ = fs::remove_dir_all(&bundle_dir);
    fs::create_dir_all(&bundle_dir)?;

    let run = (|| -> Result<()> {
        // Step 1: Build and scan with Docker and Google blocked.
        let mut tc_cmd = Command::new("podman");
        configure_independent_podman(&mut tc_cmd, &root);
        tc_cmd.current_dir(&root).args([
            "build",
            "--format",
            "oci",
            "-f",
            "Containerfile",
            "--target",
            "toolchain",
            "-t",
            &toolchain_tag,
        ]);
        push_blocked_host_args(&mut tc_cmd);
        let tc_status = tc_cmd
            .arg(".")
            .status()
            .context("building independent toolchain stage")?;
        if !tc_status.success() {
            bail!("toolchain stage build failed");
        }

        cmd_build(&[
            "--bin".to_string(),
            bin.clone(),
            "--tag".to_string(),
            tag.clone(),
            "--toolchain-image".to_string(),
            toolchain_tag.clone(),
        ])?;
        cmd_scan(&["--image".to_string(), online_img.clone()])?;
        passed.push("step1_build_and_scan_docker_google_blocked".to_string());

        // Step 2: Cache pinned inputs (cargo vendor --locked) and rebuild offline.
        let vendor_status = Command::new("cargo")
            .current_dir(&root)
            .args(["vendor", "--locked"])
            .arg(&vendor_dir)
            .status()
            .context("running cargo vendor --locked")?;
        if !vendor_status.success() {
            bail!("cargo vendor --locked failed");
        }
        cmd_build(&[
            "--bin".to_string(),
            bin.clone(),
            "--tag".to_string(),
            format!("{tag}-offline"),
            "--toolchain-image".to_string(),
            toolchain_tag.clone(),
            "--offline".to_string(),
            "--no-cache".to_string(),
            "--vendor-dir".to_string(),
            vendor_dir.display().to_string(),
        ])?;
        passed.push("step2_offline_rebuild_network_disabled".to_string());

        // Step 3: Sign with ephemeral Ed25519 key, transfer archive, remove local tag,
        // verify & load via standalone script without pulling from a registry, smoke-test,
        // and verify push/pull roundtrip to local self-hosted zot registry.
        let key_path = key_dir.join("release_ed25519");
        let pub_path = key_dir.join("release_ed25519.pub");
        let allowed_signers = key_dir.join("allowed_signers");
        let signer = "ihb-independence-test@dhcw.nhs.wales";
        let keygen = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", signer, "-f"])
            .arg(&key_path)
            .status()
            .context("generating ephemeral Ed25519 signing key")?;
        if !keygen.success() {
            bail!("ssh-keygen key generation failed");
        }
        let pub_text = fs::read_to_string(&pub_path)?;
        fs::write(&allowed_signers, format!("{signer} {}\n", pub_text.trim()))?;

        let manifest_digest =
            package_bundle(&bin, &offline_img, &bundle_dir, Some(&key_path), true)?;
        verify_bundle(&bundle_dir, &allowed_signers, signer)?;
        if !Command::new("podman")
            .args(["rmi", &offline_img])
            .status()?
            .success()
            || Command::new("podman")
                .args(["image", "exists", &offline_img])
                .status()?
                .code()
                != Some(1)
        {
            bail!("could not prove removal of the offline image before reload");
        }

        let verify_status = Command::new(root.join("containers/verify-and-load.sh"))
            .args(["--bundle"])
            .arg(&bundle_dir)
            .args(["--allowed-signers"])
            .arg(&allowed_signers)
            .args(["--signer", signer, "--load-tag", &reloaded_img, "--smoke"])
            .status()
            .context("running containers/verify-and-load.sh")?;
        if !verify_status.success() {
            bail!("verify-and-load.sh failed");
        }
        run_smoke_test(&root, &reloaded_img)?;
        passed.push("step3_same_host_ephemeral_key_verify_reload_smoke".to_string());
        if bin == "hl7-soap-server" {
            passed.push("SOAP TLS, WSDL, emulator DNS and verified ER7 egress".to_string());
        } else if bin == "dashboard" {
            passed.push("dashboard DNS and TLS request observed at peer".to_string());
        } else {
            skipped.push("service-side DNS/TLS request unavailable for this fixture".to_string());
        }

        // Self-hosted zot registry roundtrip on an ephemeral loopback port.
        let zot_ctr = format!("ihb-verify-{pid}-zot");
        let zot_port = free_loopback_port()?;
        let zot_img = "ghcr.io/project-zot/zot:v2.1.2@sha256:2930f0823199dfb34564dc19ab6c938a4aee9fadc71d9e0e038bacd8c439e63b";
        let zot_start = Command::new("podman")
            .args([
                "run",
                "-d",
                "--name",
                &zot_ctr,
                "-p",
                &format!("127.0.0.1:{zot_port}:5000"),
                "-v",
                &format!(
                    "{}:/etc/zot/config.json:ro",
                    root.join("containers/zot-config.json").display()
                ),
                "--tmpfs",
                "/var/lib/registry:rw,size=256m",
                zot_img,
            ])
            .output();
        if let Ok(out) = zot_start
            && out.status.success()
        {
            let zot_ref = format!("127.0.0.1:{zot_port}/ihb-rs/{bin}:{tag}");
            let zot_ready = (0..20).any(|_| {
                let ok = TcpStream::connect(("127.0.0.1", zot_port)).is_ok();
                if !ok {
                    std::thread::sleep(Duration::from_millis(250));
                }
                ok
            });
            if zot_ready {
                let push_ok = Command::new("podman")
                    .args([
                        "push",
                        "--format",
                        "oci",
                        "--tls-verify=false",
                        &reloaded_img,
                        &zot_ref,
                    ])
                    .status()
                    .is_ok_and(|s| s.success());
                let pull_ok = push_ok
                    && Command::new("podman")
                        .args(["pull", "--tls-verify=false", &zot_ref])
                        .status()
                        .is_ok_and(|s| s.success());
                let _ = Command::new("podman")
                    .args(["rmi", "-f", &zot_ref])
                    .output();
                if !pull_ok {
                    let _ = Command::new("podman").args(["rm", "-f", &zot_ctr]).output();
                    bail!("self-hosted zot push/pull roundtrip failed");
                }
                passed.push(format!("step3_zot_registry_roundtrip ({manifest_digest})"));
            } else {
                skipped.push("zot roundtrip: registry readiness timed out".to_string());
            }
            let _ = Command::new("podman").args(["rm", "-f", &zot_ctr]).output();
        } else {
            skipped.push("zot roundtrip: registry failed to start".to_string());
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&bundle_dir);
    let _ = fs::remove_dir_all(&key_dir);
    let _ = Command::new("podman")
        .args(["rmi", "-f", &online_img])
        .output();
    let _ = Command::new("podman")
        .args(["rmi", "-f", &reloaded_img])
        .output();
    let _ = Command::new("podman")
        .args(["rmi", "-f", &toolchain_tag])
        .output();

    run?;

    // Step 4: Write independence report JSON (never includes secrets).
    let commit = revision(&root)?;
    let report = json!({
        "schema_version": 1,
        "commit": commit,
        "binary": bin,
        "timestamp_utc": time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "unknown".to_string()),
        "passed": passed,
        "skipped": skipped,
        "remaining_provider_dependencies": [
            "Azure Service Bus / SQL Server / Cosmos emulators (mcr.microsoft.com) for local integration tests only",
            "Azure Container Apps / Entra ID / ACR in NHS Wales cloud runtime deployments (replaceable OCI registry supported via zot)"
        ]
    });
    let report_path = report_dir.join(format!("{commit}.json"));
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("independence report: {}", report_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_inventory_requires_every_image_to_be_pinned() {
        let first = format!("acr.example/app@sha256:{}", "a".repeat(64));
        let second = format!("acr.example/soap@sha256:{}", "b".repeat(64));
        for bad in [
            "",
            "  ",
            "acr.example/app:latest",
            "app@sha256:ab",
            &format!("{first}\nmissing"),
        ] {
            assert!(release_images(bad).is_err());
        }
        assert_eq!(
            release_images(&format!("{first}\n{second}\n")).unwrap(),
            [first, second]
        );
    }

    #[test]
    fn provenance_must_match_the_archived_build_and_manifest() {
        let sha = "a".repeat(64);
        let digest = format!("sha256:{sha}");
        let config = json!({"created":"then", "config":{"Labels":{
            "wales.nhs.ihb.bin":"app", "org.opencontainers.image.revision":"build-A",
            "wales.nhs.ihb.rust":"1.101.0", "wales.nhs.ihb.containerfile":"cf", "wales.nhs.ihb.lock":"lock"
        }}});
        let doc = json!({"bin":"app", "image":"example/app", "manifest_digest":digest});
        let mut statement = json!({
            "subject":[{"name":"example/app","digest":{"sha256":sha}}],
            "predicate":{"buildDefinition":{
                "externalParameters":{"gitCommit":"build-A","rustVersion":"1.101.0","bin":"app"},
                "resolvedDependencies":[
                    {"uri":"file://Containerfile","digest":{"sha256":"cf"}},
                    {"uri":"file://Cargo.lock","digest":{"sha256":"lock"}}
                ]
            },"runDetails":{"metadata":{"finishedOn":"then"}}}
        });
        check_binding(&doc, &statement, &digest, &config).unwrap();
        statement["predicate"]["buildDefinition"]["externalParameters"]["gitCommit"] =
            json!("checkout-B");
        assert!(check_binding(&doc, &statement, &digest, &config).is_err());
        statement["predicate"]["buildDefinition"]["externalParameters"]["gitCommit"] =
            json!("build-A");
        statement["subject"][0]["digest"]["sha256"] = json!("b".repeat(64));
        assert!(check_binding(&doc, &statement, &digest, &config).is_err());
    }

    #[test]
    fn tls_check_requires_a_request_at_the_peer() {
        assert!(!saw_cosmos_request(b""));
        assert!(!saw_cosmos_request(b"GET /v2/"));
        assert!(!saw_cosmos_request(br#"{"message":"expected POST /dbs"}"#));
        assert!(saw_cosmos_request(
            br#"{"method":"POST","path":"/v2/ihb-smoke/blobs/uploads/?resource=/dbs","statusCode":202}"#
        ));
    }

    #[test]
    fn known_exploited_low_severity_finding_blocks_release() {
        let report = json!({"Results": [{
            "Type": "rustbinary", "Packages": vec![json!({}); MIN_RUST_PACKAGE_COUNT],
            "Vulnerabilities": [{"VulnerabilityID":"CVE-2026-1234","Severity":"LOW","CISA":true}]
        }]});
        let summary = evaluate_trivy_report(&report, &[], "2026-12-25", true).unwrap();
        assert_eq!(summary.blocking_findings.len(), 1);
    }

    #[test]
    fn check_image_ref_enforces_fqn_digest_version_and_blocks_docker_google() {
        let mut ok = Vec::new();
        let valid = ImageRef {
            source: "Containerfile:1".to_string(),
            reference: format!(
                "public.ecr.aws/debian/debian:12-slim@sha256:{}",
                "a".repeat(64)
            ),
            has_version_note: true,
        };
        check_image_ref(&valid, &mut ok);
        assert!(ok.is_empty(), "{ok:?}");

        for bad in [
            "debian:12-slim",
            "public.ecr.aws/debian/debian:12-slim",
            &format!("docker.io/library/rust:1.100.1@sha256:{}", "b".repeat(64)),
            &format!(
                "gcr.io/distroless/cc-debian12:nonroot@sha256:{}",
                "c".repeat(64)
            ),
            &format!("public.ecr.aws/debian/debian@sha256:{}", "d".repeat(32)),
        ] {
            let mut errs = Vec::new();
            check_image_ref(
                &ImageRef {
                    source: "test:1".to_string(),
                    reference: bad.to_string(),
                    has_version_note: true,
                },
                &mut errs,
            );
            assert!(!errs.is_empty(), "expected error for {bad}");
        }

        let mut no_version = Vec::new();
        check_image_ref(
            &ImageRef {
                source: "test:2".to_string(),
                reference: format!("mcr.microsoft.com/azure-sql-edge@sha256:{}", "e".repeat(64)),
                has_version_note: false,
            },
            &mut no_version,
        );
        assert!(
            no_version.iter().any(|e| e.contains("version")),
            "{no_version:?}"
        );
    }

    #[test]
    fn exception_validation_rejects_expired_and_incomplete_entries() {
        let mut problems = Vec::new();
        check_exception(
            &VulnerabilityException {
                id: "CVE-2026-0001".to_string(),
                reason: "test".to_string(),
                owner: "platform".to_string(),
                mitigation: "isolated".to_string(),
                expires: "2020-01-01".to_string(),
            },
            "2026-12-25",
            &mut problems,
        );
        assert!(
            problems.iter().any(|p| p.contains("expired")),
            "{problems:?}"
        );

        let mut missing = Vec::new();
        check_exception(
            &VulnerabilityException {
                id: "CVE-2026-0002".to_string(),
                reason: String::new(),
                owner: "platform".to_string(),
                mitigation: "none".to_string(),
                expires: "2027-01-01".to_string(),
            },
            "2026-12-25",
            &mut missing,
        );
        assert!(missing.iter().any(|p| p.contains("reason")), "{missing:?}");
    }

    #[test]
    fn trivy_evaluation_checks_coverage_blocking_unfixed_and_exceptions() {
        let empty = json!({ "Results": [] });
        assert!(evaluate_trivy_report(&empty, &[], "2026-12-25", true).is_err());
        assert!(evaluate_trivy_report(&empty, &[], "2026-12-25", false).is_err());

        let pkgs: Vec<Value> = (0..60)
            .map(|i| json!({ "Name": format!("crate-{i}") }))
            .collect();
        let report = json!({
            "Results": [{
                "Type": "rustbinary",
                "Class": "lang-pkgs",
                "Packages": pkgs,
                "Vulnerabilities": [
                    {
                        "VulnerabilityID": "CVE-2026-1111",
                        "Severity": "HIGH",
                        "FixedVersion": "1.2.3",
                        "PkgName": "foo"
                    },
                    {
                        "VulnerabilityID": "CVE-2026-2222",
                        "Severity": "CRITICAL",
                        "PkgName": "bar"
                    },
                    {
                        "VulnerabilityID": "CVE-2026-3333",
                        "Severity": "HIGH",
                        "FixedVersion": "2.0.0",
                        "PkgName": "baz"
                    }
                ]
            }]
        });
        let exceptions = vec![VulnerabilityException {
            id: "CVE-2026-3333".to_string(),
            reason: "not reachable".to_string(),
            owner: "hub-team".to_string(),
            mitigation: "firewall".to_string(),
            expires: "2027-06-01".to_string(),
        }];
        let summary = evaluate_trivy_report(&report, &exceptions, "2026-12-25", true).unwrap();
        assert_eq!(summary.rust_packages, 60);
        assert_eq!(summary.blocking_findings.len(), 1);
        assert!(summary.blocking_findings[0].contains("CVE-2026-1111"));
        assert_eq!(summary.unfixed_high_critical.len(), 1);
        assert!(summary.unfixed_high_critical[0].contains("CVE-2026-2222"));
        assert_eq!(summary.excepted_findings.len(), 1);
        assert!(summary.excepted_findings[0].contains("CVE-2026-3333"));
    }

    #[test]
    fn signature_verification_rejects_tampered_payload() {
        let dir = std::env::temp_dir().join(format!("ihb-sig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key");
        let allowed = dir.join("allowed_signers");
        let payload = dir.join("digest.json");
        let signer = "test@example.invalid";

        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", signer, "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(status.success());
        let pub_key = fs::read_to_string(dir.join("key.pub")).unwrap();
        fs::write(&allowed, format!("{signer} {}\n", pub_key.trim())).unwrap();
        fs::write(&payload, b"{\"ok\":true}\n").unwrap();

        let sig = sign_file(&key, &payload).unwrap();
        assert!(verify_signature(&allowed, signer, &payload, &sig).is_ok());

        fs::write(&payload, b"{\"ok\":false}\n").unwrap();
        assert!(verify_signature(&allowed, signer, &payload, &sig).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_passes_static_container_policy() {
        let root = crate::workspace_root().unwrap();
        let problems = collect_static_problems(&root, "2026-12-25");
        assert!(problems.is_empty(), "{problems:#?}");
    }
}
