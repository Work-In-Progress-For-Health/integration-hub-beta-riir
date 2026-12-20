//! Change classification and reverse-dependency test impact (`spec/tests/optimizations/index.md`).
//!
//! Resolves the workspace's 40-crate dependency graph offline via
//! `cargo metadata --no-deps --format-version 1` so `--tier smoke --changed`
//! can run only the affected crates and their transitive dependents, or skip
//! Cargo completely when only documentation files changed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

/// One workspace package and its direct intra-workspace dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkspacePackage {
    /// Cargo package name.
    pub(super) name: String,
    /// Repository-relative directory (`crates/<name>` or `<name>`), `/` separated.
    pub(super) rel_dir: String,
    /// Direct workspace dependency names (normal, dev, or build).
    pub(super) deps: Vec<String>,
}

/// Offline workspace crate graph used to expand modified crates to dependents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkspaceGraph {
    /// All packages that belong to the workspace.
    packages: Vec<WorkspacePackage>,
    /// Package name -> sorted reverse-dependent package names (direct dependents).
    reverse_deps: BTreeMap<String, Vec<String>>,
}

/// Cargo scope selected for `--tier smoke --changed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Scope {
    /// No Rust crate or workspace configuration changed.
    None,
    /// Specific changed packages and all workspace crates depending on them.
    Packages(Vec<String>),
    /// Workspace-wide check required (root manifest/lockfile/toolchain/`xtask`/unknown file).
    Workspace,
}

/// Result of classifying a list of modified paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Impact {
    /// Cargo build/clippy/test scope.
    pub(super) rust_scope: Scope,
    /// Whether `cargo xtask verify-dictionaries` should run.
    pub(super) verify_dictionaries: bool,
    /// Whether `cargo xtask verify-pipelines` should run.
    pub(super) verify_pipelines: bool,
    /// Non-empty changed paths inspected.
    pub(super) changed_files: Vec<String>,
}

impl WorkspaceGraph {
    /// Build a graph from explicit package definitions (used by production loader and unit tests).
    #[must_use]
    pub(super) fn from_packages(packages: Vec<WorkspacePackage>) -> Self {
        let mut names = BTreeSet::new();
        for pkg in &packages {
            names.insert(pkg.name.clone());
        }
        let mut reverse: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for pkg in &packages {
            reverse.entry(pkg.name.clone()).or_default();
            for dep in &pkg.deps {
                if names.contains(dep) {
                    reverse
                        .entry(dep.clone())
                        .or_default()
                        .insert(pkg.name.clone());
                }
            }
        }
        let reverse_deps = reverse
            .into_iter()
            .map(|(k, set)| (k, set.into_iter().collect()))
            .collect();
        Self {
            packages,
            reverse_deps,
        }
    }

    /// Load the workspace graph offline from `cargo metadata --no-deps --format-version 1`.
    pub(super) fn from_workspace(root: &Path) -> Result<Self> {
        let mut cmd = Command::new("cargo");
        cmd.args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(root);
        super::apply_clean_room(&mut cmd);
        let output = cmd.output().context("running cargo metadata --no-deps")?;
        if !output.status.success() {
            bail!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let doc: Value =
            serde_json::from_slice(&output.stdout).context("parsing cargo metadata JSON")?;
        Self::from_metadata_json(root, &doc)
    }

    /// Parse `cargo metadata --no-deps` JSON into a [`WorkspaceGraph`].
    fn from_metadata_json(root: &Path, doc: &Value) -> Result<Self> {
        let root_canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let member_ids: BTreeSet<&str> = doc
            .get("workspace_members")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("cargo metadata missing workspace_members"))?
            .iter()
            .filter_map(Value::as_str)
            .collect();

        let packages_json = doc
            .get("packages")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("cargo metadata missing packages"))?;

        let mut workspace_names = BTreeSet::new();
        for pkg in packages_json {
            let Some(id) = pkg.get("id").and_then(Value::as_str) else {
                continue;
            };
            if member_ids.contains(id)
                && let Some(name) = pkg.get("name").and_then(Value::as_str)
            {
                workspace_names.insert(name.to_string());
            }
        }

        let mut packages = Vec::new();
        for pkg in packages_json {
            let Some(id) = pkg.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !member_ids.contains(id) {
                continue;
            }
            let name = pkg
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("workspace package missing name"))?
                .to_string();
            let manifest_raw = pkg
                .get("manifest_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("workspace package {name} missing manifest_path"))?;
            let manifest_dir = Path::new(manifest_raw)
                .parent()
                .ok_or_else(|| anyhow!("manifest_path {manifest_raw} has no parent"))?;
            let rel_dir = relative_dir(root, &root_canonical, manifest_dir)?;
            let deps = pkg
                .get("dependencies")
                .and_then(Value::as_array)
                .map_or_default(|arr| {
                    arr.iter()
                        .filter_map(|d| d.get("name").and_then(Value::as_str))
                        .filter(|dep| workspace_names.contains(*dep))
                        .map(str::to_string)
                        .collect()
                });
            packages.push(WorkspacePackage {
                name,
                rel_dir,
                deps,
            });
        }
        Ok(Self::from_packages(packages))
    }

    /// Find the workspace package owning a repository-relative path, preferring the longest directory match.
    #[must_use]
    fn owner_of(&self, rel_path: &str) -> Option<&WorkspacePackage> {
        self.packages
            .iter()
            .filter(|pkg| {
                !pkg.rel_dir.is_empty()
                    && (rel_path == pkg.rel_dir
                        || rel_path
                            .strip_prefix(pkg.rel_dir.as_str())
                            .is_some_and(|rest| rest.starts_with('/')))
            })
            .max_by_key(|pkg| pkg.rel_dir.len())
    }

    /// Expand a seed set of package names to include all direct and transitive workspace dependents.
    #[must_use]
    fn expand_dependents(&self, seeds: &BTreeSet<String>) -> Vec<String> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for seed in seeds {
            if visited.insert(seed.clone()) {
                queue.push_back(seed.clone());
            }
        }
        while let Some(pkg) = queue.pop_front() {
            if let Some(dependents) = self.reverse_deps.get(&pkg) {
                for dep in dependents {
                    if visited.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
        visited.into_iter().collect()
    }
}

/// Compute normalized `/` repository-relative directory path for a package directory.
fn relative_dir(root: &Path, root_canonical: &Path, manifest_dir: &Path) -> Result<String> {
    let rel = manifest_dir
        .strip_prefix(root)
        .or_else(|_| manifest_dir.strip_prefix(root_canonical))
        .with_context(|| {
            format!(
                "package dir {} is outside workspace root {}",
                manifest_dir.display(),
                root.display()
            )
        })?;
    Ok(rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/"))
}

/// Collect repository-relative paths changed relative to `base`, or auto-detected if `base` is `None`.
pub(super) fn collect_changed_paths(root: &Path, base: Option<&str>) -> Result<Vec<String>> {
    let mut set = BTreeSet::new();
    if let Some(ref_name) = base {
        add_git_lines(root, &["diff", "--name-only", ref_name], &mut set)?;
        add_git_lines(
            root,
            &["ls-files", "--others", "--exclude-standard"],
            &mut set,
        )?;
        return Ok(set.into_iter().collect());
    }

    // Without an explicit base: prefer dirty working-tree + untracked files when present.
    add_git_lines(root, &["diff", "--name-only", "HEAD"], &mut set)?;
    add_git_lines(
        root,
        &["ls-files", "--others", "--exclude-standard"],
        &mut set,
    )?;
    if !set.is_empty() {
        return Ok(set.into_iter().collect());
    }

    // Clean tree: inspect the active branch commits against merge-base or `HEAD~1`.
    if let Some(mb) = super::changed_since_merge_base()
        && !mb.is_empty()
    {
        return Ok(mb);
    }
    if git_succeeds(root, &["rev-parse", "--verify", "--quiet", "HEAD~1"]) {
        add_git_lines(root, &["diff", "--name-only", "HEAD~1..HEAD"], &mut set)?;
    }
    Ok(set.into_iter().collect())
}

/// Append trimmed non-empty lines from a `git` command into `set`.
fn add_git_lines(root: &Path, args: &[&str], set: &mut BTreeSet<String>) -> Result<()> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    Ok(())
}

/// Return `true` if a `git` command exits cleanly.
fn git_succeeds(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Classify changed repository paths into Cargo scope and conditional verifiers.
#[must_use]
pub(super) fn classify_paths(changed: &[String], graph: &WorkspaceGraph) -> Impact {
    let mut normalized_paths = Vec::new();
    let mut direct_pkgs = BTreeSet::new();
    let mut force_workspace = false;
    let mut verify_dictionaries = false;
    let mut verify_pipelines = false;

    for raw in changed {
        let path = normalize_path(raw);
        if path.is_empty() {
            continue;
        }
        normalized_paths.push(path.clone());

        if let Some(pkg) = graph.owner_of(&path) {
            if pkg.name == "xtask" {
                force_workspace = true;
                verify_dictionaries = true;
                verify_pipelines = true;
            } else {
                direct_pkgs.insert(pkg.name.clone());
                if pkg.name == "ihb-validation" {
                    verify_dictionaries = true;
                }
                if path.ends_with("/Cargo.toml") || path.ends_with("/src/main.rs") {
                    verify_pipelines = true;
                }
            }
            continue;
        }

        if is_workspace_trigger(&path) {
            force_workspace = true;
            verify_dictionaries = true;
            verify_pipelines = true;
            continue;
        }

        if path == ".github/workflows/gate.yml" || path.starts_with(".githooks/") {
            direct_pkgs.insert("xtask".to_string());
            continue;
        }

        if path.starts_with("pipeline-ado/") {
            verify_pipelines = true;
            continue;
        }

        if path == "local/ServiceBusEmulatorConfig.json" {
            direct_pkgs.insert("buswatch".to_string());
            continue;
        }
        if path.starts_with("local/sql/") {
            for p in ["db-sender", "message-replay-job", "ihb-sql"] {
                direct_pkgs.insert(p.to_string());
            }
            continue;
        }
        if path.starts_with("local/sample_messages/") {
            direct_pkgs.insert("rest-server".to_string());
            continue;
        }

        if is_doc_or_non_cargo_path(&path) {
            continue;
        }

        // Conservative fallback for any unrecognised file outside crates/ and docs/.
        force_workspace = true;
        verify_dictionaries = true;
        verify_pipelines = true;
    }

    let rust_scope = if force_workspace {
        Scope::Workspace
    } else if direct_pkgs.is_empty() {
        Scope::None
    } else {
        Scope::Packages(graph.expand_dependents(&direct_pkgs))
    };

    Impact {
        rust_scope,
        verify_dictionaries,
        verify_pipelines,
        changed_files: normalized_paths,
    }
}

/// Normalize leading `./` and backslashes on a repository-relative path.
fn normalize_path(raw: &str) -> String {
    let slash = raw.trim().replace('\\', "/");
    slash.strip_prefix("./").unwrap_or(&slash).to_string()
}

/// Root configuration / toolchain files whose edits require workspace-wide smoke checks.
fn is_workspace_trigger(path: &str) -> bool {
    matches!(
        path,
        "Cargo.toml"
            | "Cargo.lock"
            | "clippy.toml"
            | "rustfmt.toml"
            | "rust-toolchain.toml"
            | "deny.toml"
            | ".config/nextest.toml"
    ) || path.starts_with(".cargo/")
}

/// Documentation, agent guide, skill, metadata, and ancillary non-Cargo paths.
fn is_doc_or_non_cargo_path(path: &str) -> bool {
    matches!(
        path,
        "AGENTS.md"
            | "CLAUDE.md"
            | "Makefile"
            | "README.md"
            | "index.md"
            | "llms.txt"
            | "llms.json"
            | "plan.md"
            | "tasks.md"
            | ".gitignore"
            | ".containerignore"
    ) || Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        || path.starts_with("spec/")
        || path.starts_with("docs/")
        || path.starts_with("agents/")
        || path.starts_with("skills/")
        || path.starts_with("bin/")
        || path.starts_with("docker/")
        || path.starts_with("fuzz/")
        || path.starts_with("local/")
        || path.starts_with(".claude/")
        || path.starts_with(".github/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_graph() -> WorkspaceGraph {
        WorkspaceGraph::from_packages(vec![
            WorkspacePackage {
                name: "xtask".to_string(),
                rel_dir: "xtask".to_string(),
                deps: vec![],
            },
            WorkspacePackage {
                name: "ihb-config".to_string(),
                rel_dir: "crates/ihb-config".to_string(),
                deps: vec![],
            },
            WorkspacePackage {
                name: "ihb-validation".to_string(),
                rel_dir: "crates/ihb-validation".to_string(),
                deps: vec!["ihb-config".to_string()],
            },
            WorkspacePackage {
                name: "hl7-server".to_string(),
                rel_dir: "crates/hl7-server".to_string(),
                deps: vec!["ihb-config".to_string(), "ihb-validation".to_string()],
            },
            WorkspacePackage {
                name: "buswatch".to_string(),
                rel_dir: "crates/buswatch".to_string(),
                deps: vec!["ihb-config".to_string()],
            },
        ])
    }

    #[test]
    fn docs_only_changes_skip_cargo_completely() {
        let graph = sample_graph();
        let impact = classify_paths(
            &[
                "spec/21-local-ci.md".to_string(),
                "spec/tests/optimizations/index.md".to_string(),
                "AGENTS.md".to_string(),
                "llms.txt".to_string(),
                "llms.json".to_string(),
                "tasks.md".to_string(),
                "Makefile".to_string(),
            ],
            &graph,
        );
        assert_eq!(impact.rust_scope, Scope::None);
        assert!(!impact.verify_dictionaries);
        assert!(!impact.verify_pipelines);
    }

    #[test]
    fn leaf_crate_selects_only_itself() {
        let graph = sample_graph();
        let impact = classify_paths(&["crates/buswatch/src/render.rs".to_string()], &graph);
        assert_eq!(impact.rust_scope, Scope::Packages(vec!["buswatch".into()]));
        assert!(!impact.verify_dictionaries);
        assert!(!impact.verify_pipelines);
    }

    #[test]
    fn core_crate_expands_to_transitive_reverse_dependents() {
        let graph = sample_graph();
        let impact = classify_paths(&["crates/ihb-config/src/lib.rs".to_string()], &graph);
        assert_eq!(
            impact.rust_scope,
            Scope::Packages(vec![
                "buswatch".into(),
                "hl7-server".into(),
                "ihb-config".into(),
                "ihb-validation".into(),
            ])
        );
    }

    #[test]
    fn validation_crate_also_enables_dictionary_verification() {
        let graph = sample_graph();
        let impact = classify_paths(&["crates/ihb-validation/src/xsd.rs".to_string()], &graph);
        assert_eq!(
            impact.rust_scope,
            Scope::Packages(vec!["hl7-server".into(), "ihb-validation".into()])
        );
        assert!(impact.verify_dictionaries);
        assert!(!impact.verify_pipelines);
    }

    #[test]
    fn root_toolchain_or_xtask_forces_workspace_scope() {
        let graph = sample_graph();
        for trigger in [
            "Cargo.toml",
            "Cargo.lock",
            ".config/nextest.toml",
            "xtask/src/gate.rs",
        ] {
            let impact = classify_paths(&[trigger.to_string()], &graph);
            assert_eq!(impact.rust_scope, Scope::Workspace, "{trigger}");
            assert!(impact.verify_dictionaries, "{trigger}");
            assert!(impact.verify_pipelines, "{trigger}");
        }
    }

    #[test]
    fn workflow_or_hooks_change_selects_xtask_verification() {
        let graph = sample_graph();
        let impact = classify_paths(&[".github/workflows/gate.yml".to_string()], &graph);
        assert_eq!(impact.rust_scope, Scope::Packages(vec!["xtask".into()]));
    }
}
