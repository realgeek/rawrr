# AGENTS.md

Guidance for coding agents working in this repository.

## What This Is

Rawrr is a Rust daemon that watches Docker containers for image updates and applies them based on a per-container label policy. It compares registry digests rather than tags, and enforces a configurable release-age delay before acting so it doesn't chase unstable releases.

## Commands

```bash
cargo build                # debug build
cargo build --release      # release build
cargo run                  # run (reads .env if present)
cargo test                 # all tests
cargo test test_name       # single test by name (substring match)
cargo clippy               # lint
cargo fmt                  # format
docker build -t rawrr:latest --build-arg GIT_COMMIT_HASH=$(git rev-parse --short HEAD) .
```

Logging is controlled via `RUST_LOG`. The default directive is `rawrr=debug`:

```bash
RUST_LOG=rawrr=info cargo run
```

Copy `.env.example` to `.env` for local config; `Config::from_env` calls `dotenv::dotenv().ok()` at startup.

## Architecture

| File | Responsibility |
|------|----------------|
| `src/main.rs` | `Rawrr` struct, poll loop, upgrade orchestration, policy parsing, dependency sort |
| `src/config.rs` | Environment-driven `Config` and `NotifierConfig` (`Gotify`, `Ntfy`, `None`) |
| `src/docker.rs` | `DockerClient` (bollard): list/inspect containers, registry digest lookup with token cache, image pull, API-based recreate, `ImageIdentity` |
| `src/compose.rs` | Compose-mode upgrades: derive `ComposeProject` from container labels, build and run `docker compose` commands, detect rawrr's own container |
| `src/state.rs` | JSON state file: per-service digest, `first_seen`, `last_notified` |
| `src/notifier.rs` | Builds one per-poll summary (`summarize`) and sends it via Gotify/ntfy (service and image name only, no digests) |
| `src/systemd.rs` | Podman Quadlet upgrades: `PODMAN_SYSTEMD_UNIT` label → `systemctl restart <unit>`, retag + restart on failure |
| `src/rate_limiter.rs` | Sliding-window limit on polls |

Each poll cycle (`Rawrr::poll_and_upgrade`):

0. Startup (`run`): wait `initial_wait_secs` = max(`RAWRR_STARTUP_DELAY_SECS`, time left in the poll interval since `last_poll_time`) before the first poll. A `last_poll_time` in the future (clock stepped back, foreign state file) counts as "not recent".
1. Skip if inside the quiet period since `last_poll_time` (`0 <= elapsed < interval - 5s`), or if the rate limiter refuses.
2. List running containers. Policy comes from the `rawrr.policy` label (`update`, `notify`, `ignore`/`false`/`off`); containers without it are skipped.
3. For each, fetch the registry digest and update state. A new digest resets `first_seen`.
4. `should_upgrade` / `should_notify` gate on `RAWRR_RELEASE_DELAY_HOURS` since `first_seen` (and `RAWRR_RENOTIFY_INTERVAL_HOURS` for notify).
5. Compare against the running image's `ImageIdentity` (local image ID + every RepoDigest for the image's repository, `known_digests`); skip if the registry digest matches any of them. Multi-arch images carry both the platform manifest digest and the index digest (podman lists both; the registry reports the index digest), so comparing only one made rawrr re-pull and restart forever. Never upgrade rawrr's own container.
6. Notify-policy containers: log + notify.
7. Update-policy containers: log the old image ID/repo digest (rollback record), pull the new image (a failed pull drops the container from this round), then apply:
   - **Compose mode** (`RAWRR_COMPOSE_UP=true` and compose labels present): per project, `docker compose config --quiet`, then one `docker compose up -d --no-build --pull never --wait <svcs>`. No `--no-deps`, so compose orders services and brings up dependencies.
   - **Systemd mode** (container has `PODMAN_SYSTEMD_UNIT`): restart the unit; on failure retag the old image ID onto the image ref and restart again. Always wins over compose/API.
   - **API mode** (otherwise): inspect, stop/remove in reverse dependency order, recreate from the inspected config in dependency order. This drops compose-only settings such as network aliases and healthchecks.
8. `mark_upgraded` per container and queue Update / UpdateFailed / NotifyOnly entries. At the end of the poll, `flush_notifications` sends **one** summary message and marks notify-policy services notified only if it was delivered.

## Conventions

- Log full image IDs and digests at info level for anything that changes a container; keep them out of notifications.
- Never stop a container before everything needed to bring it back (spec, pulled image, valid compose config) is in hand.
- Keep pure logic (argument building, label parsing, digest selection) in plain functions with unit tests; Docker and process calls stay thin.
- The Docker image pins the compose plugin with the `COMPOSE_VERSION` build arg. It should match the host's `docker compose version`.
