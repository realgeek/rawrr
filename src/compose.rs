//! Applies upgrades to compose-managed containers by shelling out to
//! `docker compose up`, so the container is recreated from the compose file
//! (network aliases, healthchecks, depends_on, etc.) rather than from a lossy
//! copy of `docker inspect`.

use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

const LABEL_PROJECT: &str = "com.docker.compose.project";
const LABEL_WORKING_DIR: &str = "com.docker.compose.project.working_dir";
const LABEL_CONFIG_FILES: &str = "com.docker.compose.project.config_files";
const LABEL_ENV_FILE: &str = "com.docker.compose.project.environment_file";
const LABEL_SERVICE: &str = "com.docker.compose.service";
const LABEL_ONEOFF: &str = "com.docker.compose.oneoff";

/// Everything needed to address a compose project from the CLI. Derived from
/// the labels compose stamps on every container it creates.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ComposeProject {
    pub name: String,
    pub working_dir: String,
    pub config_files: Vec<String>,
    pub env_files: Vec<String>,
}

/// Returns the compose project and service name for a container, or None if
/// it wasn't created by `docker compose up` (no labels, or a one-off `run`).
pub fn compose_target(labels: &HashMap<String, String>) -> Option<(ComposeProject, String)> {
    if labels.get(LABEL_ONEOFF).map(|v| v.eq_ignore_ascii_case("true")).unwrap_or(false) {
        return None;
    }
    let name = non_empty(labels.get(LABEL_PROJECT))?;
    let working_dir = non_empty(labels.get(LABEL_WORKING_DIR))?;
    let service = non_empty(labels.get(LABEL_SERVICE))?;
    let config_files = split_list(labels.get(LABEL_CONFIG_FILES));
    if config_files.is_empty() {
        return None;
    }
    let env_files = split_list(labels.get(LABEL_ENV_FILE));
    Some((
        ComposeProject { name, working_dir, config_files, env_files },
        service,
    ))
}

fn non_empty(v: Option<&String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn split_list(v: Option<&String>) -> Vec<String> {
    v.map(|s| {
        s.split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// `compose -p <name> --project-directory <dir> -f <file>... [--env-file <f>...]`
fn base_args(p: &ComposeProject, dry_run: bool) -> Vec<String> {
    let mut args = vec!["compose".to_string()];
    if dry_run {
        args.push("--dry-run".into());
    }
    args.extend(["-p".into(), p.name.clone(), "--project-directory".into(), p.working_dir.clone()]);
    for f in &p.config_files {
        args.extend(["-f".into(), f.clone()]);
    }
    for f in &p.env_files {
        args.extend(["--env-file".into(), f.clone()]);
    }
    args
}

pub fn config_check_args(p: &ComposeProject) -> Vec<String> {
    let mut args = base_args(p, false);
    args.extend(["config".into(), "--quiet".into()]);
    args
}

/// Deliberately no `--no-deps`: compose orders the named services by their
/// dependency graph and also makes sure their dependencies are up. Images are
/// pulled beforehand, so `--pull never` keeps compose from pulling anything else.
pub fn up_args(
    p: &ComposeProject,
    services: &[String],
    wait_timeout_secs: u64,
    dry_run: bool,
) -> Vec<String> {
    let mut args = base_args(p, dry_run);
    args.extend([
        "up".into(),
        "-d".into(),
        "--no-build".into(),
        "--pull".into(),
        "never".into(),
        "--wait".into(),
        "--wait-timeout".into(),
        wait_timeout_secs.to_string(),
    ]);
    args.extend(services.iter().cloned());
    args
}

/// Validates the project's compose files. Nothing is touched if this fails.
pub async fn config_check(p: &ComposeProject) -> Result<()> {
    run_docker(&config_check_args(p), Duration::from_secs(60)).await.map(|_| ())
}

/// Runs `docker compose up` for the given services and returns combined output.
pub async fn up(
    p: &ComposeProject,
    services: &[String],
    wait_timeout_secs: u64,
    dry_run: bool,
) -> Result<String> {
    let args = up_args(p, services, wait_timeout_secs, dry_run);
    // Allow extra time beyond --wait-timeout for stopping/creating containers.
    run_docker(&args, Duration::from_secs(wait_timeout_secs + 300)).await
}

async fn run_docker(args: &[String], timeout: Duration) -> Result<String> {
    info!("Running: docker {}", args.join(" "));
    let child = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow!("failed to run docker CLI: {}", e))?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("docker {} timed out after {}s", args.first().map(String::as_str).unwrap_or(""), timeout.as_secs()))??;

    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    for line in combined.lines().filter(|l| !l.trim().is_empty()) {
        if output.status.success() {
            info!("compose: {}", line.trim_end());
        } else {
            warn!("compose: {}", line.trim_end());
        }
    }

    if output.status.success() {
        Ok(combined)
    } else {
        Err(anyhow!(
            "docker compose exited with {}: {}",
            output.status,
            last_lines(&combined, 5)
        ))
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Best-effort ID of the container rawrr itself runs in, so it never tries to
/// recreate itself (which would kill the process mid-upgrade).
pub fn own_container_id() -> Option<String> {
    if let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") {
        if let Some(id) = container_id_from_mountinfo(&mountinfo) {
            return Some(id);
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| h.len() >= 12 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

fn container_id_from_mountinfo(mountinfo: &str) -> Option<String> {
    const MARKER: &str = "/containers/";
    for line in mountinfo.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find(MARKER) {
            let candidate = &rest[pos + MARKER.len()..];
            let id: String = candidate.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            if id.len() == 64 {
                return Some(id);
            }
            rest = &rest[pos + MARKER.len()..];
        }
    }
    None
}

/// True if `container_id` refers to the same container as `own_id`
/// (either may be the 12-char short form).
pub fn is_same_container(container_id: &str, own_id: &str) -> bool {
    !own_id.is_empty()
        && (container_id.starts_with(own_id) || own_id.starts_with(container_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn comp_labels(service: &str) -> HashMap<String, String> {
        labels(&[
            (LABEL_PROJECT, "comp"),
            (LABEL_WORKING_DIR, "/home/u/dock/comp"),
            (LABEL_CONFIG_FILES, "/home/u/dock/comp/docker-compose.yml"),
            (LABEL_SERVICE, service),
            (LABEL_ONEOFF, "False"),
        ])
    }

    #[test]
    fn test_compose_target_full_labels() {
        let (p, svc) = compose_target(&comp_labels("authelia")).unwrap();
        assert_eq!(svc, "authelia");
        assert_eq!(p.name, "comp");
        assert_eq!(p.working_dir, "/home/u/dock/comp");
        assert_eq!(p.config_files, vec!["/home/u/dock/comp/docker-compose.yml"]);
        assert!(p.env_files.is_empty());
    }

    #[test]
    fn test_compose_target_multiple_files_and_env_file() {
        let mut l = comp_labels("app");
        l.insert(LABEL_CONFIG_FILES.into(), "/a/base.yml,/a/override.yml".into());
        l.insert(LABEL_ENV_FILE.into(), "/a/.env.prod".into());
        let (p, _) = compose_target(&l).unwrap();
        assert_eq!(p.config_files, vec!["/a/base.yml", "/a/override.yml"]);
        assert_eq!(p.env_files, vec!["/a/.env.prod"]);
    }

    #[test]
    fn test_compose_target_no_labels() {
        assert!(compose_target(&labels(&[])).is_none());
    }

    #[test]
    fn test_compose_target_missing_config_files() {
        let mut l = comp_labels("app");
        l.remove(LABEL_CONFIG_FILES);
        assert!(compose_target(&l).is_none());
    }

    #[test]
    fn test_compose_target_oneoff_is_excluded() {
        let mut l = comp_labels("app");
        l.insert(LABEL_ONEOFF.into(), "True".into());
        assert!(compose_target(&l).is_none());
    }

    #[test]
    fn test_projects_with_same_labels_are_equal() {
        // Grouping relies on services from the same project comparing equal.
        let (a, _) = compose_target(&comp_labels("valkey")).unwrap();
        let (b, _) = compose_target(&comp_labels("authelia")).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn test_up_args() {
        let (p, _) = compose_target(&comp_labels("x")).unwrap();
        let args = up_args(&p, &["valkey".into(), "authelia".into()], 180, false);
        assert_eq!(
            args.join(" "),
            "compose -p comp --project-directory /home/u/dock/comp \
             -f /home/u/dock/comp/docker-compose.yml \
             up -d --no-build --pull never --wait --wait-timeout 180 valkey authelia"
        );
        assert!(!args.contains(&"--no-deps".to_string()));
    }

    #[test]
    fn test_up_args_dry_run_is_global_flag() {
        let (p, _) = compose_target(&comp_labels("x")).unwrap();
        let args = up_args(&p, &["svc".into()], 60, true);
        assert_eq!(&args[..2], &["compose".to_string(), "--dry-run".to_string()]);
    }

    #[test]
    fn test_config_check_args() {
        let mut l = comp_labels("x");
        l.insert(LABEL_ENV_FILE.into(), "/e".into());
        let (p, _) = compose_target(&l).unwrap();
        assert_eq!(
            config_check_args(&p).join(" "),
            "compose -p comp --project-directory /home/u/dock/comp \
             -f /home/u/dock/comp/docker-compose.yml --env-file /e config --quiet"
        );
    }

    #[test]
    fn test_container_id_from_mountinfo() {
        let id = "c3d2fcea0438576a764f34761b725df7316c8c1691b740959c766bc3866a3447";
        let mi = format!(
            "1 0 0:1 / / rw - overlay overlay rw\n\
             2 1 8:1 /var/lib/docker/containers/{}/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n",
            id
        );
        assert_eq!(container_id_from_mountinfo(&mi).as_deref(), Some(id));
    }

    #[test]
    fn test_container_id_from_mountinfo_absent() {
        assert!(container_id_from_mountinfo("1 0 0:1 / / rw - overlay overlay rw\n").is_none());
    }

    #[test]
    fn test_is_same_container() {
        let full = "c3d2fcea0438576a764f34761b725df7316c8c1691b740959c766bc3866a3447";
        assert!(is_same_container(full, "c3d2fcea0438"));
        assert!(is_same_container("c3d2fcea0438", full));
        assert!(!is_same_container(full, "deadbeef0000"));
        assert!(!is_same_container(full, ""));
    }

    #[test]
    fn test_last_lines() {
        assert_eq!(last_lines("a\n\nb\nc\n", 2), "b\nc");
        assert_eq!(last_lines("a", 5), "a");
    }
}
