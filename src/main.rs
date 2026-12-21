use anyhow::Result;
use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

mod compose;
mod config;
mod docker;
mod notifier;
mod rate_limiter;
mod state;
mod systemd;

use config::Config;
use compose::ComposeProject;
use docker::{ContainerSpec, DockerClient, ImageIdentity};
use notifier::{Notification, NotificationAction, Notifier};
use rate_limiter::RateLimiter;
use state::RawrrState;

#[derive(Debug, Clone, Copy, PartialEq)]
enum ContainerPolicy {
    Ignore,
    Notify,
    Update,
}

struct PendingUpgrade {
    service_name: String,
    container_id: String,
    image: String,
    /// Image the container is running now (what a rollback would return to).
    current: ImageIdentity,
    new_digest: String,
    policy: ContainerPolicy,
    compose_project: Option<String>,
    /// Set when the container was created by `docker compose up`.
    compose: Option<(ComposeProject, String)>,
    depends_on: Vec<String>,
    /// Set when a systemd (Quadlet) unit owns the container (`PODMAN_SYSTEMD_UNIT`).
    systemd_unit: Option<String>,
}

pub struct Rawrr {
    config: Config,
    docker_client: DockerClient,
    state: RawrrState,
    rate_limiter: RateLimiter,
    own_container_id: Option<String>,
    /// Notifications queued during a poll; sent as one message when it ends.
    outbox: Vec<Notification>,
    /// Notify-policy services in the outbox, marked notified once it is delivered.
    awaiting_mark: Vec<String>,
}

impl Rawrr {
    pub async fn new(config: Config) -> Result<Self> {
        let docker_client = DockerClient::new(&config.docker_host, config.registry_credentials.clone())?;
        let state = RawrrState::load(&config.state_file)?;
        
        let rate_limiter = RateLimiter::new(
            config.rate_limit_max_polls,
            config.rate_limit_window_secs,
        );
        
        let own_container_id = compose::own_container_id();
        if let Some(ref id) = own_container_id {
            debug!("Running in container {}", &id[..id.len().min(12)]);
        }

        Ok(Rawrr {
            config,
            docker_client,
            state,
            rate_limiter,
            own_container_id,
            outbox: Vec::new(),
            awaiting_mark: Vec::new(),
        })
    }
    
    pub async fn run(&mut self) -> Result<()> {
        if self.config.dry_run {
            info!("Dry-run mode enabled — will log container policies and exit without hitting registries");
        }
        info!(
            "Rawrr v{} ({}) starting (meow 🐾)",
            env!("CARGO_PKG_VERSION"),
            env!("GIT_COMMIT_HASH"),
        );

        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;

        // Wait out the rest of the poll interval too, if the last poll was recent (e.g. rawrr
        // was just restarted), but never less than the startup delay.
        let initial_wait = initial_wait_secs(
            self.config.startup_delay_secs,
            self.config.poll_interval_secs,
            (Utc::now() - self.state.last_poll_time).num_seconds(),
            self.config.dry_run,
        );
        info!("Waiting {} seconds before first poll...", initial_wait);

        tokio::select! {
            _ = sleep(Duration::from_secs(initial_wait)) => {}
            _ = sigterm.recv() => { info!("Received SIGTERM, shutting down"); return Ok(()); }
            _ = sigint.recv() =>  { info!("Received SIGINT, shutting down");  return Ok(()); }
        }

        loop {
            self.poll_and_upgrade().await;

            if self.config.dry_run {
                break;
            }

            tokio::select! {
                _ = sleep(Duration::from_secs(self.config.poll_interval_secs)) => {}
                _ = sigterm.recv() => { info!("Received SIGTERM, shutting down"); break; }
                _ = sigint.recv() =>  { info!("Received SIGINT, shutting down");  break; }
            }
        }

        Ok(())
    }
    
    /// Runs one poll, then sends a single summary notification for everything
    /// that happened in it.
    async fn poll_and_upgrade(&mut self) {
        self.poll_inner().await;
        self.flush_notifications().await;
    }

    async fn flush_notifications(&mut self) {
        let items = std::mem::take(&mut self.outbox);
        let names = std::mem::take(&mut self.awaiting_mark);
        if items.is_empty() {
            return;
        }
        match Notifier::send_summary(&self.config.notifier, &items).await {
            Ok(()) => {
                for name in names {
                    self.state.mark_notified(&name);
                }
            }
            // Not marked notified, so the reminder is retried next poll.
            Err(e) => error!("Failed to send summary notification: {}", e),
        }
        if let Err(e) = self.state.save(&self.config.state_file) {
            error!("Failed to save state: {}", e);
        }
    }

    async fn poll_inner(&mut self) {
        if !self.config.dry_run {
            let quiet_secs = self.config.poll_interval_secs.saturating_sub(5) as i64;
            let elapsed = (Utc::now() - self.state.last_poll_time).num_seconds();
            if (0..quiet_secs).contains(&elapsed) {
                info!(
                    "Last poll was {}s ago, quiet period is {}s — skipping",
                    elapsed, quiet_secs
                );
                return;
            }
        }

        if !self.rate_limiter.can_poll() {
            let wait_secs = self.rate_limiter.seconds_until_next_poll();
            warn!(
                "Rate limit exceeded, waiting {} seconds before next poll",
                wait_secs
            );
            return;
        }
        
        debug!("Starting poll cycle");

        let containers = match self.docker_client.list_containers().await {
            Ok(containers) => containers,
            Err(e) => {
                error!("Failed to list containers: {}", e);
                return;
            }
        };
        
        self.rate_limiter.record_poll();
        self.state.last_poll_time = Utc::now();

        if self.config.dry_run {
            info!("Dry-run: found {} container(s)", containers.len());
            for container in &containers {
                let service_name = container
                    .names
                    .first()
                    .unwrap_or(&container.id)
                    .trim_start_matches('/')
                    .to_string();
                let policy_label = container
                    .labels
                    .get(&self.config.label_policy)
                    .map(|v| v.as_str())
                    .unwrap_or("(none)");
                let resolved = match self.get_container_policy(&container.labels) {
                    Some(ContainerPolicy::Ignore) => "ignore",
                    Some(ContainerPolicy::Notify) => "notify",
                    Some(ContainerPolicy::Update) => "update",
                    None => "(skipped — no recognised policy)",
                };
                info!(
                    "Dry-run:  {:<30}  image={:<45}  label={:<10}  resolved={}",
                    service_name, container.image, policy_label, resolved
                );
            }
            return;
        }

        // Phase 1: Scan — check every relevant container and collect those due for an upgrade
        let mut pending: Vec<PendingUpgrade> = Vec::new();

        for container in &containers {
            let service_name = container
                .names
                .first()
                .unwrap_or(&container.id)
                .trim_start_matches('/')
                .to_string();

            let policy = match self.get_container_policy(&container.labels) {
                Some(ContainerPolicy::Ignore) => {
                    debug!("Ignoring container: {}", service_name);
                    continue;
                }
                None => {
                    debug!("No policy label on container {}, skipping", service_name);
                    continue;
                }
                Some(p) => p,
            };

            let digest = match self.docker_client.get_image_digest(&container.image).await {
                Ok(d) => d,
                Err(e) => {
                    error!("Failed to get digest for {}: {}", service_name, e);
                    continue;
                }
            };

            debug!("Container {} has image digest: {}", service_name, short_digest(&digest));

            self.state.update_service_image(service_name.clone(), digest.clone());

            let due = match policy {
                ContainerPolicy::Update => {
                    self.state.should_upgrade(&service_name, &digest, self.config.get_release_delay())
                }
                ContainerPolicy::Notify => self.state.should_notify(
                    &service_name,
                    &digest,
                    self.config.get_release_delay(),
                    self.config.get_renotify_interval(),
                ),
                ContainerPolicy::Ignore => unreachable!("Ignore containers are skipped above"),
            };
            if !due {
                continue;
            }

            let current = match self
                .docker_client
                .get_local_image_identity(&container.image_id, &container.image)
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    warn!("Could not inspect local image for {}: {}", service_name, e);
                    ImageIdentity { image_id: container.image_id.clone(), ..Default::default() }
                }
            };

            if current.has_digest(&digest) {
                debug!("{} already running {}, skipping", service_name, short_digest(&digest));
                continue;
            }

            if policy == ContainerPolicy::Update {
                if let Some(ref own) = self.own_container_id {
                    if compose::is_same_container(&container.id, own) {
                        warn!(
                            "{} is rawrr's own container; not upgrading itself (set {}=notify)",
                            service_name, self.config.label_policy
                        );
                        continue;
                    }
                }
            }

            pending.push(PendingUpgrade {
                service_name,
                container_id: container.id.clone(),
                image: container.image.clone(),
                current,
                new_digest: digest,
                policy,
                compose_project: container.labels.get("com.docker.compose.project").cloned(),
                compose: compose::compose_target(&container.labels),
                depends_on: parse_depends_on(&container.labels),
                systemd_unit: systemd::unit_for(&container.labels),
            });
        }

        if let Err(e) = self.state.save(&self.config.state_file) {
            error!("Failed to save state: {}", e);
        }

        if pending.is_empty() {
            return;
        }

        // Phase 2: Notify-policy containers just get a notification
        for upgrade in pending.iter().filter(|u| u.policy == ContainerPolicy::Notify) {
            info!(
                "{}: update available image={} running_image_id={} running_repo_digest={} new_digest={}",
                upgrade.service_name,
                upgrade.image,
                upgrade.current.image_id,
                upgrade.current.repo_digest.as_deref().unwrap_or("none"),
                upgrade.new_digest,
            );
            self.notify(upgrade, NotificationAction::NotifyOnly, None);
            self.awaiting_mark.push(upgrade.service_name.clone());
        }

        // Phase 3: Update-policy containers — record what is running, then pull
        // every new image while everything is still up. A failed pull drops that
        // container from this round so it is never recreated on the old image.
        let mut to_apply: Vec<&PendingUpgrade> = Vec::new();
        for u in pending.iter().filter(|u| u.policy == ContainerPolicy::Update) {
            log_upgrade_plan(u);
            if let Err(e) = self.docker_client.pull_image(&u.image).await {
                error!("{}: failed to pull {}: {}", u.service_name, u.image, e);
                self.notify(u, NotificationAction::UpdateFailed, Some(format!("Pull failed: {}", e)));
                continue;
            }
            match self.docker_client.get_local_image_identity(&u.image, &u.image).await {
                Ok(new) => info!(
                    "{}: pulled new_image_id={} new_repo_digest={}",
                    u.service_name,
                    new.image_id,
                    new.repo_digest.as_deref().unwrap_or("none")
                ),
                Err(e) => warn!("{}: could not inspect pulled image: {}", u.service_name, e),
            }
            to_apply.push(u);
        }

        if to_apply.is_empty() {
            if let Err(e) = self.state.save(&self.config.state_file) {
                error!("Failed to save state: {}", e);
            }
            return;
        }

        // Systemd-owned containers are always restarted through their unit; recreating
        // them via the API would leave systemd fighting a container it doesn't know.
        let (via_systemd, rest): (Vec<&PendingUpgrade>, Vec<&PendingUpgrade>) =
            to_apply.into_iter().partition(|u| u.systemd_unit.is_some());
        let (via_compose, via_api): (Vec<&PendingUpgrade>, Vec<&PendingUpgrade>) = rest
            .into_iter()
            .partition(|u| self.config.compose_up && u.compose.is_some());

        self.apply_with_systemd(&via_systemd).await;
        self.apply_with_compose(&via_compose).await;
        self.apply_with_api(&via_api).await;

        if let Err(e) = self.state.save(&self.config.state_file) {
            error!("Failed to save state after upgrades: {}", e);
        }
    }

    /// Restarts each container's systemd unit (the new image is already pulled).
    /// systemd orders units and, for `Notify=healthy` ones, waits for the healthcheck.
    /// If the restart fails, the old image is retagged and the unit restarted again.
    async fn apply_with_systemd(&mut self, upgrades: &[&PendingUpgrade]) {
        let timeout = Duration::from_secs(self.config.systemd_timeout_secs);
        let user = self.config.systemd_user;
        for &u in upgrades {
            let unit = u.systemd_unit.as_deref().expect("partitioned on systemd_unit.is_some()");
            if self.config.systemd_prewarm_timeout_secs > 0 {
                let t = Duration::from_secs(self.config.systemd_prewarm_timeout_secs);
                if let Err(e) = systemd::prewarm(&u.container_id, &u.service_name, &u.image, user, t).await {
                    warn!("{}: layer pre-build failed (restarting anyway): {}", u.service_name, e);
                }
            }
            info!("{}: restarting systemd unit {}", u.service_name, unit);
            match systemd::restart(unit, user, timeout).await {
                Ok(()) => self.finish_upgrade(u).await,
                Err(e) => {
                    error!("{}: upgrade failed: {}", u.service_name, e);
                    log_rollback_hint(u);
                    let detail = match self.systemd_rollback(u, unit, user, timeout).await {
                        Ok(()) => format!("{}; rolled back to the previous image", e),
                        Err(re) => {
                            error!("{}: rollback failed: {}", u.service_name, re);
                            format!("{}; rollback failed: {}", e, re)
                        }
                    };
                    self.notify(u, NotificationAction::UpdateFailed, Some(detail));
                }
            }
        }
    }

    async fn systemd_rollback(
        &self,
        u: &PendingUpgrade,
        unit: &str,
        user: bool,
        timeout: Duration,
    ) -> Result<()> {
        warn!("{}: rolling back to {}", u.service_name, u.current.image_id);
        self.docker_client.tag_image(&u.current.image_id, &u.image).await?;
        systemd::restart(unit, user, timeout).await
    }

    /// One `docker compose up` per project, naming every service being upgraded
    /// so compose orders them (and brings up their dependencies) itself.
    async fn apply_with_compose(&mut self, upgrades: &[&PendingUpgrade]) {
        let mut groups: Vec<(ComposeProject, Vec<&PendingUpgrade>)> = Vec::new();
        for &u in upgrades {
            let (project, _) = u.compose.as_ref().expect("partitioned on compose.is_some()");
            match groups.iter_mut().find(|(p, _)| p == project) {
                Some((_, members)) => members.push(u),
                None => groups.push((project.clone(), vec![u])),
            }
        }

        for (project, members) in groups {
            let services: Vec<String> =
                members.iter().map(|u| u.compose.as_ref().unwrap().1.clone()).collect();
            info!(
                "Upgrading compose project '{}' via docker compose: {}",
                project.name,
                services.join(", ")
            );

            let result = match compose::config_check(&project).await {
                Err(e) => Err(anyhow::anyhow!("compose config check failed, nothing changed: {}", e)),
                Ok(()) => compose::up(
                    &project,
                    &services,
                    self.config.compose_wait_timeout_secs,
                    self.config.compose_dry_run,
                )
                .await
                .map(|_| ()),
            };

            match result {
                Ok(()) if self.config.compose_dry_run => {
                    info!(
                        "Compose dry-run for '{}' finished; containers unchanged, will retry next poll",
                        project.name
                    );
                }
                Ok(()) => {
                    for u in members {
                        self.finish_upgrade(u).await;
                    }
                }
                Err(e) => {
                    error!("Compose upgrade of '{}' failed: {}", project.name, e);
                    for u in members {
                        log_rollback_hint(u);
                        self.notify(u, NotificationAction::UpdateFailed, Some(e.to_string()));
                    }
                }
            }
        }
    }

    /// Recreates containers through the Docker API from their inspected config.
    /// Used for non-compose containers, or for all containers when compose mode is off.
    async fn apply_with_api(&mut self, upgrades: &[&PendingUpgrade]) {
        // Inspect all containers before stopping any — preserves their config
        let mut specs: HashMap<String, ContainerSpec> = HashMap::new();
        for u in upgrades {
            match self.docker_client.inspect_for_recreate(&u.container_id).await {
                Ok(spec) => {
                    specs.insert(u.container_id.clone(), spec);
                }
                Err(e) => error!("Failed to inspect {}: {}", u.service_name, e),
            }
        }

        // Group by compose project, sort by dependency, restart in order
        let mut groups: HashMap<Option<String>, Vec<&PendingUpgrade>> = HashMap::new();
        for &u in upgrades {
            // Never stop a container we could not capture a spec for.
            if specs.contains_key(&u.container_id) {
                groups.entry(u.compose_project.clone()).or_default().push(u);
            }
        }

        for (project, group) in groups {
            let order = topological_sort(&group);

            if let Some(ref name) = project {
                info!("Upgrading compose project '{}' via API ({} service(s))", name, group.len());
            }

            // Stop in reverse dependency order: dependents first, dependencies last
            for &i in order.iter().rev() {
                let u = group[i];
                if let Err(e) = self.docker_client.stop_and_remove(&u.container_id, &u.service_name).await {
                    error!("Failed to stop {}: {}", u.service_name, e);
                }
            }

            // Start in dependency order: dependencies first, dependents last
            for &i in &order {
                let u = group[i];
                let spec = &specs[&u.container_id];
                match self.docker_client.create_and_start(spec).await {
                    Ok(()) => self.finish_upgrade(u).await,
                    Err(e) => {
                        error!("Failed to start {}: {}", u.service_name, e);
                        log_rollback_hint(u);
                        self.notify(u, NotificationAction::UpdateFailed, Some(e.to_string()));
                    }
                }
            }
        }
    }

    async fn finish_upgrade(&mut self, u: &PendingUpgrade) {
        info!(
            "{}: upgraded image={} old_image_id={} new_digest={}",
            u.service_name, u.image, u.current.image_id, u.new_digest
        );
        log_rollback_hint(u);
        self.state.mark_upgraded(&u.service_name);
        self.notify(u, NotificationAction::Update, None);
    }

    /// Queues a notification for the end-of-poll summary.
    fn notify(&mut self, u: &PendingUpgrade, action: NotificationAction, detail: Option<String>) {
        self.outbox.push(Notification {
            service_name: u.service_name.clone(),
            image: u.image.clone(),
            action,
            detail,
        });
    }

    fn get_container_policy(&self, labels: &HashMap<String, String>) -> Option<ContainerPolicy> {
        resolve_policy(labels.get(&self.config.label_policy)?)
    }
}

/// Logged before anything is pulled or stopped, so the previous image is on
/// record even if the upgrade dies halfway.
fn log_upgrade_plan(u: &PendingUpgrade) {
    info!(
        "{}: upgrading image={} old_image_id={} old_repo_digest={} new_digest={}",
        u.service_name,
        u.image,
        u.current.image_id,
        u.current.repo_digest.as_deref().unwrap_or("none (image has no RepoDigests)"),
        u.new_digest,
    );
}

fn log_rollback_hint(u: &PendingUpgrade) {
    let retag = format!("podman tag {} {}", u.current.image_id, u.image);
    match &u.current.repo_digest {
        Some(rd) => info!(
            "{}: rollback: pin `image: {}`, or `{}` while the old image is still on disk",
            u.service_name, rd, retag
        ),
        None => info!(
            "{}: rollback: `{}` while the old image is still on disk (not pruned)",
            u.service_name, retag
        ),
    }
}

fn resolve_policy(label_value: &str) -> Option<ContainerPolicy> {
    match label_value.to_lowercase().as_str() {
        "ignore" | "false" | "off" => Some(ContainerPolicy::Ignore),
        "notify" => Some(ContainerPolicy::Notify),
        "update" => Some(ContainerPolicy::Update),
        other => {
            warn!("Unrecognised policy value {:?}, skipping container", other);
            None
        }
    }
}

/// Reads dependency info from container labels.
/// Prefers the compose-native label (format: `svc:condition:required,...`);
/// falls back to `rawrr.depends_on` (format: `svc1,svc2`) for non-compose containers.
fn parse_depends_on(labels: &HashMap<String, String>) -> Vec<String> {
    if let Some(v) = labels.get("com.docker.compose.depends_on") {
        return v
            .split(',')
            .filter_map(|entry| entry.split(':').next().map(str::to_string))
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(v) = labels.get("rawrr.depends_on") {
        return v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    vec![]
}

/// Kahn's algorithm topological sort. Returns indices into `upgrades` in
/// dependency-first order (dependencies before the services that need them).
/// On a cycle, appends the remaining nodes in arbitrary order with a warning.
fn topological_sort(upgrades: &[&PendingUpgrade]) -> Vec<usize> {
    let n = upgrades.len();
    let name_to_idx: HashMap<&str, usize> = upgrades
        .iter()
        .enumerate()
        .map(|(i, u)| (u.service_name.as_str(), i))
        .collect();

    // adj[dep] = list of dependent indices; in_degree[i] = number of unresolved deps
    let mut adj: Vec<Vec<usize>> = vec![vec![]; n];
    let mut in_degree = vec![0usize; n];

    for (i, upgrade) in upgrades.iter().enumerate() {
        for dep_name in &upgrade.depends_on {
            if let Some(&dep_idx) = name_to_idx.get(dep_name.as_str()) {
                adj[dep_idx].push(i);
                in_degree[i] += 1;
            }
        }
    }

    let mut queue: VecDeque<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut order = Vec::with_capacity(n);

    while let Some(idx) = queue.pop_front() {
        order.push(idx);
        for &dependent in &adj[idx] {
            in_degree[dependent] -= 1;
            if in_degree[dependent] == 0 {
                queue.push_back(dependent);
            }
        }
    }

    if order.len() < n {
        warn!("Dependency cycle detected; appending remaining containers in arbitrary order");
        for i in 0..n {
            if !order.contains(&i) {
                order.push(i);
            }
        }
    }

    order
}

/// Seconds to wait before the first poll: the startup delay, or the time left until the
/// poll interval (minus the 5 s slack `poll_inner` allows) has passed since the last
/// poll, whichever is longer. `elapsed_secs` is the time since the last poll (negative if
/// the recorded poll time is in the future, which is ignored).
fn initial_wait_secs(startup_delay: u64, poll_interval: u64, elapsed_secs: i64, dry_run: bool) -> u64 {
    if dry_run {
        return startup_delay;
    }
    // A negative elapsed time means last_poll_time is in the future (clock stepped back, or a
    // state file from another host). Don't trust it: poll after the startup delay.
    if elapsed_secs < 0 {
        return startup_delay;
    }
    let quiet = poll_interval.saturating_sub(5) as i64;
    let remaining = (quiet - elapsed_secs).max(0) as u64;
    startup_delay.max(remaining)
}

fn short_digest(digest: &str) -> &str {
    let hash_start = digest.find(':').map(|i| i + 1).unwrap_or(0);
    let end = (hash_start + 12).min(digest.len());
    &digest[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn make_upgrade(name: &str, depends_on: Vec<&str>) -> PendingUpgrade {
        PendingUpgrade {
            service_name: name.to_string(),
            container_id: String::new(),
            image: String::new(),
            current: ImageIdentity::default(),
            new_digest: String::new(),
            policy: ContainerPolicy::Update,
            compose_project: None,
            compose: None,
            systemd_unit: None,
            depends_on: depends_on.into_iter().map(|s| s.to_string()).collect(),
        }
    }

    // --- resolve_policy ---

    #[test]
    fn test_resolve_policy_update() {
        assert_eq!(resolve_policy("update"), Some(ContainerPolicy::Update));
    }

    #[test]
    fn test_resolve_policy_notify() {
        assert_eq!(resolve_policy("notify"), Some(ContainerPolicy::Notify));
    }

    #[test]
    fn test_resolve_policy_ignore_variants() {
        assert_eq!(resolve_policy("ignore"), Some(ContainerPolicy::Ignore));
        assert_eq!(resolve_policy("false"), Some(ContainerPolicy::Ignore));
        assert_eq!(resolve_policy("off"), Some(ContainerPolicy::Ignore));
    }

    #[test]
    fn test_resolve_policy_case_insensitive() {
        assert_eq!(resolve_policy("UPDATE"), Some(ContainerPolicy::Update));
        assert_eq!(resolve_policy("Notify"), Some(ContainerPolicy::Notify));
        assert_eq!(resolve_policy("IGNORE"), Some(ContainerPolicy::Ignore));
    }

    #[test]
    fn test_resolve_policy_unrecognized() {
        assert_eq!(resolve_policy("banana"), None);
    }

    // --- parse_depends_on ---

    #[test]
    fn test_parse_depends_on_compose_label() {
        // Compose format: "svc:condition:required,..."
        let l = labels(&[("com.docker.compose.depends_on", "db:service_started:true,redis:service_healthy:false")]);
        assert_eq!(parse_depends_on(&l), vec!["db", "redis"]);
    }

    #[test]
    fn test_parse_depends_on_rawrr_label() {
        let l = labels(&[("rawrr.depends_on", "db, redis")]);
        assert_eq!(parse_depends_on(&l), vec!["db", "redis"]);
    }

    #[test]
    fn test_parse_depends_on_no_label() {
        assert!(parse_depends_on(&labels(&[])).is_empty());
    }

    #[test]
    fn test_parse_depends_on_compose_takes_precedence() {
        let l = labels(&[
            ("com.docker.compose.depends_on", "db:service_started:true"),
            ("rawrr.depends_on", "redis"),
        ]);
        assert_eq!(parse_depends_on(&l), vec!["db"]);
    }

    // --- topological_sort ---

    #[test]
    fn test_topological_sort_single() {
        let u = make_upgrade("app", vec![]);
        let order = topological_sort(&[&u]);
        assert_eq!(order, vec![0]);
    }

    #[test]
    fn test_topological_sort_chain() {
        // app depends on db; db has no deps — db (idx 1) must precede app (idx 0)
        let app = make_upgrade("app", vec!["db"]);
        let db = make_upgrade("db", vec![]);
        let order = topological_sort(&[&app, &db]);
        let db_pos = order.iter().position(|&i| i == 1).unwrap();
        let app_pos = order.iter().position(|&i| i == 0).unwrap();
        assert!(db_pos < app_pos, "db must start before app");
    }

    #[test]
    fn test_topological_sort_independent() {
        let a = make_upgrade("a", vec![]);
        let b = make_upgrade("b", vec![]);
        let order = topological_sort(&[&a, &b]);
        assert_eq!(order.len(), 2);
        assert!(order.contains(&0) && order.contains(&1));
    }

    #[test]
    fn test_topological_sort_cycle_includes_all() {
        let a = make_upgrade("a", vec!["b"]);
        let b = make_upgrade("b", vec!["a"]);
        let order = topological_sort(&[&a, &b]);
        assert_eq!(order.len(), 2, "cycle must not drop nodes");
    }

    // --- short_digest ---

    #[test]
    fn test_short_digest_with_prefix() {
        // "sha256:" = 7 chars; hash_start = 7; end = 19 → first 19 chars
        let digest = "sha256:abcdefghijklmnopqrstuvwxyz";
        assert_eq!(short_digest(digest), "sha256:abcdefghijkl");
    }

    #[test]
    fn test_short_digest_without_prefix() {
        let digest = "abcdefghijklmnopqrstuvwxyz";
        assert_eq!(short_digest(digest), "abcdefghijkl");
    }

    #[test]
    fn test_initial_wait_respects_startup_delay_and_interval() {
        // never polled (epoch): huge elapsed, only the startup delay applies
        assert_eq!(initial_wait_secs(30, 3600, 1_800_000_000, false), 30);
        // polled 3318s ago: wait out the remaining 3595-3318, which beats the 30s startup delay
        assert_eq!(initial_wait_secs(30, 3600, 3318, false), 277);
        // polled 3580s ago: remaining 15s is shorter than the startup delay
        assert_eq!(initial_wait_secs(30, 3600, 3580, false), 30);
        // last poll "in the future" (clock stepped back / foreign state file): don't stall on it
        assert_eq!(initial_wait_secs(30, 3600, -50, false), 30);
        assert_eq!(initial_wait_secs(30, 3600, -172_800, false), 30);
        // dry-run always polls after the startup delay
        assert_eq!(initial_wait_secs(30, 3600, 10, true), 30);
    }

    #[test]
    fn test_short_digest_short_input() {
        let digest = "sha256:abc";
        assert_eq!(short_digest(digest), digest);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("rawrr=debug".parse()?),
        )
        .init();
    
    // Load config
    let config = Config::from_env()?;
    
    // Create and run Rawrr
    let mut rawrr = Rawrr::new(config).await?;
    rawrr.run().await?;
    
    Ok(())
}
