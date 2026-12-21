use anyhow::Result;
use chrono::Duration;
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    /// Path to state file (tracks last seen images and poll times)
    pub state_file: PathBuf,
    
    /// Startup delay in seconds before first poll
    pub startup_delay_secs: u64,
    
    /// Poll interval in seconds
    pub poll_interval_secs: u64,
    
    /// Delay between image release and upgrade (in hours)
    pub release_delay_hours: i64,

    /// How often to re-send "update available" reminders for notify-policy
    /// containers, once release_delay_hours has elapsed (in hours). 0 = every poll.
    pub renotify_interval_hours: i64,

    /// Docker socket or remote endpoint
    pub docker_host: String,
    
    /// Container label that controls monitoring policy
    pub label_policy: String,
    
    /// Notification settings
    pub notifier: NotifierConfig,
    
    /// Rate limiting
    pub rate_limit_check_interval_secs: u64,
    pub rate_limit_max_polls: u32,
    pub rate_limit_window_secs: u64,

    /// Per-registry credentials: registry hostname -> (username, password/token)
    pub registry_credentials: HashMap<String, (String, String)>,

    /// When true, list containers and log their resolved policy, then stop without
    /// hitting any registry. Useful for verifying label changes.
    pub dry_run: bool,

    /// Apply upgrades to compose-managed containers with `docker compose up`
    /// instead of recreating them via the API. Needs the docker CLI + compose
    /// plugin and the compose project mounted at the same path as on the host.
    pub compose_up: bool,

    /// Pass `--dry-run` to `docker compose up`: images are still pulled, but no
    /// container is changed and the upgrade is retried on the next poll.
    pub compose_dry_run: bool,

    /// `--wait-timeout` for `docker compose up --wait` (seconds).
    pub compose_wait_timeout_secs: u64,

    /// Use `systemctl --user` instead of the system manager when restarting
    /// containers that belong to a systemd (Quadlet) unit.
    pub systemd_user: bool,

    /// How long to wait for `systemctl restart` (which, for `Notify=healthy`
    /// units, includes the healthcheck passing).
    pub systemd_timeout_secs: u64,

    /// Max time to spend pre-building a Quadlet container's remapped image layers
    /// (user-namespace `UIDMap`) before restarting its unit. 0 disables the step.
    pub systemd_prewarm_timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub enum NotifierConfig {
    Gotify {
        url: String,
        token: String,
    },
    Ntfy {
        url: String,
        topic: String,
    },
    None,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        dotenv::dotenv().ok();
        
        let state_file = env::var("RAWRR_STATE_FILE")
            .unwrap_or_else(|_| "/var/lib/rawrr/state.json".to_string())
            .into();
        
        let startup_delay_secs = env::var("RAWRR_STARTUP_DELAY_SECS")
            .unwrap_or_else(|_| "30".to_string())
            .parse()?;
        
        let poll_interval_secs = env::var("RAWRR_POLL_INTERVAL_SECS")
            .unwrap_or_else(|_| "3600".to_string()) // 1 hour default
            .parse()?;
        
        let release_delay_hours = env::var("RAWRR_RELEASE_DELAY_HOURS")
            .unwrap_or_else(|_| "6".to_string())
            .parse()?;

        let renotify_interval_hours = env::var("RAWRR_RENOTIFY_INTERVAL_HOURS")
            .unwrap_or_else(|_| "24".to_string())
            .parse()?;

        let docker_host = env::var("DOCKER_HOST")
            .or_else(|_| env::var("CONTAINER_HOST"))
            .unwrap_or_else(|_| default_socket(|p| std::path::Path::new(p).exists()));
        
        let label_policy = env::var("RAWRR_LABEL_POLICY")
            .unwrap_or_else(|_| "rawrr.policy".to_string());
        
        let notifier = match env::var("RAWRR_NOTIFIER").as_deref() {
            Ok("gotify") => {
                let url = env::var("RAWRR_GOTIFY_URL")
                    .expect("RAWRR_GOTIFY_URL required when using Gotify");
                let token = env::var("RAWRR_GOTIFY_TOKEN")
                    .expect("RAWRR_GOTIFY_TOKEN required when using Gotify");
                NotifierConfig::Gotify { url, token }
            }
            Ok("ntfy") => {
                let url = env::var("RAWRR_NTFY_URL")
                    .unwrap_or_else(|_| "https://ntfy.sh".to_string());
                let topic = env::var("RAWRR_NTFY_TOPIC")
                    .expect("RAWRR_NTFY_TOPIC required when using ntfy");
                NotifierConfig::Ntfy { url, topic }
            }
            _ => NotifierConfig::None,
        };
        
        let rate_limit_check_interval_secs = env::var("RAWRR_RATE_LIMIT_CHECK_INTERVAL_SECS")
            .unwrap_or_else(|_| "60".to_string())
            .parse()?;
        
        let rate_limit_max_polls = env::var("RAWRR_RATE_LIMIT_MAX_POLLS")
            .unwrap_or_else(|_| "100".to_string())
            .parse()?;
        
        let rate_limit_window_secs = env::var("RAWRR_RATE_LIMIT_WINDOW_SECS")
            .unwrap_or_else(|_| "3600".to_string()) // 1 hour window
            .parse()?;

        let registry_credentials = parse_registry_credentials(
            &env::var("RAWRR_REGISTRY_CREDENTIALS").unwrap_or_default(),
        );

        let dry_run = env_flag("RAWRR_DRY_RUN");
        let compose_up = env_flag("RAWRR_COMPOSE_UP");
        let compose_dry_run = env_flag("RAWRR_COMPOSE_DRY_RUN");
        let compose_wait_timeout_secs = env::var("RAWRR_COMPOSE_WAIT_TIMEOUT_SECS")
            .unwrap_or_else(|_| "180".to_string())
            .parse()?;

        let systemd_user = env_flag("RAWRR_SYSTEMD_USER");
        let systemd_timeout_secs = env::var("RAWRR_SYSTEMD_TIMEOUT_SECS")
            .unwrap_or_else(|_| "300".to_string())
            .parse()?;
        let systemd_prewarm_timeout_secs = env::var("RAWRR_SYSTEMD_PREWARM_TIMEOUT_SECS")
            .unwrap_or_else(|_| "3600".to_string())
            .parse()?;

        Ok(Config {
            state_file,
            startup_delay_secs,
            poll_interval_secs,
            release_delay_hours,
            renotify_interval_hours,
            docker_host,
            label_policy,
            notifier,
            rate_limit_check_interval_secs,
            rate_limit_max_polls,
            rate_limit_window_secs,
            registry_credentials,
            dry_run,
            compose_up,
            compose_dry_run,
            compose_wait_timeout_secs,
            systemd_user,
            systemd_timeout_secs,
            systemd_prewarm_timeout_secs,
        })
    }
    
    pub fn get_release_delay(&self) -> Duration {
        Duration::hours(self.release_delay_hours)
    }

    pub fn get_renotify_interval(&self) -> Duration {
        Duration::hours(self.renotify_interval_hours)
    }
}

/// Podman's API socket when present, otherwise Docker's.
fn default_socket(exists: impl Fn(&str) -> bool) -> String {
    const PODMAN: &str = "/run/podman/podman.sock";
    if exists(PODMAN) {
        format!("unix://{}", PODMAN)
    } else {
        "unix:///var/run/docker.sock".to_string()
    }
}

fn env_flag(name: &str) -> bool {
    is_truthy(env::var(name).ok().as_deref())
}

fn is_truthy(v: Option<&str>) -> bool {
    matches!(v.map(str::to_ascii_lowercase).as_deref(), Some("true" | "1" | "yes"))
}

// Format: "docker.io=user:token,ghcr.io=user:ghp_token"
// Splits on the first '=' and first ':' so passwords containing ':' are handled.
// Commas and '=' are not supported in credentials themselves.
pub(crate) fn parse_registry_credentials(s: &str) -> HashMap<String, (String, String)> {
    s.split(',')
        .filter(|e| !e.is_empty())
        .filter_map(|entry| {
            let (registry, creds) = entry.trim().split_once('=')?;
            let (user, pass) = creds.split_once(':')?;
            Some((registry.to_string(), (user.to_string(), pass.to_string())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_credentials_empty() {
        assert!(parse_registry_credentials("").is_empty());
    }

    #[test]
    fn test_parse_credentials_single() {
        let creds = parse_registry_credentials("docker.io=user:token");
        assert_eq!(creds.get("docker.io"), Some(&("user".to_string(), "token".to_string())));
    }

    #[test]
    fn test_parse_credentials_multiple() {
        let creds = parse_registry_credentials("docker.io=user:tok1,ghcr.io=alice:ghp_abc");
        assert_eq!(creds.get("docker.io"), Some(&("user".to_string(), "tok1".to_string())));
        assert_eq!(creds.get("ghcr.io"), Some(&("alice".to_string(), "ghp_abc".to_string())));
        assert_eq!(creds.len(), 2);
    }

    #[test]
    fn test_parse_credentials_password_with_colon() {
        // Only the first ':' is the username/password separator
        let creds = parse_registry_credentials("docker.io=user:pass:word");
        assert_eq!(creds.get("docker.io"), Some(&("user".to_string(), "pass:word".to_string())));
    }

    #[test]
    fn test_parse_credentials_missing_equals() {
        assert!(parse_registry_credentials("docker.io").is_empty());
    }

    #[test]
    fn test_parse_credentials_missing_colon() {
        assert!(parse_registry_credentials("docker.io=useronly").is_empty());
    }

    #[test]
    fn test_default_socket() {
        assert_eq!(default_socket(|_| true), "unix:///run/podman/podman.sock");
        assert_eq!(default_socket(|_| false), "unix:///var/run/docker.sock");
    }

    #[test]
    fn test_is_truthy() {
        assert!(is_truthy(Some("true")));
        assert!(is_truthy(Some("TRUE")));
        assert!(is_truthy(Some("1")));
        assert!(is_truthy(Some("yes")));
        assert!(!is_truthy(Some("false")));
        assert!(!is_truthy(Some("")));
        assert!(!is_truthy(None));
    }

    #[test]
    fn test_get_release_delay() {
        let config = Config {
            state_file: "/tmp/state.json".into(),
            startup_delay_secs: 0,
            poll_interval_secs: 3600,
            release_delay_hours: 6,
            renotify_interval_hours: 24,
            docker_host: String::new(),
            label_policy: String::new(),
            notifier: NotifierConfig::None,
            rate_limit_check_interval_secs: 60,
            rate_limit_max_polls: 100,
            rate_limit_window_secs: 3600,
            registry_credentials: Default::default(),
            dry_run: false,
            compose_up: false,
            compose_dry_run: false,
            compose_wait_timeout_secs: 180,
            systemd_user: false,
            systemd_timeout_secs: 300,
            systemd_prewarm_timeout_secs: 3600,
        };
        assert_eq!(config.get_release_delay(), Duration::hours(6));
    }
}
