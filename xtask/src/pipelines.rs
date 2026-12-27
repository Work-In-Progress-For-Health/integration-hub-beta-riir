//! `cargo xtask verify-pipelines`: the ADO build definitions against the
//! workspace, and against what the Python's release expects of them.
//!
//! Implements `spec/18-deployment.md` §6.6. Everything checked here is silent
//! when it is wrong: an image nobody pushes, a build that never triggers, a
//! cleanup that removes the image production runs.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, anyhow};

/// Binaries that are tooling, not services: `xtask` is this program, and
/// `health-probe` ships *inside* every image rather than as one of its own
/// (`spec/18-deployment.md` §2.1). The rest are developer tools that are never
/// deployed (`spec/ultra7-test-message-sender.md` §1.1, `spec/promslens.md`
/// §1.1, `spec/integration-hub-tester-component-preview.md`).
const NOT_SERVICES: &[&str] = &[
    "xtask",
    "health-probe",
    "ultra7",
    "promslens",
    "integration-hub-tester",
];

/// Every image the Python's `release-apps.yml` deploys, and the ADO pipeline it
/// takes the tag from (`spec/18-deployment.md` §6.4), as of upstream `#536`.
///
/// Copied, because that repository is not here to read. An image missing from
/// this list is not checked; one that is wrong in a definition would leave the
/// release deploying the Python's last image, and saying it succeeded.
const RELEASED: &[(&str, &str)] = &[
    ("chemo-hl7transformer", "HL7 Chemo Transformer - Build"),
    (
        "core-reference-hl7transformer",
        "HL7 Core Reference Transformer - Build",
    ),
    ("dashboard", "Dashboard - Build"),
    ("dbsender", "Database Sender - Build"),
    ("dbsendertrrr", "Database Sender TRRR - Build"),
    ("hl7mockreceiver", "HL7 Mock Receiver - Build"),
    ("hl7sender", "HL7 Sender - Build"),
    ("hl7server", "HL7 Server - Build"),
    ("hl7subsndr", "HL7 Subscription Sender - Build"),
    ("hl7topicmockreceiver", "HL7 Topic Mock Receiver - Build"),
    ("httpmockreceiver", "HTTP Mock Receiver - Build"),
    ("limstrrrmapper", "LIMS TRRR Mapper - Build"),
    ("lookup-service", "Lookup Service - Build"),
    ("phw-hl7transformer", "HL7 Phw Transformer - Build"),
    ("pims-hl7transformer", "HL7 Pims Transformer - Build"),
    ("proms-fhirtransformer", "PROMS FHIR Transformer - Build"),
    ("restsender", "REST Sender - Build"),
    ("restserver", "REST Server - Build"),
    ("soapsender", "SOAP Sender - Build"),
    ("wds-hl7transformer", "HL7 WDS Transformer - Build"),
    // Not here, and staying in the Python's repository: `dbmockreceiver` (a
    // SQL Server image with scripts) and `networktestapp` (a shell with
    // network tools). Neither is a program of the Hub's.
];

/// One `docker-build-push-template.yml` use.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Build {
    /// `appName`, the ACR repository.
    image: String,
    /// The `BIN` in `buildArgs`.
    binary: String,
}

/// One `*rust-build.yml`.
#[derive(Debug)]
struct Definition {
    /// The file's name.
    file: String,
    /// The whole of it.
    text: String,
}

/// Every image a definition builds, in order.
fn builds(text: &str) -> Vec<Build> {
    let mut found = Vec::new();
    let mut image = None;
    for line in text.lines().map(str::trim) {
        if let Some(name) = quoted(line, "appName: '") {
            image = Some(name);
        } else if let Some(binary) = quoted(line, "buildArgs: 'BIN=")
            && let Some(image) = image.take()
        {
            found.push(Build {
                image: image.to_owned(),
                binary: binary.to_owned(),
            });
        }
    }
    found
}

/// The value in `<key>value'`.
fn quoted<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?.strip_suffix('\'')
}

/// The deployable binaries of the workspace.
fn service_binaries(root: &Path) -> Vec<String> {
    let mut binaries = Vec::new();
    for member in crate::MEMBERS {
        let manifest = root.join("crates").join(member).join("Cargo.toml");
        let manifest = if manifest.exists() {
            manifest
        } else {
            root.join(member).join("Cargo.toml")
        };
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        // An explicit `[[bin]]` table, or the implicit `src/main.rs`.
        let mut in_bin = false;
        let mut found_explicit = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                in_bin = line == "[[bin]]";
                continue;
            }
            if in_bin
                && let Some(rest) = line.strip_prefix("name")
                && let Some(name) = rest.trim_start().strip_prefix('=')
            {
                binaries.push(name.trim().trim_matches('"').to_owned());
                found_explicit = true;
            }
        }
        if !found_explicit && manifest.with_file_name("src").join("main.rs").exists() {
            binaries.push((*member).to_owned());
        }
    }
    binaries.retain(|binary| !NOT_SERVICES.contains(&binary.as_str()));
    binaries.sort();
    binaries.dedup();
    binaries
}

/// The per-service definitions, by name.
fn definitions(directory: &Path) -> Result<Vec<Definition>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory)
        .with_context(|| format!("reading {}", directory.display()))?
        .filter_map(std::result::Result::ok)
    {
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.ends_with("rust-build.yml") {
            let text =
                std::fs::read_to_string(entry.path()).with_context(|| format!("reading {file}"))?;
            found.push(Definition { file, text });
        }
    }
    found.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(found)
}

/// Everything wrong with the definitions, one line each.
fn problems(binaries: &[String], definitions: &[Definition], build_all: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let mut declared = Vec::new();

    for Definition { file, text } in definitions {
        let builds = builds(text);
        if builds.len() != 1 {
            problems.push(format!(
                "{file}: wants one `appName` with a `buildArgs: 'BIN=…'`, and has {}",
                builds.len()
            ));
        }
        for build in builds {
            if !binaries.contains(&build.binary) {
                problems.push(format!(
                    "{file}: BIN={} is not a binary in this workspace",
                    build.binary
                ));
            }
            // §6.4: the release finds the build by the pipeline's name, and
            // the header is what tells the operator which one to repoint.
            if let Some((_, pipeline)) = RELEASED.iter().find(|(image, _)| *image == build.image)
                && !text.lines().any(|line| {
                    line.strip_prefix('#')
                        .is_some_and(|name| name.trim() == *pipeline)
                })
            {
                problems.push(format!("{file}: its header does not name `{pipeline}`"));
            }
            declared.push(build);
        }
        // §6.1.1: one `*` stops at a directory, so `crates/*` never matches
        // a source file and the build would never trigger.
        for line in text.lines().map(str::trim) {
            if line.starts_with("- ") && line.ends_with("/*") {
                problems.push(format!(
                    "{file}: `{line}` matches no nested file; use `/**`"
                ));
            }
        }
    }

    for binary in binaries {
        if !declared.iter().any(|build| build.binary == *binary) {
            problems.push(format!(
                "no build definition in pipeline-ado/ produces `{binary}`. \
                 Add one, or add the binary to NOT_SERVICES if it does not ship."
            ));
        }
    }
    for (image, pipeline) in RELEASED {
        if !declared.iter().any(|build| build.image == *image) {
            problems.push(format!(
                "the release deploys `{image}` from `{pipeline}`, and nothing here pushes it"
            ));
        }
    }

    let mut all = builds(build_all);
    all.sort();
    declared.sort();
    for build in declared.iter().filter(|build| !all.contains(build)) {
        problems.push(format!(
            "build-apps.yml does not build `{}` from `{}`",
            build.image, build.binary
        ));
    }
    for build in all.iter().filter(|build| !declared.contains(build)) {
        problems.push(format!(
            "build-apps.yml builds `{}` from `{}`, and no definition does",
            build.image, build.binary
        ));
    }
    problems
}

/// Check that the ADO build definitions, the workspace and the release agree.
///
/// # Errors
///
/// When they do not, after printing each problem; or when one cannot be read.
// See `gate::run` on `redundant_pub_crate` versus `unreachable_pub`.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn verify() -> Result<()> {
    let root = crate::workspace_root()?;
    let directory = root.join("pipeline-ado");
    let binaries = service_binaries(&root);
    let definitions = definitions(&directory)?;
    let build_all = std::fs::read_to_string(directory.join("build-apps.yml"))
        .context("reading build-apps.yml")?;

    let problems = problems(&binaries, &definitions, &build_all);
    if problems.is_empty() {
        println!(
            "pipeline-ado: {} definitions, {} service binaries, {} released images, in agreement",
            definitions.len(),
            binaries.len(),
            RELEASED.len()
        );
        return Ok(());
    }
    let mut listed = String::new();
    for problem in &problems {
        let _ = write!(listed, "\n  {problem}");
    }
    Err(anyhow!(
        "the pipelines disagree with the workspace (spec/18 §6.6):{listed}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(image: &str, binary: &str, header: &str) -> Definition {
        Definition {
            file: format!("{image}rust-build.yml"),
            text: format!(
                "#     {header}\n  - crates/**\n  appName: '{image}'\n  buildArgs: 'BIN={binary}'\n"
            ),
        }
    }

    /// A workspace of one binary per released image, all in order.
    fn agreeing() -> (Vec<String>, Vec<Definition>, String) {
        let binaries = RELEASED.iter().map(|(image, _)| format!("{image}-bin"));
        let definitions: Vec<_> = RELEASED
            .iter()
            .map(|(image, pipeline)| definition(image, &format!("{image}-bin"), pipeline))
            .collect();
        let build_all = definitions.iter().map(|d| d.text.as_str()).collect();
        (binaries.collect(), definitions, build_all)
    }

    #[test]
    fn definitions_that_agree_have_no_problems() {
        let (binaries, definitions, build_all) = agreeing();
        assert_eq!(
            problems(&binaries, &definitions, &build_all),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_released_image_under_another_name_is_a_problem() {
        // `spec/18-deployment.md` §6.4: how the PROMs transformer was.
        let (binaries, mut definitions, build_all) = agreeing();
        for definition in &mut definitions {
            definition.text = definition
                .text
                .replace("'proms-fhirtransformer'", "'xml-fhir-proms-transformer'");
        }
        let found = problems(&binaries, &definitions, &build_all).join("\n");
        assert!(found.contains("deploys `proms-fhirtransformer`"), "{found}");
        assert!(found.contains("build-apps.yml does not build"), "{found}");
    }

    #[test]
    fn a_trigger_that_matches_no_source_file_is_a_problem() {
        // `spec/18-deployment.md` §6.1.1.
        let (binaries, mut definitions, build_all) = agreeing();
        definitions[0].text = definitions[0].text.replace("crates/**", "crates/*");
        let found = problems(&binaries, &definitions, &build_all);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("crates/*"), "{found:?}");
    }

    #[test]
    fn a_binary_nobody_builds_and_a_wrong_header_are_problems() {
        let (mut binaries, mut definitions, build_all) = agreeing();
        binaries.push("forgotten".to_owned());
        definitions[0].text = definitions[0].text.replace(RELEASED[0].1, "Something else");
        let found = problems(&binaries, &definitions, &build_all).join("\n");
        assert!(found.contains("produces `forgotten`"), "{found}");
        assert!(found.contains("header does not name"), "{found}");
    }

    /// The template's cleanup script, with its parameters filled in.
    fn cleanup_script(retain: usize) -> String {
        let path = crate::workspace_root()
            .unwrap()
            .join("pipeline-ado/templates/docker-build-push-template.yml");
        let template = std::fs::read_to_string(path).unwrap();
        let mut script: String = template
            .split("displayName: 'Cleanup Old Images'")
            .nth(1)
            .and_then(|rest| rest.split("inlineScript: |").nth(1))
            .and_then(|rest| rest.split("- script: |").next())
            .unwrap()
            .to_owned();
        for name in ["protectedTags", "protectedTagPattern"] {
            let default = template
                .lines()
                .find_map(|line| quoted(line.trim(), &format!("{name}: '")))
                .unwrap();
            script = script.replace(&format!("${{{{ parameters.{name} }}}}"), default);
        }
        script
            .replace("${{ parameters.retainImageCount }}", &retain.to_string())
            .replace("${{ parameters.acrName }}", "acr")
            .replace("${{ parameters.appName }}", "app")
    }

    #[test]
    fn the_cleanup_never_removes_an_image_an_environment_runs() {
        // `spec/18-deployment.md` §6.8, against a stand-in for `az` that lists
        // tags newest first and says what it was asked to do.
        let directory = std::env::temp_dir().join(format!("ihb-cleanup-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let az = r#"
az() {
  case "$3" in
    show-tags)
      printf 'new\tsha256:n\n1.9\tsha256:i\nmpi-load\tsha256:l\nphw-dte\tsha256:e\n'
      printf 'mpi-prd\tsha256:p\n1.2\tsha256:p\n1.1\tsha256:o\nload-old\tsha256:x\n' ;;
    *) echo "az $*" ;;
  esac
}
"#;
        let script = directory.join("cleanup.sh");
        std::fs::write(&script, format!("{az}\n{}", cleanup_script(1))).unwrap();
        let output = std::process::Command::new("bash")
            .arg(&script)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        let output = String::from_utf8(output.stdout).unwrap();
        let removed: Vec<_> = output
            .lines()
            .filter(|line| line.starts_with("az "))
            .collect();
        // `new` is the one retained. `1.2` is what `mpi-prd` runs, so it stays,
        // and `untag` leaves the image itself: `delete` would take every other
        // tag on it too.
        assert_eq!(
            removed,
            [
                "az acr repository untag --name acr --image app:1.9",
                "az acr repository untag --name acr --image app:1.1",
                "az acr repository untag --name acr --image app:load-old",
            ],
            "{output}"
        );
    }

    /// Run the template's build step against a stand-in for `podman`, which
    /// says what it was asked to do.
    fn build_step(release_tag: &str) -> (bool, Vec<String>) {
        let path = crate::workspace_root()
            .unwrap()
            .join("pipeline-ado/templates/docker-build-push-template.yml");
        let template = std::fs::read_to_string(path).unwrap();
        let step = template
            .split("displayName: 'Build OCI Image'")
            .next()
            .and_then(|before| before.rsplit("- script: |").next())
            .unwrap()
            .replace("${{ parameters.releaseTag }}", release_tag)
            .replace("${{ parameters.dockerfilePath }}", "Containerfile")
            .replace("${{ parameters.buildArgs }}", "BIN=hl7-server")
            .replace("${{ parameters.buildContext }}", ".")
            .replace("$(REGISTRY)", "acr.azurecr.io")
            .replace("$(IMAGE_NAME)", "hl7server")
            .replace("$(Build.BuildId)", "77")
            .replace("$(SHORT_SHA)", "abcd1234")
            .replace("$(FULL_SEMANTIC_VERSION)", "v0.1.0.77")
            .replace("$(Build.SourceVersion)", "abcd1234ef")
            .replace("$(Build.Repository.Uri)", "https://example.org/a b");
        let script = format!("podman() {{ printf 'CALL'; printf '|%s' \"$@\"; echo; }}\n{step}");
        let output = std::process::Command::new("bash")
            .current_dir(crate::workspace_root().unwrap())
            .args(["-c", &script])
            .output()
            .unwrap();
        let calls = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("CALL|"))
            .map(ToOwned::to_owned)
            .collect();
        (output.status.success(), calls)
    }

    /// Run the template's push step against a stand-in for `podman`.
    fn push_step(release_tag: &str, refused: &str) -> (bool, Vec<String>) {
        let path = crate::workspace_root()
            .unwrap()
            .join("pipeline-ado/templates/docker-build-push-template.yml");
        let template = std::fs::read_to_string(path).unwrap();
        let step = template
            .split("displayName: 'Push Verified OCI Image'")
            .next()
            .and_then(|before| before.rsplit("- script: |").next())
            .unwrap()
            .replace("${{ parameters.releaseTag }}", release_tag)
            .replace("$(REGISTRY)", "acr.azurecr.io")
            .replace("$(IMAGE_NAME)", "hl7server")
            .replace("$(Build.BuildId)", "77")
            .replace("$(SHORT_SHA)", "abcd1234")
            .replace("$(FULL_SEMANTIC_VERSION)", "v0.1.0.77")
            .replace("$(Agent.TempDirectory)", "/agent/tmp");
        let script = format!(
            "podman() {{ printf 'CALL'; printf '|%s' \"$@\"; echo; \
             [ \"${{!#}}\" != 'acr.azurecr.io/hl7server:{refused}' ]; }}\n{step}"
        );
        let output = std::process::Command::new("bash")
            .args(["-c", &script])
            .output()
            .unwrap();
        let calls = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("CALL|"))
            .map(ToOwned::to_owned)
            .collect();
        (output.status.success(), calls)
    }

    #[test]
    fn an_image_is_built_once_and_pushed_under_each_tag() {
        // `spec/18-deployment.md` §6.9 and `spec/containerization-with-podman/index.md`.
        let (build_ok, build_calls) = build_step("prd");
        assert!(build_ok);
        assert_eq!(build_calls.len(), 1);
        let cmd = &build_calls[0];
        assert!(cmd.starts_with("build|--format|oci|"), "{cmd}");
        assert!(cmd.ends_with("|--file|Containerfile|--build-arg|BIN=hl7-server|."));
        assert!(cmd.contains("|org.opencontainers.image.source=https://example.org/a b|"));

        let (push_ok, push_calls) = push_step("prd", "none");
        assert!(push_ok);
        let tags = ["77-abcd1234", "v0.1.0.77", "prd", "latest"];
        let expected: Vec<_> = tags
            .iter()
            .map(|tag| {
                assert!(cmd.contains(&format!("|--tag|acr.azurecr.io/hl7server:{tag}|")));
                format!(
                    "push|--format|oci|--authfile|/agent/tmp/registry-auth.json|acr.azurecr.io/hl7server:{tag}"
                )
            })
            .collect();
        assert_eq!(push_calls, expected);

        assert_eq!(
            push_step("", "none").1.len(),
            3,
            "no release tag, no push of one"
        );
    }

    #[test]
    fn an_image_is_scanned_before_any_tag_is_pushed() {
        // `spec/containerization-with-podman/index.md` ("Verify and publish").
        let path = crate::workspace_root()
            .unwrap()
            .join("pipeline-ado/templates/docker-build-push-template.yml");
        let template = std::fs::read_to_string(path).unwrap();
        let scan_pos = template
            .find("displayName: 'Scan OCI Image and Emit SBOM + Provenance'")
            .expect("scan step exists");
        let push_pos = template
            .find("displayName: 'Push Verified OCI Image'")
            .expect("push step exists");
        assert!(scan_pos < push_pos, "scan must gate push");
        let step = template[..scan_pos].rsplit("- script: |").next().unwrap();
        assert!(step.contains("set -euo pipefail"));
        for required in [
            "container scan --image",
            "container package --image",
            "--signing-key",
            "container verify-release",
        ] {
            assert!(step.contains(required));
        }
        assert!(!template.contains("enableImageSigning"));
        assert!(!template.contains("enableVulnerabilityScanning"));
        let step = step
            .replace("${{ parameters.buildArgs }}", "BIN=hl7-server")
            .replace("$(REGISTRY)", "acr.example")
            .replace("$(IMAGE_NAME)", "hl7server")
            .replace("$(Build.BuildId)", "77")
            .replace("$(SHORT_SHA)", "abcd1234")
            .replace("$(Agent.TempDirectory)", "/agent/tmp");
        // Azure runs the next step only on success. A failing command must
        // reach the shell's exit status, even if a later command would pass.
        let script =
            format!("cargo() {{ echo \"$*\"; [[ \"${{3:-}}\" != \"$FAIL_AT\" ]]; }}\n{step}");
        for fail in ["missing", "scan", "package", "verify-release", "none"] {
            let mut shell = std::process::Command::new("bash");
            shell
                .args(["-c", &script])
                .env("FAIL_AT", fail)
                .env("RELEASE_SIGNER", "test")
                .env("ALLOWED_SIGNERS_FILE", "/dev/null");
            if fail == "missing" {
                shell.env_remove("SIGNING_KEY_FILE");
            } else {
                shell.env("SIGNING_KEY_FILE", "/dev/null");
            }
            let output = shell.output().unwrap();
            assert_eq!(output.status.success(), fail == "none", "{fail}");
            let commands = String::from_utf8(output.stdout).unwrap();
            if fail == "missing" {
                assert_eq!(commands, "");
                assert!(String::from_utf8_lossy(&output.stderr).contains("missing signing key"));
            } else {
                let last = if fail == "none" {
                    "verify-release"
                } else {
                    fail
                };
                assert!(
                    commands
                        .lines()
                        .last()
                        .unwrap()
                        .starts_with(&format!("xtask container {last} "))
                );
            }
        }
    }

    #[test]
    fn a_push_that_fails_moves_no_tag_after_it() {
        let (succeeded, calls) = push_step("prd", "v0.1.0.77");
        assert!(!succeeded, "the step fails, so no `imageTag` is published");
        assert!(
            !calls
                .iter()
                .any(|call| call.ends_with(":prd") && call.starts_with("push"))
        );
    }
}
