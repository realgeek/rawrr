# Rawrr

A Rust-based Docker image update watcher that monitors your containers for new images and applies updates based on configurable policies. Think of it as a smarter, more flexible alternative to Diun or Watchtower with fine-grained control over when and how updates happen.

## Features

- **Configurable Release Delay**: Only upgrade images that have been released for at least X hours (default: 6 hours). This prevents chasing unstable releases.
- **Per-Container Update Policies**: Set the `rawrr.policy` label on each container:
  - `rawrr.policy=update` - Automatically pull and recreate on update
  - `rawrr.policy=notify` - Send notifications only, no auto-upgrade
  - `rawrr.policy=ignore` (or `false` / `off`) - Skip this container
  - Containers without the label are not monitored
- **Compose-Aware Upgrades**: Optionally upgrade compose-managed containers with `docker compose up`, so they are rebuilt from your compose file (network aliases, healthchecks and all)
- **Rollback Record**: Every upgrade logs the full previous image ID and repo digest before anything is touched
- **Configurable Renotify Interval**: For notify-only containers, control how often reminder notifications repeat (default: 24 hours) independently of the release delay
- **Smart Polling**: Respects registry API rate limits and tracks poll history to avoid throttling
- **Startup Delay**: Configurable minimum delay before first poll (useful in orchestrated environments). After a restart, rawrr also waits out the rest of the poll interval since the last recorded poll, so restarts neither trigger an early poll nor push the next one a full interval out
- **Flexible Notifications**: Support for both Gotify and ntfy with easy future expansion
- **State Tracking**: Remembers image digests and first-seen timestamps across restarts
- **Multi-Registry Support**: Works with Docker Hub, GitHub Container Registry, and generic OCI registries

## Why Rawrr?

- **Diun's limitations**: No per-image release age checking
- **Watchtower's limitations**: Limited control over update timing and policies
- **Rawrr's approach**: Combines the best of both worlds with:
  - Separate polling and decision phases
  - Registry-aware digest comparison
  - Per-service label-based policies
  - Proper rate limiting

## Installation

### Build from Source

```bash
git clone https://github.com/realgeek/rawrr.git
cd rawrr
cargo build --release
./target/release/rawrr
```

### Docker

A `Dockerfile` is included in the repository. It uses a multi-stage Alpine build, producing a small static binary with no OpenSSL dependency:

```bash
docker build -t rawrr:latest .
docker run --rm -v /var/run/docker.sock:/var/run/docker.sock rawrr:latest
```

## Configuration

All configuration is done via environment variables:

### Core Settings

| Variable | Default | Description |
|----------|---------|-------------|
| `RAWRR_STARTUP_DELAY_SECS` | `30` | Minimum seconds to wait before first poll. The actual wait is the longer of this and the time left in the poll interval since the last poll (a `last_poll_time` in the future is ignored) |
| `RAWRR_POLL_INTERVAL_SECS` | `3600` | Poll interval in seconds (1 hour) |
| `RAWRR_RELEASE_DELAY_HOURS` | `6` | Hours to wait before upgrading after release |
| `RAWRR_RENOTIFY_INTERVAL_HOURS` | `24` | Hours between repeat reminders for `rawrr.policy=notify` containers (after the release delay has passed). `0` = remind on every poll |
| `RAWRR_STATE_FILE` | `/var/lib/rawrr/state.json` | Path to state persistence file |
| `RAWRR_DRY_RUN` | `false` | List containers and their resolved policy, then stop without querying any registry |

### Docker Settings

| Variable | Default | Description |
|----------|---------|-------------|
| `DOCKER_HOST` | `unix:///var/run/docker.sock` | Docker daemon socket or TCP endpoint |

### Compose Mode

By default rawrr recreates containers through the Docker API from `docker inspect`
output. That copy is lossy: compose network aliases, healthchecks and other
compose-only settings are dropped. With compose mode on, containers created by
`docker compose up` are upgraded with `docker compose up` instead, so they are
rebuilt from the compose file exactly as you defined them. Containers without
compose labels still use the API path.

| Variable | Default | Description |
|----------|---------|-------------|
| `RAWRR_COMPOSE_UP` | `false` | Upgrade compose-managed containers with `docker compose up` |
| `RAWRR_COMPOSE_DRY_RUN` | `false` | Pass `--dry-run` to compose: images are pulled, containers are left alone, the upgrade is retried next poll |
| `RAWRR_COMPOSE_WAIT_TIMEOUT_SECS` | `180` | `--wait-timeout` for `docker compose up --wait` |

Per poll, rawrr pulls every due image first; a failed pull skips that container.
Then, per compose project, it runs `docker compose config --quiet` (if that fails,
nothing is touched) followed by one call naming every service being upgraded:

```
docker compose -p <project> --project-directory <dir> -f <file>... \
  up -d --no-build --pull never --wait --wait-timeout 180 <svc>...
```

There is no `--no-deps`: compose starts the named services in dependency order
and makes sure their dependencies are up. If a dependent must restart whenever a
dependency is recreated, declare it in compose with `depends_on: {svc: {restart: true}}`.

Requirements:

- The compose project directory must be mounted **at the same absolute path** as on
  the host. Compose resolves `.env` and relative paths inside the rawrr container,
  then hands those paths to the daemon, so they have to be real host paths.
- `~` expands to the rawrr container's `$HOME`, not yours. That is harmless in
  `build:` (skipped with `--no-build`, and not part of compose's config hash), but
  `~` in `volumes:` or `env_file:` would resolve to the wrong host path. Use
  absolute paths there, or set `HOME` on the rawrr service to match the host.
- The image pins the compose plugin with the `COMPOSE_VERSION` build arg. Keep it
  equal to the host's `docker compose version`; a different version can compute a
  different config hash and recreate unchanged services.
- `up` also applies any compose-file edits you have not applied yet to the
  services involved. Run `docker compose up -d` yourself before enabling this.

rawrr never upgrades its own container.

```yaml
  rawrr:
    environment:
      RAWRR_COMPOSE_UP: "true"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - /home/me/stack:/home/me/stack:ro
```

### Rollback

Before anything is pulled, every upgrade logs what the container was running:

```
INFO rawrr: dokuwiki: upgrading image=linuxserver/dokuwiki old_image_id=sha256:… old_repo_digest=linuxserver/dokuwiki@sha256:… new_digest=sha256:…
INFO rawrr: dokuwiki: pulled new_image_id=sha256:… new_repo_digest=linuxserver/dokuwiki@sha256:…
INFO rawrr: dokuwiki: upgraded image=linuxserver/dokuwiki old_image_id=sha256:… new_digest=sha256:…
INFO rawrr: dokuwiki: rollback: pin `image: linuxserver/dokuwiki@sha256:…`, or `docker tag sha256:… linuxserver/dokuwiki` while the old image is still on disk
```

`old_repo_digest` is `none` for images that were never pulled from a registry; the
old image ID still works until the image is pruned. Notifications only name the
service and image and don't include digests.

### Policy Label

| Variable | Default | Description |
|----------|---------|-------------|
| `RAWRR_LABEL_POLICY` | `rawrr.policy` | Name of the label holding each container's policy (`update`, `notify`, `ignore`) |

### Registry Credentials

| Variable | Default | Description |
|----------|---------|-------------|
| `RAWRR_REGISTRY_CREDENTIALS` | (none) | Comma-separated `registry=username:token` pairs, e.g. `docker.io=me:dckr_pat_x,ghcr.io=me:ghp_x` |

Anonymous access works, but Docker Hub rate-limits it. `docker.io` credentials also
cover images with no registry prefix; `ghcr.io` credentials also cover `lscr.io`.

### Rate Limiting

| Variable | Default | Description |
|----------|---------|-------------|
| `RAWRR_RATE_LIMIT_MAX_POLLS` | `100` | Max registry queries per window |
| `RAWRR_RATE_LIMIT_WINDOW_SECS` | `3600` | Rate limit window duration |

### Notification Settings

#### Gotify

```bash
RAWRR_NOTIFIER=gotify
RAWRR_GOTIFY_URL=http://gotify.example.com
RAWRR_GOTIFY_TOKEN=your-token-here
```

#### ntfy

```bash
RAWRR_NOTIFIER=ntfy
RAWRR_NTFY_URL=https://ntfy.sh  # Optional, defaults to https://ntfy.sh
RAWRR_NTFY_TOPIC=my-docker-updates
```

#### Disabled

```bash
RAWRR_NOTIFIER=""  # Or just omit it
```

Notifications carry the service and image name only:

- `ℹ️ <service> - Update Available` for `notify` containers
- `🐳 <service> - Update Applied` once an `update` container has been recreated
- `⚠️ <service> - Update Failed` with the error, when a pull or recreate fails

## Usage Examples

### Example 1: Basic Setup with Gotify

```yaml
services:
  rawrr:
    image: rawrr:latest
    environment:
      RAWRR_RELEASE_DELAY_HOURS: "6"
      RAWRR_POLL_INTERVAL_SECS: "3600"
      RAWRR_NOTIFIER: "gotify"
      RAWRR_GOTIFY_URL: "http://gotify:80"
      RAWRR_GOTIFY_TOKEN: "my-token"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
      - rawrr_state:/var/lib/rawrr

  nginx:
    image: nginx:latest
    labels:
      rawrr.policy: "update"  # Auto-update after 6 hours
    ports:
      - "80:80"
```

### Example 2: Conservative Approach (Notify Only)

```yaml
postgres:
  image: postgres:15
  labels:
    rawrr.policy: "notify"  # Only send notifications
  environment:
    POSTGRES_PASSWORD: "secret"
```

### Example 3: Aggressive Delay (24 hours)

```bash
RAWRR_RELEASE_DELAY_HOURS=24
RAWRR_POLL_INTERVAL_SECS=3600  # Still poll hourly
```

This polls hourly but only upgrades images released 24+ hours ago.

### Example 4: Daily Reminders for Notify-Only Containers

```yaml
postgres:
  image: postgres:15
  labels:
    rawrr.policy: "notify"
  environment:
    POSTGRES_PASSWORD: "secret"
```

```bash
RAWRR_RELEASE_DELAY_HOURS=6           # Wait 6 hours before the first reminder
RAWRR_RENOTIFY_INTERVAL_HOURS=24      # Then remind once a day until it's updated
```

### Example 5: ntfy Notifications

```yaml
services:
  rawrr:
    image: rawrr:latest
    environment:
      RAWRR_NOTIFIER: "ntfy"
      RAWRR_NTFY_TOPIC: "docker-updates"  # Visit https://ntfy.sh/docker-updates
      RAWRR_RELEASE_DELAY_HOURS: "6"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
      - rawrr_state:/var/lib/rawrr
```

## How It Works

### The Two-Phase Approach

1. **Polling Phase** (every `RAWRR_POLL_INTERVAL_SECS`):
   - Query registries for latest image digests
   - Store first-seen timestamp for new images
   - Update state file

2. **Decision Phase** (same as polling):
   - Check if image first-seen time > `RAWRR_RELEASE_DELAY_HOURS`
   - If yes and the container has `rawrr.policy=update`, trigger upgrade
   - If yes and the container has `rawrr.policy=notify`, send a reminder — repeating every `RAWRR_RENOTIFY_INTERVAL_HOURS` until the digest changes or the policy switches to `update`

### Example Timeline

```
10:00 - Poll: nginx:latest = sha256:abc123 (first seen)
        [Store first_seen = 10:00]
        
11:00 - Poll: nginx:latest = sha256:abc123 (same)
        [No upgrade yet, only 1 hour < 6 hours]

16:00 - Poll: nginx:latest = sha256:abc123 (same)
        [6 hours elapsed! Upgrade and restart if rawrr.policy=update]
        [Send notification]

17:00 - Poll: nginx:latest = sha256:def456 (new release)
        [Store first_seen = 17:00]
        [Upgrade only if it's still the latest at 23:00]
```

## State File Format

Rawrr persists state as JSON for transparency and debugging:

```json
{
  "last_poll_time": "2024-05-22T16:30:45.123456Z",
  "services": {
    "nginx-web": {
      "name": "nginx-web",
      "image": {
        "digest": "sha256:abc123...",
        "first_seen": "2024-05-22T10:00:00.000000Z",
        "last_checked": "2024-05-22T16:30:45.123456Z",
        "last_notified": "2024-05-22T16:30:45.123456Z"
      }
    },
    "postgres-db": {
      "name": "postgres-db",
      "image": {
        "digest": "sha256:def456...",
        "first_seen": "2024-05-22T12:00:00.000000Z",
        "last_checked": "2024-05-22T16:30:45.123456Z",
        "last_notified": null
      }
    }
  }
}
```

## Rate Limiting

Rawrr includes built-in rate limit protection to avoid hitting registry API limits:

- Default: 100 registry queries per hour
- Each container check = 1 query
- If limit reached, polling is skipped with a warning

Adjust via:

```bash
RAWRR_RATE_LIMIT_MAX_POLLS=200       # More aggressive
RAWRR_RATE_LIMIT_WINDOW_SECS=3600    # Different window
```

## Podman / Quadlet

Rawrr talks to Podman through its Docker-compatible API socket
(`DOCKER_HOST=unix:///run/podman/podman.sock`; if unset, `CONTAINER_HOST` is tried, then
that socket if it exists, then Docker's). Enable it with `systemctl enable --now podman.socket`.

Containers owned by a systemd unit (Quadlet sets `PODMAN_SYSTEMD_UNIT=<unit>` on them) are
never recreated through the API. After `RAWRR_RELEASE_DELAY_HOURS` has passed, rawrr pulls
the new image and runs `systemctl restart <unit>`. For `Notify=healthy` units that only
succeeds once the new container is healthy. If it fails, rawrr retags the previous image
back onto the image reference, restarts the unit again, and sends an UpdateFailed
notification. Set the policy with `Label=rawrr.policy=update|notify|ignore` in the `.container` file.

Run rawrr as a native root service, not in a container (see `contrib/rawrr.service`).

| Variable | Default | Description |
|----------|---------|-------------|
| `RAWRR_SYSTEMD_TIMEOUT_SECS` | `300` | Max wait for `systemctl restart` |
| `RAWRR_SYSTEMD_PREWARM_TIMEOUT_SECS` | `3600` | Before restarting a Quadlet unit whose container has a `UIDMap`, build the new image's remapped layers with a throwaway `podman create` while the old container still runs (0 = off) |
| `RAWRR_SYSTEMD_USER` | `false` | Use `systemctl --user` (rootless podman) |

## Troubleshooting

### "Rate limit exceeded"

Increase the interval or limit:
```bash
RAWRR_POLL_INTERVAL_SECS=7200  # Poll every 2 hours instead of 1
RAWRR_RATE_LIMIT_MAX_POLLS=200
```

### Notifications not sending

Check Gotify/ntfy connectivity:
```bash
# Test Gotify
curl -X POST http://gotify:80/message?token=TOKEN \
  -H "Content-Type: application/json" \
  -d '{"title":"Test","message":"Hello"}'

# Test ntfy
curl -d "Hello from Rawrr" https://ntfy.sh/my-topic
```

### State file not updating

Verify volume permissions:
```bash
ls -la /var/lib/rawrr/
```

## Future Enhancements

- [ ] Additional notifiers (Slack, PagerDuty, email)
- [ ] Webhook support for registries
- [ ] WebUI for monitoring and control
- [ ] Prometheus metrics export

## License

MIT
