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

/// Remapped `--uidmap`/`--gidmap` values (`container:host:size`) of a container.
#[derive(Debug, PartialEq)]
pub struct IdMaps {
    pub uid: Vec<String>,
    pub gid: Vec<String>,
}

fn valid_map(m: &str) -> bool {
    let parts: Vec<&str> = m.split(':').collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Parses `.HostConfig.IDMappings` from `podman inspect`. None when the container has no
/// user-namespace mapping, or the value is not in the expected `c:h:n` form.
pub fn parse_idmaps(json: &str) -> Option<IdMaps> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    // podman reports `UidMap`/`GidMap`; accept the `UIDMap` spelling too.
    let list = |ks: [&str; 2]| -> Option<Vec<String>> {
        ks.iter().find_map(|k| v.get(*k))?
            .as_array()?
            .iter()
            .map(|e| e.as_str().filter(|s| valid_map(s)).map(str::to_string))
            .collect()
    };
    let (uid, gid) = (
        list(["UidMap", "UIDMap"]).unwrap_or_default(),
        list(["GidMap", "GIDMap"]).unwrap_or_default(),
    );
    if uid.is_empty() && gid.is_empty() {
        None
    } else {
        Some(IdMaps { uid, gid })
    }
}

async fn podman(args: &[String], user: bool, timeout: Duration) -> Result<std::process::Output> {
    let mut cmd = Command::new("podman");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let _ = user; // podman runs as rawrr's own user; --user only changes which systemd manager is used
    let child = cmd.spawn().map_err(|e| anyhow!("failed to run podman: {}", e))?;
    tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("podman {} timed out after {}s", args.first().map(String::as_str).unwrap_or(""), timeout.as_secs()))?
        .map_err(Into::into)
}

/// Pre-builds the remapped (user-namespace) layers of `image` for a container that has a
/// `UIDMap`/`GIDMap`, while the old container keeps running. Podman rewrites ownership of
/// every layer file on first use with a given mapping, which can take many minutes for a big
/// image and would otherwise happen inside `systemctl restart` (downtime, start timeout).
/// Creating and removing a throwaway container with the same mapping caches those layers.
/// Never fatal: on any error the caller just restarts as before.
pub async fn prewarm(container_id: &str, name: &str, image: &str, user: bool, timeout: Duration) -> Result<bool> {
    let out = podman(
        &["inspect".into(), "--format".into(), "{{json .HostConfig.IDMappings}}".into(), container_id.into()],
        user,
        Duration::from_secs(30),
    )
    .await?;
    if !out.status.success() {
        return Err(anyhow!("podman inspect failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let Some(maps) = parse_idmaps(&String::from_utf8_lossy(&out.stdout)) else {
        return Ok(false);
    };

    let tmp = format!("rawrr-prewarm-{}", name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>());
    let mut args: Vec<String> = vec!["create".into(), "--pull=never".into(), "--network=none".into(), "--name".into(), tmp.clone()];
    for m in &maps.uid {
        args.extend(["--uidmap".into(), m.clone()]);
    }
    for m in &maps.gid {
        args.extend(["--gidmap".into(), m.clone()]);
    }
    args.extend([image.to_string(), "true".into()]);

    info!("{}: pre-building remapped layers (uidmap {}) for {}", name, maps.uid.join(","), image);
    let started = std::time::Instant::now();
    let _ = podman(&["rm".into(), "-f".into(), tmp.clone()], user, Duration::from_secs(60)).await; // stale leftover
    let res = podman(&args, user, timeout).await;
    let _ = podman(&["rm".into(), "-f".into(), tmp], user, Duration::from_secs(60)).await;
    let out = res?;
    if out.status.success() {
        info!("{}: remapped layers ready in {}s", name, started.elapsed().as_secs());
        Ok(true)
    } else {
        Err(anyhow!("podman create failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_idmaps() {
        let j = r#"{"UidMap":["0:1000:1","1:1900001:65535"],"GidMap":["0:1000:1","1:1900001:65535"]}"#;
        let m = parse_idmaps(j).unwrap();
        assert_eq!(parse_idmaps(&j.replace("UidMap", "UIDMap").replace("GidMap", "GIDMap")), Some(m));
        let m = parse_idmaps(j).unwrap();
        assert_eq!(m.uid, ["0:1000:1", "1:1900001:65535"]);
        assert_eq!(m.gid.len(), 2);
        assert_eq!(parse_idmaps("null"), None);
        assert_eq!(parse_idmaps(""), None);
        assert_eq!(parse_idmaps(r#"{"UIDMap":[],"GIDMap":[]}"#), None);
        // unexpected format (e.g. objects) is ignored, not guessed at
        assert_eq!(parse_idmaps(r#"{"UIDMap":[{"container_id":0}]}"#), None);
        assert_eq!(parse_idmaps(r#"{"UIDMap":["0:1000"]}"#), None);
    }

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
