use crate::error::{FogError, FogResult};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HealthCheckKind {
    Tcp,
    Http,
    /// Verifies a container/service from a docker compose file is running and
    /// (when the compose defines a healthcheck) reports "healthy".
    Docker,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HealthCheckConfig {
    pub kind: HealthCheckKind,
    /// For `tcp`/`http`: the address to check (e.g. `localhost:8080`).
    /// For `docker`: the compose service name to check.
    pub target: String,
    /// For `docker`: compose file to use, relative to the service `path`.
    /// Defaults to `docker-compose.yml`. Ignored by `tcp`/`http`.
    pub compose_file: Option<String>,
    pub interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    /// Fast cadence used until the first successful check (default 500ms).
    /// Once healthy, the steady `interval_ms` takes over. Mirrors Docker
    /// Compose's `start_interval`.
    pub start_interval_ms: Option<u64>,
    /// Grace window after the service starts during which failed checks report
    /// `starting` rather than `unhealthy` (default 0, disabled). Mirrors
    /// Docker Compose's `start_period`.
    pub start_period_ms: Option<u64>,
    /// Consecutive failed checks before the service is reported `unhealthy`
    /// (default 3). Damps flapping during slow starts.
    pub retries: Option<u32>,
}
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ThemeConfig {
    /// App background.
    pub bg: Option<String>,
    /// Raised surfaces (header, sidebar rail, status bar).
    pub surface: Option<String>,
    /// Selected/active row fill.
    pub surface_alt: Option<String>,
    /// Separators and popup borders.
    pub border: Option<String>,
    /// Primary text.
    pub text: Option<String>,
    /// Dimmed metadata and section labels.
    pub text_muted: Option<String>,
    /// Single UI accent.
    pub accent: Option<String>,
    pub proxy: Option<String>,
    pub terminal: Option<String>,
    pub stopped: Option<String>,
    pub highlight: Option<String>,
    pub status_200: Option<String>,
    pub status_300: Option<String>,
    pub status_400: Option<String>,
    pub status_500: Option<String>,
    pub scrollbar: Option<String>,
    /// Selected row fill (sidebar selection, menus).
    pub selection_bg: Option<String>,
    /// Text drawn on top of `selection_bg`.
    pub selection_fg: Option<String>,
    /// Panel titles embedded in borders.
    pub title: Option<String>,
    /// Keybar keycaps.
    pub key: Option<String>,
    /// Per-tab accent hues, assigned by tab order and cycled.
    pub tab_colors: Option<Vec<String>>,
}

/// Accepts either a single health check object or an array of health checks.
#[derive(Debug, Clone)]
pub enum HealthCheckSpec {
    Single(HealthCheckConfig),
    Multiple(Vec<HealthCheckConfig>),
}

impl<'de> Deserialize<'de> for HealthCheckSpec {
    /// Dispatches on the JSON shape instead of using `#[serde(untagged)]`.
    ///
    /// An untagged enum reports every failure as "data did not match any
    /// variant", which hides *which* key was wrong when a health check has a
    /// typo (`healt_check`). Since [`HealthCheckConfig`] rejects unknown fields,
    /// picking the variant up front keeps the inner error, and its field name,
    /// intact. A config is only ever JSON, so `serde_json::Value` is the right
    /// intermediate here.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.is_array() {
            serde_json::from_value(value)
                .map(Self::Multiple)
                .map_err(D::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::Single)
                .map_err(D::Error::custom)
        }
    }
}

/// A single native-to-Traefik route for a non-container service.
///
/// Explicit only: if you want `http://<branch>.acme` to reach a native
/// service on a random port, declare it here. `port` must be a `${ports.*}`
/// template (or literal port); `host` may contain `${branch}` / `${FOG_BRANCH}`
/// (DNS-safe slug, `/` → `-`) or `${branch_raw}` / `${FOG_BRANCH_RAW}` (raw).
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRouteConfig {
    /// Host rule, e.g. `"${branch}.acme"` or `"api.${branch}.acme"`.
    pub host: String,
    /// Service name this route points to (must exist in the script).
    pub service: String,
    /// Port template, e.g. `"${ports.api}"` or `"3000"`.
    pub port: String,
    /// Optional PathPrefix to combine with the host.
    pub path_prefix: Option<String>,
    /// Internal: when set, this route targets a declared `endpoint` of
    /// `service` (by name) rather than the service itself. Fog fills this in
    /// when flattening `service[].endpoint` into routes; users do not set
    /// it on top-level `native_routes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

/// One declared endpoint of a [`ConfigEntry`]: an endpoint the service
/// actually exposes.
///
/// A service usually exposes a single endpoint, so `endpoint` is optional
/// and omitting it preserves the existing behavior (the service itself is the
/// endpoint). A stack that exposes several endpoints — e.g. `docker compose up`
/// bringing up `web`, `api` and `db` — declares one entry per exposed service.
///
/// `host`/`port`/`path_prefix` may contain `${ports.*}` and
/// `${branch}`/`${FOG_BRANCH}` templates, exactly like [`NativeRouteConfig`].
/// A route is generated only for entries that set `host` (and a resolvable
/// `port`); the rest are display + health only. `port` is a host-published
/// port because generated routes target `host.docker.internal:<port>`.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct EndpointConfig {
    /// Display name for this endpoint (e.g. the compose service name).
    /// Must be unique within the owning service.
    pub name: String,
    /// Host rule to route to this endpoint (e.g. `"web.${branch}.acme"`).
    /// When omitted, no route is generated for this endpoint.
    pub host: Option<String>,
    /// Port template (e.g. `"${ports.web}"`) or literal host port.
    pub port: Option<String>,
    /// Optional PathPrefix to combine with `host`.
    pub path_prefix: Option<String>,
    /// Optional health check for this endpoint (single object or array),
    /// tracked independently of the parent service's health.
    pub health_check: Option<HealthCheckSpec>,
}

/// A single service entry in the config file.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ConfigEntry {
    /// Optional display name for the service tab.
    pub name: Option<String>,
    /// Path to the service's working directory.
    pub path: String,
    /// Shell command to start the service. May contain `${ports.*}` templates.
    pub cmd: String,
    /// Optional health check configuration (single object or array).
    pub health_check: Option<HealthCheckSpec>,
    /// Endpoints this service actually exposes. Omit for the common case of a
    /// single implicit endpoint; declare one entry per exposed service for a
    /// stack that exposes several (e.g. a docker compose project).
    #[serde(default)]
    pub endpoint: Option<Vec<EndpointConfig>>,
    /// Names of services this service depends on.
    pub depends_on: Option<Vec<String>>,
    /// Shell command to run when fog shuts down (e.g. "docker compose down").
    /// May contain `${ports.*}` templates.
    pub shutdown_cmd: Option<String>,
    /// Environment variables injected into the service process. Values may
    /// contain `${ports.*}` and `${branch}`/`${FOG_BRANCH}` (slug) or
    /// `${branch_raw}`/`${FOG_BRANCH_RAW}` (raw) templates.
    pub env: Option<HashMap<String, String>>,
    /// When another instance of the same project+script starts, this service's
    /// `shutdown_cmd` is skipped (and its live process handed over) instead of
    /// being torn down, so the resource can be reused across worktrees.
    ///
    /// Only honored when the script has `concurrent: false` (single-instance
    /// mode, which is the worktree-switch reclaim path).
    #[serde(default)]
    pub reuse: bool,
    /// Share this service between multiple concurrent instances of the script.
    /// Only honored when the script has `concurrent: true`: when another
    /// instance of the same project+script is already running and this
    /// service's `health_check` passes, the `cmd` is not re-run (the service
    /// is borrowed instead of duplicated), and it is torn down only when the
    /// last instance of the project+script exits.
    #[serde(default)]
    pub share: bool,
}

/// A route definition for the reverse proxy.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProxyRoute {
    /// The incoming path prefix to match against.
    /// Supports `*` wildcards (e.g. `/api/*` matches `/api/foo`).
    pub path: String,
    /// Optional host pattern to match against the `Host` header.
    /// Supports `*` wildcards (e.g. `custom.*` matches `custom.com`).
    /// If omitted, matches any host.
    pub host: Option<String>,
    /// The upstream URL to forward matching requests to.
    pub upstream: String,
    /// Whether this route should use WebSocket proxying.
    pub ws: Option<bool>,
}

/// Reverse proxy configuration.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfig {
    /// The port the reverse proxy listens on.
    pub port: u16,
    /// Optional host address to bind to (default: 127.0.0.1, loopback only).
    /// Remote access requires an explicit non-loopback host plus a
    /// `terminal.auth_token`, since the terminal gateway is served here too.
    pub host: Option<String>,
    /// The list of route definitions.
    pub routes: Vec<ProxyRoute>,
    /// Optional path to a TLS certificate file (PEM-encoded).
    pub tls_cert: Option<String>,
    /// Optional path to a TLS private key file (PEM-encoded, PKCS8).
    pub tls_key: Option<String>,
    /// Maximum number of log entries to retain (default: 1000).
    pub max_log_entries: Option<usize>,
}

/// Sidebar width configuration.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SidebarConfig {
    /// Minimum sidebar width in columns (default: 12).
    pub min_width: Option<u16>,
    /// Maximum sidebar width in columns (default: 30).
    pub max_width: Option<u16>,
}

fn default_dnsmasq_address() -> String {
    "127.0.0.1".to_string()
}

fn default_dnsmasq_port() -> u16 {
    53
}

/// Wildcard DNS routing set up through dnsmasq automatically on startup.
///
/// Each domain in `domains` is mapped so that `*.<domain>` resolves to
/// `address` (e.g. `["red-fox"]` with the default address makes
/// `main.red-fox`, `feature-x.red-fox`, ... resolve to `127.0.0.1`).
///
/// The port defaults to 53 (the DNS standard). On macOS the daemon is run as
/// a root LaunchDaemon (via `sudo brew services start`) so it can bind the
/// privileged port; the per-zone `/etc/resolver/<domain>` file then only
/// needs a plain `nameserver` line.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DnsmasqConfig {
    /// Domains to wildcard-map to `address`.
    #[serde(default)]
    pub domains: Vec<String>,
    /// Address that `*.<domain>` resolves to (default: 127.0.0.1).
    #[serde(default = "default_dnsmasq_address")]
    pub address: String,
    /// Port dnsmasq listens on (default: 53). Run as root on macOS so the
    /// privileged port can be bound.
    #[serde(default = "default_dnsmasq_port")]
    pub port: u16,
}

fn default_concurrent() -> bool {
    true
}

fn default_true() -> bool {
    true
}

/// Standalone service-directory index server config.
///
/// Controls whether starting this project also serves the index (service
/// directory + web UI + JSON API) on `port`. Default `enabled: true` so every
/// `fog <script>` brings the index up unless explicitly disabled per-project.
#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct IndexConfig {
    /// Whether to serve the index server when this project starts.
    /// Default `true`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Port the index server listens on (default 18080). Falls back to
    /// `router.index_port` for backward-compat when not set here.
    pub port: Option<u16>,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: None,
        }
    }
}

/// Hardening limits and authentication for the built-in terminal WebSocket
/// gateway (`/ws/terminal`).
///
/// These are safety valves for an endpoint that otherwise spawns an unbounded
/// number of PTYs (each a live shell): cap concurrent sessions per client IP,
/// cap the size of a single inbound frame, bound the idle timeout, and
/// optionally require a shared `auth_token` passed as a query parameter.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalConfig {
    /// Maximum number of concurrent terminal sessions per client IP (default
    /// `8`). Exceeding it returns `429 Too Many Requests`.
    pub max_sessions_per_ip: usize,
    /// Maximum size in bytes of a single inbound frame (default `65536`, 64
    /// KiB). Larger frames close the socket with code `1009`.
    pub max_message_bytes: usize,
    /// Session idle timeout in seconds (default `900`, i.e. 15 minutes).
    pub idle_timeout_secs: u64,
    /// Optional shared secret required via an `auth_token` query parameter.
    /// When set, a request without a matching token is rejected with `401`.
    pub auth_token: Option<String>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            max_sessions_per_ip: 8,
            max_message_bytes: 64 * 1024,
            idle_timeout_secs: 900,
            auth_token: None,
        }
    }
}

/// UI metadata for this project shown in the index web UI.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// Image URL (`http(s)://`) or `data:image/…` URI used as this project's
    /// icon on the index project list page. Falls back to the built-in icon
    /// when unset or when the scheme is not allowed.
    pub icon: Option<String>,
}

/// A named script: a full set of services and optional proxy configuration.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ScriptConfig {
    /// Optional list of service entries to manage.
    pub service: Option<Vec<ConfigEntry>>,
    /// Optional reverse proxy configuration.
    pub proxy: Option<ProxyConfig>,
    /// Optional hardening limits and auth for the terminal WebSocket gateway.
    /// Falls back to built-in defaults when absent.
    #[serde(default)]
    pub terminal: Option<TerminalConfig>,
    /// Allow multiple concurrent instances of this script in the same
    /// project+branch. When true (default), running the script again starts
    /// alongside existing instances instead of killing them; services flagged
    /// `share: true` are shared between those instances. When false, only one
    /// instance runs and a new run kills the previous one first (with
    /// `reuse: true` services handed over).
    #[serde(default = "default_concurrent")]
    pub concurrent: bool,
}

fn default_router_image() -> String {
    "traefik:v3".to_string()
}

fn default_router_network() -> String {
    "fog-router".to_string()
}

fn default_router_cert_dir() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/.config/fog/certs")
}

/// Optional HTTPS (TLS) settings for the central router.
///
/// When enabled, fog generates local CA certificates (via mkcert) for the
/// configured `dnsmasq` domains plus the router hostname and `localhost`, and
/// Traefik terminates TLS on `:443` (a `websecure` entrypoint) using them. Each
/// domain certificate covers `<domain>` and every hostname routed beneath it
/// (`<branch>.<domain>`); because browsers reject a wildcard whose suffix is a
/// single label (e.g. `*.shutterbooth`), single-label domains list exact
/// hostnames. Nested service subdomains also get `*.<service>.<domain>`. HTTP on
/// `:80` keeps working alongside HTTPS.
#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct RouterTlsConfig {
    /// Enable HTTPS termination on the central router (default: false).
    pub enabled: bool,
    /// Directory where wildcard certificates are stored (default:
    /// `~/.config/fog/certs`). Generated per-domain, idempotently.
    pub cert_dir: String,
}

impl Default for RouterTlsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cert_dir: default_router_cert_dir(),
        }
    }
}

/// Host-global reverse proxy (Traefik) setup applied automatically on startup.
///
/// This mirrors [`DnsmasqConfig`]: the router is a shared, host-level resource
/// that must exist exactly once across every project and branch, so fog manages
/// its lifecycle directly rather than letting each app's compose file run its
/// own instance (which would collide on the published port).
///
/// Apps opt into routing by placing Traefik container labels on their services
/// and attaching them to the shared network named by `shared_network`.
#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct RouterConfig {
    /// Traefik image to run (default: `traefik:v3`).
    pub image: String,
    /// Hostname for the Traefik dashboard (e.g. `router.red-fox`). The
    /// wildcard-DNS mapping must already cover it (via `dnsmasq.domains`).
    pub hostname: Option<String>,
    /// Host port on which the Traefik dashboard listens (default: 8080).
    pub dashboard_port: Option<u16>,
    /// Name of the external Docker network shared with app services.
    pub shared_network: String,
    /// Port the embedded service-directory index server listens on
    /// (default: 18080). Requests to the router with no matching app host are
    /// served the generated `index.html` from here.
    pub index_port: Option<u16>,
    /// Optional HTTPS (TLS) termination settings.
    pub tls: RouterTlsConfig,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            image: default_router_image(),
            hostname: None,
            dashboard_port: Some(8080),
            shared_network: default_router_network(),
            index_port: Some(18080),
            tls: RouterTlsConfig::default(),
        }
    }
}

/// Top-level application configuration loaded from `fog.json`.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Editor autocomplete pointer (`"$schema": "https://…/fog.schema.json"`).
    /// The README's agent onboarding and the docs both tell users to set it,
    /// so it has to be a known field even though fog never reads it.
    #[serde(default, rename = "$schema")]
    pub schema: Option<String>,
    /// Named scripts, each defining its own services and proxy.
    #[serde(default)]
    pub scripts: HashMap<String, ScriptConfig>,
    /// Allocatable ports for native services. Key is symbolic name,
    /// value 0 = random free port at instance start, 1-65535 = fixed.
    pub ports: Option<HashMap<String, u16>>,
    /// Explicit native-to-Traefik routes for non-container services.
    pub native_routes: Option<Vec<NativeRouteConfig>>,
    /// Maximum number of scrollback lines to retain per terminal (default: 2000).
    pub max_scrollback: Option<usize>,
    /// Optional sidebar width constraints.
    pub sidebar: Option<SidebarConfig>,
    /// Optional color theme overrides.
    pub theme: Option<ThemeConfig>,
    /// Optional dnsmasq wildcard-DNS setup applied automatically on startup.
    pub dnsmasq: Option<DnsmasqConfig>,
    /// Optional central reverse-proxy (Traefik) setup applied on startup.
    pub router: Option<RouterConfig>,
    /// Standalone index server (service directory + web UI). Controls whether
    /// starting this project serves the index. Default `enabled: true`.
    #[serde(default)]
    pub index: Option<IndexConfig>,
    /// Optional UI metadata for this project (e.g. the index list-page icon).
    pub project: Option<ProjectConfig>,
}

/// One problem found by [`Config::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    /// Dotted path into the config, e.g. `scripts.dev.service[2].depends_on`.
    pub path: String,
    /// Lowercase, actionable description of what is wrong.
    pub message: String,
}

impl std::fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl Config {
    /// Collects every problem fog can report before starting anything.
    ///
    /// Unknown keys are rejected at parse time; this covers the cross
    /// references serde cannot see: port names, service dependencies,
    /// `${...}` templates, endpoint/native-route ports, and `share`/`reuse`
    /// flags that cannot work without a health check. Every issue is collected
    /// rather than stopping at the first, because agent-written configs
    /// usually contain more than one mistake and one run per mistake is the
    /// slow path.
    pub fn validate(&self) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        self.validate_port_names(&mut issues);

        // Native routes are shared by every script, so they are checked once
        // against the local ports plus their own cross-instance references.
        let local_ports: crate::ports::PortMap = self.ports.clone().unwrap_or_default();
        let route_ports = port_map_with_external_refs(
            &local_ports,
            &ScriptConfig {
                service: None,
                proxy: None,
                terminal: None,
                concurrent: true,
            },
            self.native_routes.as_ref(),
            "native_routes",
            &mut issues,
        );
        for (i, route) in self.native_routes.iter().flatten().enumerate() {
            if let Err(message) = crate::ports::validate_native_routes(
                std::slice::from_ref(route),
                &route_ports,
                Some(VALIDATION_BRANCH),
            ) {
                issues.push(ConfigIssue {
                    path: format!("native_routes[{i}]"),
                    message: message.to_string(),
                });
            }
        }

        let mut script_names: Vec<&String> = self.scripts.keys().collect();
        script_names.sort();
        for name in script_names {
            validate_script(
                &self.scripts[name],
                &format!("scripts.{name}"),
                &local_ports,
                self.native_routes.as_ref(),
                &mut issues,
            );
        }
        issues
    }

    /// Port names are `ports.<name>` atoms, so `@` and `:` would make
    /// `${ports.api}` ambiguous with the cross-instance
    /// `${ports.api@repo:branch}` form. Same rule as `ports::allocate_ports`.
    fn validate_port_names(&self, issues: &mut Vec<ConfigIssue>) {
        let Some(ports) = &self.ports else { return };
        let mut names: Vec<&String> = ports.keys().collect();
        names.sort();
        for name in names {
            if name.contains('@') || name.contains(':') {
                issues.push(ConfigIssue {
                    path: format!("ports.{name}"),
                    message: format!(
                        "port name '{name}' must not contain '@' or ':' (reserved for cross-instance references like ${{ports.api@my-repo:main}})"
                    ),
                });
            }
        }
    }

    /// Whether this project should serve the index server when a script starts.
    /// Default `true` when `index` is absent or `enabled` is not set.
    pub fn should_serve_index(&self) -> bool {
        self.index.as_ref().map(|i| i.enabled).unwrap_or(true)
    }

    /// Effective index port for this project, preferring `index.port` then
    /// `router.index_port` then `18080`.
    pub fn index_port(&self) -> u16 {
        self.index
            .as_ref()
            .and_then(|i| i.port)
            .or_else(|| self.router.as_ref().and_then(|r| r.index_port))
            .unwrap_or(18080)
    }

    /// Shared network name for the index server, from `router.shared_network`
    /// or the default `fog-router`.
    pub fn index_network(&self) -> String {
        self.router
            .as_ref()
            .map(|r| r.shared_network.clone())
            .unwrap_or_else(default_router_network)
    }

    /// Effective should-serve for global + project: both must be true.
    /// Global config is `~/.config/fog/fog.json` (the fog config with themes).
    pub fn effective_should_serve_index(&self) -> bool {
        // Project-level check
        if !self.should_serve_index() {
            return false;
        }
        // Global fog config check (same schema, top-level `index` alongside `theme`)
        if let Some(global) = load_global_config()
            && !global.should_serve_index()
        {
            return false;
        }
        true
    }

    /// Effective index port, preferring project `index.port`, then project
    /// `router.index_port`, then global `index.port`/`router.index_port`, then 18080.
    pub fn effective_index_port(&self) -> u16 {
        if let Some(p) = self.index.as_ref().and_then(|i| i.port) {
            return p;
        }
        if let Some(p) = self.router.as_ref().and_then(|r| r.index_port) {
            return p;
        }
        if let Some(global) = load_global_config() {
            if let Some(p) = global.index.as_ref().and_then(|i| i.port) {
                return p;
            }
            if let Some(p) = global.router.as_ref().and_then(|r| r.index_port) {
                return p;
            }
        }
        18080
    }
}

/// Stand-in branch for static template checks: validation runs before fog knows
/// which worktree it will start in, so it only proves that `${branch}`-style
/// atoms exist, not what they expand to.
const VALIDATION_BRANCH: &str = "validation";

/// The name a service is known by: its explicit `name`, else its path's
/// basename. Mirrors the rule `runtime::resolve_dep_order` applies when it
/// resolves `depends_on`.
pub(crate) fn effective_name(entry: &ConfigEntry) -> String {
    entry.name.clone().unwrap_or_else(|| {
        Path::new(&entry.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    })
}

fn validate_script(
    script: &ScriptConfig,
    base: &str,
    local_ports: &crate::ports::PortMap,
    native_routes: Option<&Vec<NativeRouteConfig>>,
    issues: &mut Vec<ConfigIssue>,
) {
    let entries = script.service.as_deref().unwrap_or_default();
    validate_services(entries, base, issues);

    let port_map = port_map_with_external_refs(local_ports, script, native_routes, base, issues);
    validate_templates(entries, base, &port_map, issues);
    if let Err(message) =
        crate::ports::validate_endpoints(script, &port_map, Some(VALIDATION_BRANCH))
    {
        issues.push(ConfigIssue {
            path: base.to_string(),
            message: message.to_string(),
        });
    }
}

/// Checks one script's service list: empty commands, duplicate names, unknown
/// `depends_on` targets, dependency cycles, and `share`/`reuse` without a
/// health check.
fn validate_services(entries: &[ConfigEntry], base: &str, issues: &mut Vec<ConfigIssue>) {
    let names: Vec<String> = entries.iter().map(effective_name).collect();
    let known: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();

    let mut first_seen: HashMap<&str, usize> = HashMap::with_capacity(entries.len());
    for (i, name) in names.iter().enumerate() {
        if let Some(prev) = first_seen.get(name.as_str()) {
            issues.push(ConfigIssue {
                path: format!("{base}.service[{i}]"),
                message: format!("duplicate service name '{name}' (also service[{prev}])"),
            });
        } else {
            first_seen.insert(name.as_str(), i);
        }
    }

    for (i, entry) in entries.iter().enumerate() {
        let entry_base = format!("{base}.service[{i}]");
        if entry.cmd.trim().is_empty() {
            issues.push(ConfigIssue {
                path: format!("{entry_base}.cmd"),
                message: "cmd must not be empty".to_string(),
            });
        }
        for dep in entry.depends_on.iter().flatten() {
            if !known.contains(dep.as_str()) {
                issues.push(ConfigIssue {
                    path: format!("{entry_base}.depends_on"),
                    message: format!("service '{}' depends on unknown service '{dep}'", names[i]),
                });
            }
        }
        // A `share`d/`reuse`d resource is only borrowed when fog can verify it
        // is already up, which needs a health check (on the service or on one
        // of its endpoints).
        let has_health = entry.health_check.is_some()
            || entry
                .endpoint
                .iter()
                .flatten()
                .any(|endpoint| endpoint.health_check.is_some());
        for (flag, enabled) in [("share", entry.share), ("reuse", entry.reuse)] {
            if enabled && !has_health {
                issues.push(ConfigIssue {
                    path: format!("{entry_base}.{flag}"),
                    message: format!(
                        "{flag}: true needs a health_check; without one fog cannot tell whether the service is already up, so it starts the command again"
                    ),
                });
            }
        }
    }

    // `runtime::resolve_dep_order` is the only cycle detector: dependency order
    // must stay identical at run time, and a second implementation would drift.
    // Feed it a copy whose already-reported duplicate names and unknown edges
    // are normalized, so a cycle is still found in the same run.
    let mut graph = entries.to_vec();
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    for entry in &mut graph {
        let name = effective_name(entry);
        let count = occurrences.entry(name.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            entry.name = Some(format!("{name}#{}", *count));
        }
    }
    for entry in &mut graph {
        if let Some(deps) = entry.depends_on.take() {
            entry.depends_on = Some(
                deps.into_iter()
                    .filter(|dep| known.contains(dep.as_str()))
                    .collect(),
            );
        }
    }
    if let Err(message) = crate::runtime::resolve_dep_order(&graph) {
        issues.push(ConfigIssue {
            path: format!("{base}.service"),
            message: message.to_string(),
        });
    }
}

/// Checks `${...}` templates in a service's command, shutdown command and env
/// values. Resolution goes through `ports::resolve_template` so the accepted
/// atoms and the error text match the runtime, and through `ports::has_template`
/// so shell expansions like `${HOME}` are left to the shell.
fn validate_templates(
    entries: &[ConfigEntry],
    base: &str,
    port_map: &crate::ports::PortMap,
    issues: &mut Vec<ConfigIssue>,
) {
    for (i, entry) in entries.iter().enumerate() {
        let entry_base = format!("{base}.service[{i}]");
        resolve_template_issue(&entry.cmd, &format!("{entry_base}.cmd"), port_map, issues);
        if let Some(cmd) = &entry.shutdown_cmd {
            resolve_template_issue(cmd, &format!("{entry_base}.shutdown_cmd"), port_map, issues);
        }
        if let Some(env) = &entry.env {
            let mut keys: Vec<&String> = env.keys().collect();
            keys.sort();
            for key in keys {
                resolve_template_issue(
                    &env[key],
                    &format!("{entry_base}.env.{key}"),
                    port_map,
                    issues,
                );
            }
        }
    }
}

fn resolve_template_issue(
    value: &str,
    path: &str,
    port_map: &crate::ports::PortMap,
    issues: &mut Vec<ConfigIssue>,
) {
    if !crate::ports::has_template(value) {
        return;
    }
    if let Err(message) = crate::ports::resolve_template(value, port_map, Some(VALIDATION_BRANCH)) {
        issues.push(ConfigIssue {
            path: path.to_string(),
            message: message.to_string(),
        });
    }
}

/// Local ports plus a placeholder for every cross-instance
/// `ports.<name>@<repo>:<branch>` reference in `script`/`native_routes`.
/// Static checks only care that the reference parses and names something, so a
/// placeholder value is enough; a malformed reference is reported here.
fn port_map_with_external_refs(
    local_ports: &crate::ports::PortMap,
    script: &ScriptConfig,
    native_routes: Option<&Vec<NativeRouteConfig>>,
    path: &str,
    issues: &mut Vec<ConfigIssue>,
) -> crate::ports::PortMap {
    let mut map = local_ports.clone();
    match crate::ports::collect_external_port_refs(script, native_routes) {
        Ok(references) => {
            for reference in references {
                map.insert(reference.key(), 0);
            }
        }
        Err(message) => issues.push(ConfigIssue {
            path: path.to_string(),
            message: message.to_string(),
        }),
    }
    map
}

/// Loads the global fog config (`~/.config/fog/fog.json`, the one with `theme`
/// etc) if it exists. Used for host-wide overrides (`index`, `router`).
pub fn load_global_config() -> Option<Config> {
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return None;
    }
    let path = std::path::PathBuf::from(format!("{home}/.config/fog/fog.json"));
    if !path.is_file() {
        return None;
    }
    match load(&path) {
        Ok(config) => Some(config),
        Err(message) => {
            // Every caller treats the global file as best-effort, and it only
            // carries host-wide overrides (theme, index). An unknown key now
            // fails the whole parse, so say once why those overrides stopped
            // applying instead of silently falling back to the defaults.
            static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            if WARNED.set(()).is_ok() {
                eprintln!("warning: {message}; using the built-in defaults");
            }
            None
        }
    }
}

/// Loads and parses a config file, returning a [`FogError`] on failure.
pub fn load(path: &Path) -> FogResult<Config> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| FogError::new(format!("could not read config '{}': {}", path.display(), e)))?;
    serde_json::from_str(&contents)
        .map_err(|e| FogError::new(format!("invalid config '{}': {}", path.display(), e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_missing_file_errors() {
        let path =
            std::env::temp_dir().join(format!("fog-config-missing-{}.json", std::process::id()));
        let err = load(&path).unwrap_err().to_string();
        assert!(err.contains("could not read config"), "{err}");
    }

    #[test]
    fn test_load_invalid_json_errors() {
        let path =
            std::env::temp_dir().join(format!("fog-config-invalid-{}.json", std::process::id()));
        std::fs::write(&path, "{ not json").unwrap();
        let err = load(&path).unwrap_err().to_string();
        assert!(err.contains("invalid config"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_valid() {
        let path =
            std::env::temp_dir().join(format!("fog-config-valid-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"scripts":{"dev":{}}}"#).unwrap();
        let config = load(&path).unwrap();
        assert!(config.scripts.contains_key("dev"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_concurrent_defaults_to_true() {
        let path =
            std::env::temp_dir().join(format!("fog-config-concurrent-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"scripts":{"dev":{}}}"#).unwrap();
        let config = load(&path).unwrap();
        assert!(
            config.scripts["dev"].concurrent,
            "scripts default to concurrent (multiple runs allowed)"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_concurrent_opt_out() {
        let path = std::env::temp_dir().join(format!(
            "fog-config-concurrent-false-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, r#"{"scripts":{"dev":{"concurrent":false}}}"#).unwrap();
        let config = load(&path).unwrap();
        assert!(!config.scripts["dev"].concurrent);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_share_defaults_to_false() {
        let path =
            std::env::temp_dir().join(format!("fog-config-share-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"scripts":{"dev":{"service":[{"path":".","cmd":"true"}]}}}"#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        let entries = config.scripts["dev"].service.as_ref().unwrap();
        assert!(!entries[0].share, "share defaults to false");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_share_enabled() {
        let path =
            std::env::temp_dir().join(format!("fog-config-share-true-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"scripts":{"dev":{"service":[{"path":".","cmd":"true","share":true}]}}}"#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        let entries = config.scripts["dev"].service.as_ref().unwrap();
        assert!(entries[0].share);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_endpoint_absent_defaults_to_none() {
        let path =
            std::env::temp_dir().join(format!("fog-config-sub-none-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"scripts":{"dev":{"service":[{"path":".","cmd":"true"}]}}}"#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        let entries = config.scripts["dev"].service.as_ref().unwrap();
        assert!(entries[0].endpoint.is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_endpoint_parses_fields() {
        let path =
            std::env::temp_dir().join(format!("fog-config-sub-parses-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"scripts":{"dev":{"service":[{"path":".","cmd":"docker compose up -d","endpoint":[
                {"name":"web","host":"web.${branch}.acme","port":"${ports.web}","path_prefix":"/app",
                 "health_check":{"kind":"tcp","target":"localhost:${ports.web}"}},
                {"name":"db","port":"${ports.db}"}
            ]}]}}}"#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        let subs = config.scripts["dev"].service.as_ref().unwrap()[0]
            .endpoint
            .as_ref()
            .unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].name, "web");
        assert_eq!(subs[0].host.as_deref(), Some("web.${branch}.acme"));
        assert_eq!(subs[0].path_prefix.as_deref(), Some("/app"));
        assert!(subs[0].health_check.is_some());
        assert_eq!(subs[1].name, "db");
        assert!(subs[1].host.is_none());
        assert!(subs[1].port.is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_project_icon() {
        let path =
            std::env::temp_dir().join(format!("fog-config-icon-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"scripts":{},"project":{"icon":"https://example.com/logo.png"}}"#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        let project = config.project.expect("project section present");
        assert_eq!(
            project.icon.as_deref(),
            Some("https://example.com/logo.png")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_project_icon_absent() {
        let path =
            std::env::temp_dir().join(format!("fog-config-icon-none-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"scripts":{}}"#).unwrap();
        let config = load(&path).unwrap();
        assert!(config.project.is_none(), "project section is optional");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_dnsmasq_config() {
        let path =
            std::env::temp_dir().join(format!("fog-config-dnsmasq-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"scripts":{},"dnsmasq":{"domains":["red-fox","dev"],"address":"127.0.0.1"}}"#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        let d = config.dnsmasq.expect("dnsmasq section present");
        assert_eq!(d.domains, vec!["red-fox", "dev"]);
        assert_eq!(d.address, "127.0.0.1");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_dnsmasq_config_defaults() {
        let path = std::env::temp_dir().join(format!(
            "fog-config-dnsmasq-defaults-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, r#"{"scripts":{},"dnsmasq":{"domains":["red-fox"]}}"#).unwrap();
        let config = load(&path).unwrap();
        let d = config.dnsmasq.expect("dnsmasq section present");
        assert_eq!(d.domains, vec!["red-fox"]);
        assert_eq!(d.address, "127.0.0.1", "address defaults to loopback");
        assert_eq!(
            d.port, 53,
            "port defaults to 53 (DNS standard; root daemon on macOS)"
        );
        let _ = std::fs::remove_file(&path);
    }
}
