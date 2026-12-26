//! A profile starts everything its services call (`spec/18-deployment.md` §5.2.5).
//!
//! Needs no container: it reads `local/docker-compose.yml` and the env files.
//! `lims-to-mpi` once started a sender and not the receiver it delivers to, and
//! the container test did not notice, because it looked only at the topic.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use ihb_e2e::compose_file::{Service, profiles, services};

fn local(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../local")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Whether a setting's value names the service `name` as a host.
fn calls(value: &str, name: &str) -> bool {
    let host = value
        .split_once("://")
        .map_or(value, |(_, rest)| rest)
        .split([':', '/', ';'])
        .next()
        .unwrap_or_default();
    host == name
}

/// The settings of one env file, comments left out and quotes removed.
fn settings(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            (
                key.trim().to_string(),
                value.trim().trim_matches('"').to_string(),
            )
        })
        .collect()
}

/// Whether every profile that starts `caller` starts `target` as well.
fn is_started_with(target: &Service, caller: &Service) -> bool {
    target.profiles.is_empty()
        || (!caller.profiles.is_empty()
            && caller.profiles.iter().all(|p| target.profiles.contains(p)))
}

#[test]
fn a_profile_starts_every_service_its_services_call() {
    let all = services(&local("docker-compose.yml"));
    let mut checked = 0;
    let mut missing = Vec::new();
    for caller in &all {
        for file in &caller.env_files {
            // `.secrets` is each developer's own and names no service.
            if file == ".secrets" {
                continue;
            }
            for (key, value) in settings(&local(file)) {
                for target in all.iter().filter(|target| target.name != caller.name) {
                    if calls(&value, &target.name) {
                        checked += 1;
                        if !is_started_with(target, caller) {
                            missing.push(format!(
                                "{} calls {} ({key}) in {:?}, which start(s) it only in {:?}",
                                caller.name, target.name, caller.profiles, target.profiles
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(
        checked > 20,
        "only {checked} calls found: is the file read?"
    );
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// `spec/11-mock-receivers.md` §5.6: no flow delivers to the queue mock.
#[test]
fn only_its_own_profile_starts_the_queue_mock() {
    let all = services(&local("docker-compose.yml"));
    let mock = all
        .iter()
        .find(|service| service.name == "mpi-hl7-mock-receiver")
        .expect("the queue mock is there");
    assert_eq!(mock.profiles, ["queue-mock-receiver"]);
    assert!(profiles(&all).len() > 15);
}

/// `spec/21-local-ci.md` §6.3: `podman-compose` runs a check of one word through
/// a shell, which our images do not have, so each names its port as well.
#[test]
fn every_health_check_names_the_port_it_checks() {
    let mut checked = 0;
    for service in services(&local("docker-compose.yml")) {
        // An image that is not ours has its own.
        if !service.health_check.contains("health-probe") {
            continue;
        }
        checked += 1;
        let words: Vec<_> = service
            .health_check
            .trim_matches(['[', ']'])
            .split(", ")
            .map(|word| word.trim_matches('"'))
            .collect();
        let [_, program, port] = words[..] else {
            panic!("{}: {}", service.name, service.health_check);
        };
        assert_eq!(program, "/usr/local/bin/health-probe", "{}", service.name);
        // `9000` is `ihb_health::DEFAULT_PORT`, and the env files say no other.
        for file in &service.env_files {
            if file == ".secrets" {
                continue;
            }
            for (key, value) in settings(&local(file)) {
                assert!(
                    key != "HEALTH_CHECK_PORT" || value == port,
                    "{} listens on {value} and is checked on {port}",
                    service.name
                );
            }
        }
    }
    assert!(
        checked > 40,
        "only {checked} checks found: is the file read?"
    );
}

/// `spec/containerization-with-podman/index.md` ("Limit privileges"):
/// every Rust service runs non-root (5678:5678), read-only with tmpfs `/tmp`,
/// drops all capabilities, sets `no-new-privileges`, limits CPU/memory/PIDs,
/// and binds any published port to loopback.
#[test]
fn every_rust_service_enforces_least_privilege_defaults() {
    let mut checked = 0;
    for service in services(&local("docker-compose.yml")) {
        for port in &service.ports {
            assert!(
                port.starts_with("127.0.0.1:"),
                "{} publishes non-loopback port {port}",
                service.name
            );
        }
        if !service.image.starts_with("ihb-rs/") {
            continue;
        }
        checked += 1;
        assert_eq!(service.user, "5678:5678", "{}", service.name);
        assert!(service.read_only, "{} must set read_only", service.name);
        assert!(
            service.cap_drop.iter().any(|c| c == "ALL"),
            "{} must drop ALL capabilities",
            service.name
        );
        assert!(
            service
                .security_opt
                .iter()
                .any(|opt| opt == "no-new-privileges:true"),
            "{} must set no-new-privileges:true",
            service.name
        );
        assert!(
            service.tmpfs.iter().any(|t| t.starts_with("/tmp:")),
            "{} must mount tmpfs /tmp",
            service.name
        );
        assert!(!service.cpus.is_empty(), "{} must limit cpus", service.name);
        assert!(
            !service.mem_limit.is_empty(),
            "{} must limit mem_limit",
            service.name
        );
        assert!(
            !service.pids_limit.is_empty(),
            "{} must limit pids_limit",
            service.name
        );
    }
    assert!(
        checked > 40,
        "only {checked} Rust services found: is the file read?"
    );
}
