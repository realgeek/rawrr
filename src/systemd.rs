//! Applies upgrades to containers owned by systemd (podman Quadlet units).
//!
//! Quadlet containers are re-created from their unit on every start, so they must
//! never be recreated through the container API. Podman labels each one
//! `PODMAN_SYSTEMD_UNIT=<unit>`; after the new image is pulled, restarting that unit
//! is the whole upgrade. systemd also handles dependency ordering and, for
//! `Notify=healthy` units, `systemctl restart` only succeeds once the new container
//! is healthy.

use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

const LABEL_UNIT: &str = "PODMAN_SYSTEMD_UNIT";

/// The systemd unit that owns a container, if any.
pub fn unit_for(labels: &HashMap<String, String>) -> Option<String> {
    labels
        .get(LABEL_UNIT)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn restart_args(unit: &str, user: bool) -> Vec<String> {
    let mut args = Vec::new();
    if user {
        args.push("--user".to_string());
    }
    args.extend(["restart".to_string(), "--".to_string(), unit.to_string()]);
    args
}

/// Restarts `unit` and waits for systemd to report it started (healthy, for
/// `Notify=healthy` units).
pub async fn restart(unit: &str, user: bool, timeout: Duration) -> Result<()> {
    let args = restart_args(unit, user);
    info!("Running: systemctl {}", args.join(" "));
    let child = Command::new("systemctl")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow!("failed to run systemctl: {}", e))?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("systemctl restart {} timed out after {}s", unit, timeout.as_secs()))??;

    let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(())
    } else {
        warn!("systemctl restart {} failed: {}", unit, text);
        Err(anyhow!("systemctl restart {} exited with {}: {}", unit, output.status, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unit_for() {
        let mut l = HashMap::new();
        assert_eq!(unit_for(&l), None);
        l.insert(LABEL_UNIT.to_string(), " ".to_string());
        assert_eq!(unit_for(&l), None);
        l.insert(LABEL_UNIT.to_string(), "swag.service".to_string());
        assert_eq!(unit_for(&l).as_deref(), Some("swag.service"));
    }

    #[test]
    fn test_restart_args() {
        assert_eq!(restart_args("a.service", false), ["restart", "--", "a.service"]);
        assert_eq!(restart_args("a.service", true), ["--user", "restart", "--", "a.service"]);
    }
}
