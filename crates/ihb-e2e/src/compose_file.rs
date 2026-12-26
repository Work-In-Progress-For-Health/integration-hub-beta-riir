//! What `local/docker-compose.yml` says, for the tests that depend on it.
//!
//! Reads the few keys the tests need by their indentation, which is fixed in
//! that file, rather than bringing a YAML parser into the workspace for a test.
//! A file it cannot read gives no services, and the callers assert there are some.

/// One service of the compose file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Service {
    /// Its key, which is also its name on the compose network.
    pub name: String,
    /// Its `image:` value, trimmed and unquoted.
    pub image: String,
    /// Its `user:` value, trimmed and unquoted.
    pub user: String,
    /// Whether `read_only: true` is set.
    pub read_only: bool,
    /// Its `cap_drop:` entries.
    pub cap_drop: Vec<String>,
    /// Its `security_opt:` entries.
    pub security_opt: Vec<String>,
    /// Its `tmpfs:` entries.
    pub tmpfs: Vec<String>,
    /// Its `ports:` entries.
    pub ports: Vec<String>,
    /// Its `cpus:` value, if set.
    pub cpus: String,
    /// Its `mem_limit:` value, if set.
    pub mem_limit: String,
    /// Its `pids_limit:` value, if set.
    pub pids_limit: String,
    /// Its env files, relative to `local/`.
    pub env_files: Vec<String>,
    /// The profiles that start it. Empty means every profile does.
    pub profiles: Vec<String>,
    /// Its health check's `test`, as written. Empty means it has none.
    pub health_check: String,
}

/// The services of a compose file, in order.
///
/// # Examples
///
/// ```
/// let file = "services:\n  mock:\n    env_file:\n      - ./mock.env\n    profiles:\n      - a-to-b\n";
/// let services = ihb_e2e::compose_file::services(file);
/// assert_eq!(services[0].name, "mock");
/// assert_eq!(services[0].env_files, ["mock.env"]);
/// assert_eq!(services[0].profiles, ["a-to-b"]);
/// ```
#[must_use]
pub fn services(text: &str) -> Vec<Service> {
    let mut found: Vec<Service> = Vec::new();
    let mut in_services = false;
    let mut list = "";
    for line in text.lines() {
        let body = line.trim();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        match indent {
            0 => in_services = body == "services:",
            2 if in_services => {
                list = "";
                found.push(Service {
                    name: body.trim_end_matches(':').to_string(),
                    ..Service::default()
                });
            }
            4 if in_services => {
                list = body.split(':').next().unwrap_or_default().trim();
                let Some(service) = found.last_mut() else {
                    continue;
                };
                if let Some((key, raw_value)) = body.split_once(':') {
                    let value = raw_value.trim().trim_matches('"');
                    match key.trim() {
                        "image" => service.image = value.to_string(),
                        "user" => service.user = value.to_string(),
                        "read_only" => service.read_only = value == "true",
                        "cpus" => service.cpus = value.to_string(),
                        "mem_limit" => service.mem_limit = value.to_string(),
                        "pids_limit" => service.pids_limit = value.to_string(),
                        _ => {}
                    }
                }
            }
            6 if in_services => {
                let Some(service) = found.last_mut() else {
                    continue;
                };
                if list == "healthcheck"
                    && let Some(test) = body.strip_prefix("test: ")
                {
                    service.health_check = test.to_string();
                }
                let Some(item) = body.strip_prefix("- ") else {
                    continue;
                };
                let item = item.trim_matches('"');
                match list {
                    "env_file" => service
                        .env_files
                        .push(item.trim_start_matches("./").to_string()),
                    "profiles" => service.profiles.push(item.to_string()),
                    "cap_drop" => service.cap_drop.push(item.to_string()),
                    "security_opt" => service.security_opt.push(item.to_string()),
                    "tmpfs" => service.tmpfs.push(item.to_string()),
                    "ports" => service.ports.push(item.to_string()),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    found
}

/// Every profile some service is in, sorted, each once.
#[must_use]
pub fn profiles(services: &[Service]) -> Vec<String> {
    let mut all: Vec<String> = services
        .iter()
        .flat_map(|service| service.profiles.clone())
        .collect();
    all.sort();
    all.dedup();
    all
}
