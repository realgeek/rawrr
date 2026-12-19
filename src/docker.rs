use anyhow::{anyhow, Result};
use bollard::container::ListContainersOptions;
use bollard::Docker;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{debug, info};

/// Everything needed to recreate a container, captured before it is stopped.
#[derive(Clone)]
pub struct ContainerSpec {
    pub name: String,
    config: bollard::container::Config<String>,
    extra_networks: Vec<String>,
}

/// Identifies a local image precisely enough to roll back to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageIdentity {
    /// Local image ID (`sha256:…` of the image config). The old image keeps this
    /// ID on disk after an upgrade until it is pruned.
    pub image_id: String,
    /// Matching RepoDigests entry, e.g. `linuxserver/dokuwiki@sha256:…`. None for
    /// images that were built locally or never pulled from a registry.
    pub repo_digest: Option<String>,
    /// Every `sha256:…` the local image is known by for this repository. A multi-arch
    /// image carries both the index digest (what the registry reports in
    /// Docker-Content-Digest) and the platform manifest digest, and podman lists both.
    pub known_digests: Vec<String>,
}

impl ImageIdentity {
    /// True if `digest` (as reported by the registry) is any digest this image is known by.
    pub fn has_digest(&self, digest: &str) -> bool {
        self.digest() == Some(digest) || self.known_digests.iter().any(|d| d == digest)
    }

    /// The `sha256:…` part of `repo_digest`, comparable with registry digests.
    pub fn digest(&self) -> Option<&str> {
        self.repo_digest.as_deref().and_then(|d| d.split_once('@')).map(|(_, d)| d)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    pub names: Vec<String>,
    pub image: String,
    pub image_id: String,
    pub labels: HashMap<String, String>,
}

// Keyed by "realm|service|scope". Docker Hub scopes anonymous tokens to the
// specific repository requested, so a token for repo A is rejected for repo B.
struct TokenCache(Mutex<HashMap<String, (String, Instant)>>);

impl TokenCache {
    fn new() -> Self {
        TokenCache(Mutex::new(HashMap::new()))
    }

    fn get(&self, key: &str) -> Option<String> {
        let cache = self.0.lock().unwrap();
        cache.get(key).and_then(|(token, expires_at)| {
            if Instant::now() < *expires_at {
                Some(token.clone())
            } else {
                None
            }
        })
    }

    fn set(&self, key: String, token: String, ttl: Duration) {
        let mut cache = self.0.lock().unwrap();
        cache.insert(key, (token, Instant::now() + ttl));
    }

    fn evict(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }
}

pub struct DockerClient {
    docker: Docker,
    client: reqwest::Client,
    token_cache: TokenCache,
    credentials: HashMap<String, (String, String)>,
}

impl DockerClient {
    pub fn new(docker_host: &str, credentials: HashMap<String, (String, String)>) -> Result<Self> {
        let docker = if docker_host.starts_with("unix://") {
            let path = docker_host.strip_prefix("unix://").unwrap_or("/var/run/docker.sock");
            Docker::connect_with_socket(path, 120, bollard::API_DEFAULT_VERSION)?
        } else {
            Docker::connect_with_http(docker_host, 120, bollard::API_DEFAULT_VERSION)?
        };
        Ok(DockerClient {
            docker,
            client: reqwest::Client::new(),
            token_cache: TokenCache::new(),
            credentials,
        })
    }

    pub async fn list_containers(&self) -> Result<Vec<Container>> {
        let summaries = self
            .docker
            .list_containers(Some(ListContainersOptions::<String> {
                all: false,
                ..Default::default()
            }))
            .await?;

        Ok(summaries
            .into_iter()
            .map(|c| Container {
                id: c.id.unwrap_or_default(),
                names: c.names.unwrap_or_default(),
                image: c.image.unwrap_or_default(),
                image_id: c.image_id.unwrap_or_default(),
                labels: c.labels.unwrap_or_default(),
            })
            .collect())
    }

    pub async fn inspect_container(&self, container_id: &str) -> Result<Container> {
        let info = self.docker.inspect_container(container_id, None).await?;
        let config = info.config.unwrap_or_default();
        Ok(Container {
            id: info.id.unwrap_or_default(),
            names: info.name.map(|n| vec![n]).unwrap_or_default(),
            image: config.image.unwrap_or_default(),
            image_id: info.image.unwrap_or_default(),
            labels: config.labels.unwrap_or_default(),
        })
    }

    pub async fn get_image_digest(&self, image_ref: &str) -> Result<String> {
        debug!("Getting image digest for: {}", image_ref);
        let (registry, repository, tag) = parse_image_ref(image_ref)?;

        let url = match registry.as_str() {
            "docker.io" | "" => {
                format!("https://registry-1.docker.io/v2/{}/manifests/{}", repository, tag)
            }
            _ => format!("https://{}/v2/{}/manifests/{}", registry, repository, tag),
        };

        self.fetch_manifest_digest(&url, &registry).await
    }

    // Accepts all OCI and Docker manifest types so multi-platform image indexes
    // (application/vnd.oci.image.index.v1+json) are returned alongside single-arch
    // manifests. Registries like lscr.io return 404 if you request only the
    // single-arch type for an image that is stored as an index.
    async fn fetch_manifest_digest(&self, url: &str, registry: &str) -> Result<String> {
        let response = self
            .client
            .head(url)
            .header("Accept", ACCEPT_MANIFESTS)
            .send()
            .await?;

        let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            let www_auth = response
                .headers()
                .get("WWW-Authenticate")
                .and_then(|h| h.to_str().ok())
                .map(|s| s.to_string())
                .ok_or_else(|| anyhow!("401 with no WWW-Authenticate header"))?;

            let (realm, service, scope) = parse_www_authenticate(&www_auth)
                .ok_or_else(|| anyhow!("Could not parse WWW-Authenticate: {}", www_auth))?;

            // Look up credentials by the image's registry hostname first, then
            // fall back to the auth service name. The fallback handles cases like
            // lscr.io whose WWW-Authenticate points to ghcr.io as the service,
            // so a single ghcr.io credential covers both registries.
            let creds = self
                .credentials
                .get(registry)
                .or_else(|| self.credentials.get(&service))
                .map(|(u, p)| (u.as_str(), p.as_str()));

            let cache_key = format!("{}|{}|{}", realm, service, scope);

            let token = match self.token_cache.get(&cache_key) {
                Some(t) => {
                    debug!("Using cached token for {}", realm);
                    t
                }
                None => {
                    let (t, ttl) =
                        fetch_bearer_token(&self.client, &realm, &service, &scope, creds).await?;
                    debug!(
                        "Fetched new token for {} (TTL: {}s, authed: {})",
                        realm,
                        ttl.as_secs(),
                        creds.is_some()
                    );
                    self.token_cache.set(cache_key.clone(), t.clone(), ttl);
                    t
                }
            };

            let retry = self
                .client
                .head(url)
                .header("Accept", ACCEPT_MANIFESTS)
                .header("Authorization", format!("Bearer {}", token))
                .send()
                .await?;

            // Evict on 401 so the next poll fetches a fresh token rather than
            // retrying with a stale one indefinitely.
            if retry.status() == reqwest::StatusCode::UNAUTHORIZED {
                self.token_cache.evict(&cache_key);
            }

            retry
        } else {
            response
        };

        if !response.status().is_success() {
            return Err(anyhow!("Registry request failed: {}", response.status()));
        }

        response
            .headers()
            .get("Docker-Content-Digest")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("No Docker-Content-Digest header in response"))
    }

    /// Returns the local image ID plus the RepoDigests entry (`repo@sha256:…`) that
    /// belongs to `image_ref`'s repository. The digest part of that entry is the same
    /// value the registry returns in Docker-Content-Digest, so it can be compared
    /// directly with `get_image_digest`; the full entry is a pullable rollback ref.
    pub async fn get_local_image_identity(
        &self,
        image_id_or_ref: &str,
        image_ref: &str,
    ) -> Result<ImageIdentity> {
        let info = self.docker.inspect_image(image_id_or_ref).await?;
        let repo_digests = info.repo_digests.unwrap_or_default();
        Ok(ImageIdentity {
            image_id: info.id.unwrap_or_else(|| image_id_or_ref.to_string()),
            repo_digest: select_repo_digest(&repo_digests, image_ref),
            known_digests: select_digests(&repo_digests, image_ref),
        })
    }

    pub async fn pull_image(&self, image: &str) -> Result<()> {
        use bollard::image::CreateImageOptions;

        let (registry, _, _) = parse_image_ref(image)?;
        let auth = self.credentials.get(&registry).map(|(username, password)| {
            bollard::auth::DockerCredentials {
                username: Some(username.clone()),
                password: Some(password.clone()),
                serveraddress: Some(registry.clone()),
                ..Default::default()
            }
        });

        let (from_image, tag) = match image.rfind(':') {
            Some(i) => (&image[..i], &image[i + 1..]),
            None => (image, "latest"),
        };

        info!("Pulling image {}", image);
        let mut stream = self.docker.create_image(
            Some(CreateImageOptions { from_image, tag, ..Default::default() }),
            None,
            auth,
        );
        while let Some(result) = stream.next().await {
            result?;
        }
        Ok(())
    }

    /// Points `image_ref` (e.g. `repo/app:tag`) at the local image `image_id`.
    /// Used to roll a systemd-managed container back to the image it was running,
    /// since its unit resolves the image by tag on every start.
    pub async fn tag_image(&self, image_id: &str, image_ref: &str) -> Result<()> {
        use bollard::image::TagImageOptions;
        if image_ref.contains('@') {
            return Err(anyhow!("{} is pinned by digest, nothing to retag", image_ref));
        }
        let repo = strip_tag(image_ref);
        let tag = image_ref[repo.len()..].trim_start_matches(':');
        let tag = if tag.is_empty() { "latest" } else { tag };
        self.docker
            .tag_image(image_id, Some(TagImageOptions { repo, tag }))
            .await?;
        Ok(())
    }

    /// Inspects a running container and captures everything needed to recreate it.
    /// Must be called before the container is stopped.
    pub async fn inspect_for_recreate(&self, container_id: &str) -> Result<ContainerSpec> {
        use bollard::container::Config;

        let info = self.docker.inspect_container(container_id, None).await?;
        let name = info
            .name
            .as_deref()
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();

        let cc = info
            .config
            .clone()
            .ok_or_else(|| anyhow!("No config in inspect response for {}", name))?;

        let primary_network = info
            .host_config
            .as_ref()
            .and_then(|hc| hc.network_mode.clone())
            .unwrap_or_else(|| "bridge".to_string());

        let extra_networks: Vec<String> = info
            .network_settings
            .as_ref()
            .and_then(|ns| ns.networks.as_ref())
            .map(|nets| {
                nets.keys()
                    .filter(|n| {
                        !matches!(n.as_str(), "bridge" | "host" | "none")
                            && **n != primary_network
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let config = Config {
            hostname: cc.hostname,
            domainname: cc.domainname,
            user: cc.user,
            attach_stdin: cc.attach_stdin,
            attach_stdout: cc.attach_stdout,
            attach_stderr: cc.attach_stderr,
            exposed_ports: cc.exposed_ports,
            tty: cc.tty,
            open_stdin: cc.open_stdin,
            stdin_once: cc.stdin_once,
            env: cc.env,
            cmd: cc.cmd,
            image: cc.image,
            volumes: cc.volumes,
            working_dir: cc.working_dir,
            entrypoint: cc.entrypoint,
            labels: cc.labels,
            stop_signal: cc.stop_signal,
            stop_timeout: cc.stop_timeout,
            host_config: info.host_config,
            ..Default::default()
        };

        Ok(ContainerSpec { name, config, extra_networks })
    }

    pub async fn stop_and_remove(&self, container_id: &str, name: &str) -> Result<()> {
        use bollard::container::{RemoveContainerOptions, StopContainerOptions};

        info!("Stopping container {}", name);
        self.docker
            .stop_container(container_id, Some(StopContainerOptions { t: 10 }))
            .await?;

        info!("Removing container {}", name);
        self.docker
            .remove_container(
                container_id,
                Some(RemoveContainerOptions { force: false, v: false, link: false }),
            )
            .await?;

        Ok(())
    }

    pub async fn create_and_start(&self, spec: &ContainerSpec) -> Result<()> {
        use bollard::container::CreateContainerOptions;
        use bollard::models::EndpointSettings;
        use bollard::network::ConnectNetworkOptions;

        info!("Creating container {}", spec.name);
        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions::<String> {
                    name: spec.name.clone(),
                    platform: None,
                }),
                spec.config.clone(),
            )
            .await?;

        for network_name in &spec.extra_networks {
            info!("Connecting {} to network {}", spec.name, network_name);
            self.docker
                .connect_network(
                    network_name,
                    ConnectNetworkOptions::<String> {
                        container: created.id.clone(),
                        endpoint_config: EndpointSettings::default(),
                    },
                )
                .await?;
        }

        info!("Starting container {}", spec.name);
        self.docker
            .start_container::<String>(&created.id, None)
            .await?;

        Ok(())
    }

    pub async fn recreate_container(&self, container_id: &str) -> Result<()> {
        let spec = self.inspect_for_recreate(container_id).await?;
        self.stop_and_remove(container_id, &spec.name).await?;
        self.create_and_start(&spec).await
    }
}

const ACCEPT_MANIFESTS: &str = concat!(
    "application/vnd.oci.image.index.v1+json,",
    "application/vnd.oci.image.manifest.v1+json,",
    "application/vnd.docker.distribution.manifest.list.v2+json,",
    "application/vnd.docker.distribution.manifest.v2+json"
);

async fn fetch_bearer_token(
    client: &reqwest::Client,
    realm: &str,
    service: &str,
    scope: &str,
    credentials: Option<(&str, &str)>,
) -> Result<(String, Duration)> {
    let mut url = reqwest::Url::parse(realm)?;
    {
        let mut q = url.query_pairs_mut();
        if !service.is_empty() {
            q.append_pair("service", service);
        }
        if !scope.is_empty() {
            q.append_pair("scope", scope);
        }
    }

    let request = client.get(url);
    let request = match credentials {
        Some((username, password)) => request.basic_auth(username, Some(password)),
        None => request,
    };
    let body: serde_json::Value = request.send().await?.json().await?;

    let token = body
        .get("token")
        .or_else(|| body.get("access_token"))
        .and_then(|t| t.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("No token field in auth response"))?;

    // Subtract 30s from the registry's stated TTL as a clock-skew buffer.
    // Default to 270s (4.5 min) if expires_in is absent.
    let ttl = body
        .get("expires_in")
        .and_then(|e| e.as_u64())
        .map(|secs| Duration::from_secs(secs.saturating_sub(30)))
        .unwrap_or(Duration::from_secs(270));

    Ok((token, ttl))
}

fn parse_www_authenticate(header: &str) -> Option<(String, String, String)> {
    let params = header.strip_prefix("Bearer ")?;
    let realm = extract_quoted_param(params, "realm")?;
    let service = extract_quoted_param(params, "service").unwrap_or_default();
    let scope = extract_quoted_param(params, "scope").unwrap_or_default();
    Some((realm, service, scope))
}

fn extract_quoted_param(params: &str, key: &str) -> Option<String> {
    let needle = format!("{}=\"", key);
    let start = params.find(&needle)? + needle.len();
    let rest = &params[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Picks the RepoDigests entry whose repository matches `image_ref`. Falls back to
/// the first entry if none match (e.g. the image was pulled under another name).
pub(crate) fn select_repo_digest(repo_digests: &[String], image_ref: &str) -> Option<String> {
    let want = repo_key(strip_tag(image_ref));
    repo_digests
        .iter()
        .find(|d| d.split_once('@').map(|(name, _)| repo_key(name) == want).unwrap_or(false))
        .or_else(|| repo_digests.first())
        .cloned()
}

/// All `sha256:…` digests in `repo_digests` that belong to `image_ref`'s repository.
pub(crate) fn select_digests(repo_digests: &[String], image_ref: &str) -> Vec<String> {
    let want = repo_key(strip_tag(image_ref));
    repo_digests
        .iter()
        .filter_map(|d| d.split_once('@'))
        .filter(|(name, _)| repo_key(name) == want)
        .map(|(_, digest)| digest.to_string())
        .collect()
}

/// Normalised (registry, repository) for a reference with no tag or digest.
fn repo_key(name: &str) -> Option<(String, String)> {
    // A dummy tag keeps parse_image_ref from mistaking a registry port for a tag.
    parse_image_ref(&format!("{}:x", name)).ok().map(|(r, repo, _)| (r, repo))
}

/// Removes a trailing `:tag` and/or `@digest`, leaving any `host:port/` prefix intact.
fn strip_tag(image_ref: &str) -> &str {
    let no_digest = image_ref.split('@').next().unwrap_or(image_ref);
    match no_digest.rfind(':') {
        Some(i) if !no_digest[i..].contains('/') => &no_digest[..i],
        _ => no_digest,
    }
}

fn parse_image_ref(image: &str) -> Result<(String, String, String)> {
    let (name, tag) = if let Some(at) = image.rfind(':') {
        let (n, t) = image.split_at(at);
        (n, t.trim_start_matches(':').to_string())
    } else {
        (image, "latest".to_string())
    };

    let (registry, repo) = if let Some(slash) = name.find('/') {
        let (reg, r) = name.split_at(slash);
        if reg.contains('.') || reg.contains(':') {
            (reg.to_string(), r.trim_start_matches('/').to_string())
        } else {
            ("docker.io".to_string(), name.to_string())
        }
    } else {
        ("docker.io".to_string(), format!("library/{}", name))
    };

    Ok((registry, repo, tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_docker_hub_default() {
        let (reg, repo, tag) = parse_image_ref("nginx").unwrap();
        assert_eq!(reg, "docker.io");
        assert_eq!(repo, "library/nginx");
        assert_eq!(tag, "latest");
    }

    #[test]
    fn test_parse_docker_hub_with_tag() {
        let (reg, repo, tag) = parse_image_ref("nginx:1.25").unwrap();
        assert_eq!(reg, "docker.io");
        assert_eq!(repo, "library/nginx");
        assert_eq!(tag, "1.25");
    }

    #[test]
    fn test_parse_docker_hub_with_namespace() {
        let (reg, repo, tag) = parse_image_ref("myorg/myapp:v1.2.3").unwrap();
        assert_eq!(reg, "docker.io");
        assert_eq!(repo, "myorg/myapp");
        assert_eq!(tag, "v1.2.3");
    }

    #[test]
    fn test_parse_ghcr() {
        let (reg, repo, tag) = parse_image_ref("ghcr.io/myorg/myapp:latest").unwrap();
        assert_eq!(reg, "ghcr.io");
        assert_eq!(repo, "myorg/myapp");
        assert_eq!(tag, "latest");
    }

    #[test]
    fn test_parse_www_authenticate() {
        let header = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#;
        let (realm, service, scope) = parse_www_authenticate(header).unwrap();
        assert_eq!(realm, "https://auth.docker.io/token");
        assert_eq!(service, "registry.docker.io");
        assert_eq!(scope, "repository:library/nginx:pull");
    }

    #[test]
    fn test_parse_image_ref_registry_with_port() {
        let (reg, repo, tag) = parse_image_ref("myregistry.example.com:5000/myapp:v2").unwrap();
        assert_eq!(reg, "myregistry.example.com:5000");
        assert_eq!(repo, "myapp");
        assert_eq!(tag, "v2");
    }

    #[test]
    fn test_parse_image_ref_user_scoped_no_registry() {
        // "myorg/myapp" — first segment has no dot/colon, so it's docker.io
        let (reg, repo, tag) = parse_image_ref("myorg/myapp").unwrap();
        assert_eq!(reg, "docker.io");
        assert_eq!(repo, "myorg/myapp");
        assert_eq!(tag, "latest");
    }

    #[test]
    fn test_parse_image_ref_implicit_latest() {
        let (_, _, tag) = parse_image_ref("nginx").unwrap();
        assert_eq!(tag, "latest");
    }

    #[test]
    fn test_parse_www_authenticate_missing_scope() {
        let header = r#"Bearer realm="https://auth.example.com/token",service="registry.example.com""#;
        let (realm, service, scope) = parse_www_authenticate(header).unwrap();
        assert_eq!(realm, "https://auth.example.com/token");
        assert_eq!(service, "registry.example.com");
        assert_eq!(scope, "");
    }

    #[test]
    fn test_parse_www_authenticate_not_bearer() {
        let header = r#"Basic realm="example""#;
        assert!(parse_www_authenticate(header).is_none());
    }

    #[test]
    fn test_extract_quoted_param_present() {
        let params = r#"realm="https://example.com",service="svc""#;
        assert_eq!(
            extract_quoted_param(params, "realm"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            extract_quoted_param(params, "service"),
            Some("svc".to_string())
        );
    }

    #[test]
    fn test_strip_tag() {
        assert_eq!(strip_tag("nginx"), "nginx");
        assert_eq!(strip_tag("nginx:1.25"), "nginx");
        assert_eq!(strip_tag("reg.example.com:5000/app"), "reg.example.com:5000/app");
        assert_eq!(strip_tag("reg.example.com:5000/app:v2"), "reg.example.com:5000/app");
        assert_eq!(strip_tag("nginx@sha256:abc"), "nginx");
    }

    #[test]
    fn test_select_repo_digest_matches_repository() {
        let digests = vec![
            "otherorg/fork@sha256:111".to_string(),
            "linuxserver/dokuwiki@sha256:222".to_string(),
        ];
        assert_eq!(
            select_repo_digest(&digests, "linuxserver/dokuwiki").as_deref(),
            Some("linuxserver/dokuwiki@sha256:222")
        );
    }

    #[test]
    fn test_select_repo_digest_normalises_docker_hub() {
        // Container image "docker.io/authelia/authelia:4" vs RepoDigest without registry
        let digests = vec!["authelia/authelia@sha256:333".to_string()];
        assert_eq!(
            select_repo_digest(&digests, "docker.io/authelia/authelia:4").as_deref(),
            Some("authelia/authelia@sha256:333")
        );
        // Official image: "nginx" == "library/nginx"
        let digests = vec!["nginx@sha256:444".to_string()];
        assert!(select_repo_digest(&digests, "docker.io/library/nginx:latest").is_some());
    }

    #[test]
    fn test_select_repo_digest_falls_back_to_first() {
        let digests = vec!["a/b@sha256:555".to_string()];
        assert_eq!(select_repo_digest(&digests, "c/d:1").as_deref(), Some("a/b@sha256:555"));
    }

    #[test]
    fn test_tag_split() {
        let r = "reg.example.com:5000/app:v2";
        assert_eq!(&r[strip_tag(r).len()..], ":v2");
        assert_eq!(&"nginx"[strip_tag("nginx").len()..], "");
    }

    #[test]
    fn test_has_digest_matches_index_and_manifest() {
        // podman lists both the platform manifest and the index digest for a multi-arch pull;
        // the registry reports the index digest.
        let digests = vec![
            "ghcr.io/o/app@sha256:aaa".to_string(),
            "ghcr.io/o/app@sha256:bbb".to_string(),
        ];
        let id = ImageIdentity {
            image_id: "sha256:img".into(),
            repo_digest: select_repo_digest(&digests, "ghcr.io/o/app:2.11"),
            known_digests: select_digests(&digests, "ghcr.io/o/app:2.11"),
        };
        assert_eq!(id.digest(), Some("sha256:aaa"));
        assert!(id.has_digest("sha256:bbb"));
        assert!(!id.has_digest("sha256:ccc"));
    }

    #[test]
    fn test_select_repo_digest_empty() {
        assert!(select_repo_digest(&[], "nginx").is_none());
    }

    #[test]
    fn test_image_identity_digest() {
        let id = ImageIdentity {
            known_digests: vec![],
            image_id: "sha256:id".into(),
            repo_digest: Some("nginx@sha256:abc".into()),
        };
        assert_eq!(id.digest(), Some("sha256:abc"));
        assert_eq!(ImageIdentity::default().digest(), None);
    }

    #[test]
    fn test_extract_quoted_param_absent() {
        let params = r#"realm="https://example.com""#;
        assert_eq!(extract_quoted_param(params, "scope"), None);
    }
}
