//! `/api/*` JSON handlers: services, status, health, config.

use std::path::PathBuf;

use hyper::Response;

use crate::service_state::ServiceState;

use super::{
    FogInstance, IndexEntry, RespBody, discover_compose_containers_filtered_scoped,
    discover_fog_instances, json_response, parse_query, project_icons,
    project_name_from_common_dir,
};

/// Builds a reachable URL for a service entry: HTTP services use
/// `{scheme}://{hostname}/`; raw-TCP services exposed via `fog.expose` use
/// `http://{hostname}:{raw_port}/`.
pub(super) fn entry_url(e: &IndexEntry) -> String {
    if e.port.is_empty() {
        match &e.raw_port {
            Some(rp) => format!("http://{}:{}/", e.hostname, rp),
            None => format!("http://{}/", e.hostname),
        }
    } else {
        let scheme = if e.tls { "https" } else { "http" };
        format!("{scheme}://{}/", e.hostname)
    }
}

/// One declared endpoint (endpoint) of an [`ApiService`].
#[derive(serde::Serialize, Clone)]
pub(super) struct ApiEndpoint {
    /// Endpoint display name.
    name: String,
    /// Externally reachable URL for this endpoint, empty when it declares no
    /// routable `host`.
    url: String,
    /// Host-published port, empty when not declared.
    port: String,
    /// Optional PathPrefix the route combines with the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    path_prefix: Option<String>,
    /// Per-endpoint health state (`healthy`/`unhealthy`/...).
    health: String,
}

/// A single service as reported by `GET /api/services`.
#[derive(serde::Serialize, Clone)]
pub(super) struct ApiService {
    project: String,
    worktree: String,
    service: String,
    /// Docker container name (e.g. `redfox-main-api-1`). `/logs/stream`
    /// streams a container's logs by this name, so the picker must pass it
    /// rather than the compose service name. Native services carry the
    /// pseudo-name `fog-<pid>-<name>`, which `/logs/stream` resolves back to
    /// the owning instance (see `pid`).
    container: String,
    /// `running` for a live container or service; `stopped` for a fog instance
    /// service that is not running right now. Docker discovery only sees live
    /// containers, so rows derived from it are always `running`. Serialized by
    /// its wire name.
    status: ServiceState,
    url: String,
    ports: Vec<String>,
    health: String,
    /// Fog PID for native (non-docker) services. When present, logs are
    /// streamed via `?pid=<pid>&service=<name>` (fog IPC) instead of docker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    /// Optional project icon (image URL or data URI) from the owning project's
    /// `fog.json` (`project.icon`). Omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    /// Declared endpoint endpoints of this service. Omitted when the
    /// service exposes a single implicit endpoint (the common case).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    endpoints: Vec<ApiEndpoint>,
}

/// Converts a discovered [`IndexEntry`] into its JSON shape. Discovery only sees
/// running containers, so `status` is `running`; per-service `health` is not
/// available from docker here (it is reported by fog instances via `/api/health`).
pub(super) fn api_service_from(e: IndexEntry) -> ApiService {
    let url = entry_url(&e);
    let ports = e.published;
    ApiService {
        project: e.project,
        worktree: e.worktree,
        service: e.service,
        container: e.container,
        status: ServiceState::Running,
        url,
        ports,
        health: ServiceState::Unknown.as_str().to_string(),
        pid: None,
        icon: None,
        endpoints: Vec::new(),
    }
}

/// Builds the declared endpoint list for one instance service.
///
/// Resolves each tagged endpoint route's host/port into a URL. When a
/// endpoint declares no route, the matching docker-discovered entry (matched
/// by project/worktree/name) supplies its URL and published ports — so a
/// compose service that routes itself via Traefik labels (or exposes raw TCP
/// via `fog.expose`) keeps its link after being nested under the parent.
///
/// Health comes from the instance's per-endpoint reading when it is known,
/// otherwise from the parent service's health (a endpoint without its own
/// `health_check` inherits the parent's).
fn api_endpoints_for(
    inst: &FogInstance,
    service: &str,
    docker: &[ApiService],
    project: &str,
    worktree: &str,
) -> Vec<ApiEndpoint> {
    let svc_status = inst.services.iter().find(|s| s.name == service);
    let parent_health = svc_status
        .map(|s| s.health.clone())
        .unwrap_or_else(|| ServiceState::Unknown.as_str().to_string());
    let mut out = Vec::new();
    for route in &inst.native_routes {
        let Some(endpoint_name) = route.endpoint.as_deref() else {
            continue;
        };
        if route.service != service {
            continue;
        }
        // Resolve host/port templates with this instance's PortMap+branch. A
        // endpoint may declare neither (display + health only): url/port
        // stay empty.
        let host = crate::ports::resolve_template(&route.host, &inst.ports, inst.branch.as_deref())
            .map(|h| crate::ports::sanitize_hostname(&h))
            .unwrap_or_default();
        let mut port =
            crate::ports::resolve_template(&route.port, &inst.ports, inst.branch.as_deref())
                .unwrap_or_default();
        let mut url = if host.is_empty() {
            String::new()
        } else {
            format!("https://{}/", host)
        };
        // No fog-generated route: inherit the matching docker entry's URL/ports
        // (e.g. a compose service already routed by its own Traefik labels).
        // Prefer an exact worktree match; fall back to the sole entry for this
        // project+service (covers branch-agnostic/shared compose projects).
        if url.is_empty() {
            let matches: Vec<&ApiService> = docker
                .iter()
                .filter(|d| d.project.eq_ignore_ascii_case(project) && d.service == endpoint_name)
                .collect();
            let chosen = matches
                .iter()
                .find(|d| d.worktree == worktree)
                .copied()
                .or_else(|| (matches.len() == 1).then(|| matches[0]));
            if let Some(d) = chosen {
                url = d.url.clone();
                if port.is_empty() && !d.ports.is_empty() {
                    port = d.ports.join(", ");
                }
            }
        }
        let health = svc_status
            .and_then(|s| s.endpoints.iter().find(|ss| ss.name == endpoint_name))
            .map(|ss| ss.health.clone())
            .filter(|h| ServiceState::parse(h) != Some(ServiceState::Unknown))
            .unwrap_or_else(|| parent_health.clone());
        out.push(ApiEndpoint {
            name: endpoint_name.to_string(),
            url,
            port,
            path_prefix: route.path_prefix.clone(),
            health,
        });
    }
    out
}

/// Derives the `(project, worktree)` display group for an instance.
///
/// `project` keeps its original case; callers that compare against docker rows
/// lowercase it themselves. `worktree` is the branch sanitized down to a single
/// DNS label (`sanitize_hostname(...).split('.').next()`).
fn instance_group(inst: &FogInstance) -> (String, String) {
    let project = inst
        .project
        .as_deref()
        .map(project_name_from_common_dir)
        .unwrap_or_else(|| inst.script.clone());
    let raw_worktree = inst.branch.clone().unwrap_or_else(|| "default".to_string());
    let worktree = crate::ports::sanitize_hostname(&raw_worktree)
        .split('.')
        .next()
        .unwrap_or("default")
        .to_string();
    (project, worktree)
}

/// Declared-endpoint keys: `(project, worktree, endpoint)` for exact matches and
/// `(project, endpoint)` for branch-agnostic compose projects grouped as `shared`.
type DeclaredEndpoints = (
    std::collections::HashSet<(String, String, String)>,
    std::collections::HashSet<(String, String)>,
);

/// Collects the declared-endpoint keys for every instance, lowercasing the
/// project so it matches docker-derived `ApiService.project`.
fn declared_endpoint_keys(instances: &[FogInstance]) -> DeclaredEndpoints {
    let mut exact = std::collections::HashSet::new();
    let mut shared = std::collections::HashSet::new();
    for inst in instances {
        let (project, worktree) = instance_group(inst);
        let project = project.to_lowercase();
        for route in &inst.native_routes {
            if let Some(sub) = &route.endpoint {
                exact.insert((project.clone(), worktree.clone(), sub.clone()));
                shared.insert((project.clone(), sub.clone()));
            }
        }
    }
    (exact, shared)
}

/// Suppresses docker rows whose `(project, worktree, service)` is a declared
/// endpoint: those are nested under their parent instead of appearing as
/// separate top-level rows. A branch-agnostic compose project (e.g. a bare
/// `gems-infra` with no branch suffix) is grouped by docker under the `shared`
/// worktree even though its owning instance reports a real branch; for those,
/// match on project+service alone so they are still nested.
fn suppress_declared_docker(
    all_docker: &[ApiService],
    keys: &DeclaredEndpoints,
) -> Vec<ApiService> {
    let (exact, shared) = keys;
    all_docker
        .iter()
        .filter(|e| {
            let proj = e.project.to_lowercase();
            let exact_match =
                exact.contains(&(proj.clone(), e.worktree.clone(), e.service.clone()));
            let shared_match =
                e.worktree == "shared" && shared.contains(&(proj, e.service.clone()));
            !(exact_match || shared_match)
        })
        .cloned()
        .collect()
}

/// Adds top-level rows for an instance's native routes. Endpoint routes are
/// skipped here — they are nested under their parent by
/// [`attach_declared_endpoints`].
///
/// Routes of a stopped service are listed too: the row keeps the fog `pid`, so
/// the UI keeps addressing the service's captured log over IPC instead of
/// falling back to a docker container that was never created.
fn synthesize_native_routes(
    list: &mut Vec<ApiService>,
    inst: &FogInstance,
    project: &str,
    worktree: &str,
) {
    // Build a map of service name -> health for quick lookup.
    let health_map: std::collections::HashMap<&str, &str> = inst
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.health.as_str()))
        .collect();
    for route in &inst.native_routes {
        // Endpoint routes are nested under their parent (below), never listed
        // as separate top-level services.
        if route.endpoint.is_some() {
            continue;
        }
        let Some(svc_status) = inst.services.iter().find(|s| s.name == route.service) else {
            continue;
        };
        // Resolve host and port templates with this instance's PortMap+branch.
        let host = match crate::ports::resolve_template(
            &route.host,
            &inst.ports,
            inst.branch.as_deref(),
        ) {
            Ok(h) => crate::ports::sanitize_hostname(&h),
            Err(_) => continue,
        };
        let port_str = match crate::ports::resolve_template(
            &route.port,
            &inst.ports,
            inst.branch.as_deref(),
        ) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let port: u16 = match port_str.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        // Native routes are always TLS-enabled (see router.rs), so use https.
        let url = format!("https://{}/", host);
        let health = health_map
            .get(route.service.as_str())
            .copied()
            .unwrap_or(ServiceState::Unknown.as_str());
        // Avoid duplicating a docker entry that already covers this host, but
        // keep one row per live instance: two concurrent instances in the same
        // worktree each own their own port for the same service name.
        if list.iter().any(|e| {
            e.service == route.service
                && e.worktree == worktree
                && e.project == project
                && (e.pid.is_none() || e.pid == Some(inst.pid))
        }) {
            continue;
        }
        list.push(ApiService {
            project: project.to_string(),
            worktree: worktree.to_string(),
            service: route.service.clone(),
            container: format!("fog-{}-{}", inst.pid, route.service),
            status: ServiceState::from_running(svc_status.running),
            url,
            ports: vec![format!("0.0.0.0:{}->{}/tcp", port, port)],
            health: health.to_string(),
            pid: Some(inst.pid),
            icon: None,
            endpoints: Vec::new(),
        });
    }
}

/// Attaches declared endpoints to their parent service's entry, creating the
/// parent entry when docker/native discovery did not list it (e.g. a
/// compose-stack launcher that is not itself a container). Also adds native
/// services that have no native route so they still appear in the directory.
///
/// Services that are not running are listed as well (with `status` `stopped`),
/// so a stopped service keeps its fog `pid`: the UI can still show its captured
/// log instead of asking docker for a `fog-<pid>-<name>` container.
fn attach_declared_endpoints(
    list: &mut Vec<ApiService>,
    inst: &FogInstance,
    project: &str,
    worktree: &str,
    all_docker: &[ApiService],
    docker_entries: &[IndexEntry],
) {
    for svc in &inst.services {
        let status = ServiceState::from_running(svc.running);
        let subs = api_endpoints_for(inst, &svc.name, all_docker, project, worktree);
        if !subs.is_empty() {
            // Endpoints belong to the instance that declared them. Prefer its
            // own row; a pid-less docker row is shared and may also carry them.
            let pos = list
                .iter()
                .position(|e| {
                    e.service == svc.name
                        && e.worktree == worktree
                        && e.project == project
                        && e.pid == Some(inst.pid)
                })
                .or_else(|| {
                    list.iter().position(|e| {
                        e.service == svc.name
                            && e.worktree == worktree
                            && e.project == project
                            && e.pid.is_none()
                    })
                });
            if let Some(i) = pos {
                if list[i].endpoints.is_empty() {
                    list[i].endpoints = subs;
                }
            } else {
                list.push(ApiService {
                    project: project.to_string(),
                    worktree: worktree.to_string(),
                    service: svc.name.clone(),
                    container: format!("fog-{}-{}", inst.pid, svc.name),
                    status,
                    url: String::new(),
                    ports: Vec::new(),
                    health: svc.health.clone(),
                    pid: Some(inst.pid),
                    icon: None,
                    endpoints: subs,
                });
            }
            continue;
        }
        // Native services with a route are already listed above.
        if inst.native_routes.iter().any(|r| r.service == svc.name) {
            continue;
        }
        // Show native services not already listed for this instance.
        let already = list.iter().any(|e| {
            e.service == svc.name
                && e.worktree == worktree
                && e.project == project
                && (e.pid.is_none() || e.pid == Some(inst.pid))
        });
        if already {
            continue;
        }
        // A running service that docker already reported is listed by docker,
        // not here.
        let is_docker = docker_entries
            .iter()
            .any(|e| e.service == svc.name && e.worktree == worktree);
        if is_docker {
            continue;
        }
        list.push(ApiService {
            project: project.to_string(),
            worktree: worktree.to_string(),
            service: svc.name.clone(),
            container: format!("fog-{}-{}", inst.pid, svc.name),
            status,
            url: String::new(),
            ports: Vec::new(),
            health: svc.health.clone(),
            pid: Some(inst.pid),
            icon: None,
            endpoints: Vec::new(),
        });
    }
}

/// `GET /api/services`: every live compose service as JSON, so the SPA logs
/// picker can stream logs from any container. Native (non-docker) services
/// started via `ports` + `native_routes` are synthesized from fog instances so
/// they appear alongside docker services in the Services UI — including when
/// they are stopped, so a stopped service keeps its `pid` and the UI never has
/// to address it as a docker container.
///
/// Query `?withInternal=1` (or `?internal=1`) opts into non-Traefik compose
/// services (e.g. `postgres`) so the logs picker can still see them. Default
/// is Traefik-only (`fog.expose` or `traefik.http.routers.*`) to avoid
/// unrelated `docker ps` entries like a stray `mongodb`.
pub(super) fn api_services_with_query(_network: &str, query: Option<&str>) -> Response<RespBody> {
    let with_internal = query
        .map(parse_query)
        .map(|m| {
            m.get("withInternal")
                .or_else(|| m.get("with_internal"))
                .or_else(|| m.get("internal"))
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        })
        .unwrap_or(false);
    // Collect running fog roots once and reuse for docker filtering and native synthesis.
    let instances = discover_fog_instances();
    let icons = project_icons(&instances);
    let allowed_roots: std::collections::HashSet<PathBuf> = instances
        .iter()
        .filter_map(|i| i.config_dir.as_deref().map(PathBuf::from))
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect();
    let docker_entries = discover_compose_containers_filtered_scoped(with_internal, &allowed_roots);
    // Every docker-discovered service, before suppression. Used both for the
    // top-level list and to let a declared endpoint inherit the URL/ports of
    // a matching compose service that manages its own routing.
    let all_docker: Vec<ApiService> = docker_entries
        .iter()
        .cloned()
        .map(api_service_from)
        .collect();
    let declared = declared_endpoint_keys(&instances);
    let mut list = suppress_declared_docker(&all_docker, &declared);
    for inst in &instances {
        let (project, worktree) = instance_group(inst);
        synthesize_native_routes(&mut list, inst, &project, &worktree);
        attach_declared_endpoints(
            &mut list,
            inst,
            &project,
            &worktree,
            &all_docker,
            &docker_entries,
        );
    }
    // Attach each project's configured icon (if any) to every service in it, so
    // the Services UI can group and show it once per project card.
    for svc in &mut list {
        if svc.icon.is_none() {
            svc.icon = icons.get(&svc.project).cloned();
        }
    }
    json_response(&list)
}

/// One declared port of a running instance, with its provenance.
#[derive(serde::Serialize)]
struct ApiPort {
    /// Symbolic name (or cross-instance reference) from the port map.
    name: String,
    /// Host port assigned to this instance.
    port: u16,
    /// Whether a shared (`share`/`reuse`) service references this port.
    shared: bool,
    /// Whether the name is a cross-instance `${ports.x@repo:branch}` ref.
    external: bool,
    /// Services whose cmd/env/health check reference this port.
    services: Vec<String>,
}

/// One running fog instance as reported by `GET /api/status`.
#[derive(serde::Serialize)]
struct ApiInstance {
    pid: u32,
    script: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    services: Vec<crate::ipc::ServiceStatus>,
    /// Every port the instance declared, including adopted shared ports and
    /// cross-instance references.
    ports: Vec<ApiPort>,
    /// Persistent warnings for the instance; omitted when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

/// Classifies an instance's allocated ports for the script page: shared
/// resources, cross-instance references, and the services that use each port.
///
/// Local ports sort alphabetically before external references so the common
/// per-instance names stay easy to scan.
fn instance_ports(inst: &FogInstance) -> Vec<ApiPort> {
    let mut ports: Vec<ApiPort> = inst
        .ports
        .iter()
        .map(|(name, port)| {
            let external = name.contains('@');
            let mut services: Vec<String> = inst
                .services
                .iter()
                .filter(|s| s.port_names.iter().any(|n| n == name))
                .map(|s| s.name.clone())
                .collect();
            services.sort();
            services.dedup();
            ApiPort {
                name: name.clone(),
                port: *port,
                shared: !external
                    && inst
                        .services
                        .iter()
                        .any(|s| s.shared && s.port_names.iter().any(|n| n == name)),
                external,
                services,
            }
        })
        .collect();
    ports.sort_by(|a, b| {
        a.external
            .cmp(&b.external)
            .then_with(|| a.name.cmp(&b.name))
    });
    ports
}

/// `GET /api/status`: running fog instances (pid, script, service statuses).
pub(super) fn api_status() -> Response<RespBody> {
    let list: Vec<ApiInstance> = discover_fog_instances()
        .into_iter()
        .map(|i| {
            let ports = instance_ports(&i);
            ApiInstance {
                pid: i.pid,
                script: i.script,
                project: i.project.map(|p| project_name_from_common_dir(&p)),
                branch: i.branch,
                services: i.services,
                ports,
                warnings: i.warnings,
            }
        })
        .collect();
    json_response(&serde_json::json!({ "instances": list }))
}

/// `GET /api/health`: per-service health across running fog instances.
pub(super) fn api_health() -> Response<RespBody> {
    let mut health = Vec::new();
    for inst in discover_fog_instances() {
        let proj = inst.project.as_deref().map(project_name_from_common_dir);
        for svc in inst.services.into_iter().filter(|svc| !svc.skipped) {
            health.push(serde_json::json!({
                "pid": inst.pid,
                "script": inst.script,
                "project": proj,
                "branch": inst.branch,
                "service": svc.name,
                "running": svc.running,
                "health": svc.health,
            }));
        }
    }
    json_response(&serde_json::json!({ "health": health }))
}

/// `GET /api/config`: a summary of the loaded fog configuration.
pub(super) fn api_config() -> Response<RespBody> {
    let cfg = load_runtime_config();
    let mut script_names: Vec<&String> = cfg.scripts.keys().collect();
    script_names.sort();
    json_response(&serde_json::json!({
        "config": {
            "scripts": script_names,
            "max_scrollback": cfg.max_scrollback,
            "sidebar": cfg.sidebar.as_ref().map(|s| serde_json::json!({
                "min_width": s.min_width,
                "max_width": s.max_width,
            })),
            "theme": cfg.theme.is_some(),
            "dnsmasq": cfg.dnsmasq.as_ref().map(|d| serde_json::json!({
                "domains": d.domains,
                "address": d.address,
                "port": d.port,
            })),
            "router": cfg.router.as_ref().map(|r| serde_json::json!({
                "shared_network": r.shared_network,
                "index_port": r.index_port,
                "tls_enabled": r.tls.enabled,
            })),
        }
    }))
}

/// Loads the fog config for the `/api/config` and `/api/scripts` endpoints,
/// best-effort: tries `FOG_CONFIG_PATH`, then `./fog.json`, then
/// `~/.config/fog/fog.json`. Returns an empty config when none is readable.
pub fn load_runtime_config() -> crate::config::Config {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        std::env::var("FOG_CONFIG_PATH")
            .ok()
            .map(std::path::PathBuf::from),
        Some(std::path::PathBuf::from("fog.json")),
        (!home.is_empty())
            .then(|| std::path::PathBuf::from(format!("{home}/.config/fog/fog.json"))),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.is_file()
            && let Ok(cfg) = crate::config::load(&candidate)
        {
            return cfg;
        }
    }
    crate::config::Config {
        schema: None,
        scripts: std::collections::HashMap::new(),
        ports: None,
        native_routes: None,
        max_scrollback: None,
        sidebar: None,
        theme: None,
        dnsmasq: None,
        router: None,
        index: None,
        project: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{FogInstance, attach_declared_endpoints, instance_ports, synthesize_native_routes};
    use crate::ipc::{NativeRouteInfo, ServiceStatus};

    fn instance(services: Vec<ServiceStatus>, routes: Vec<NativeRouteInfo>) -> FogInstance {
        FogInstance {
            pid: 4321,
            script: "dev".to_string(),
            services,
            config_dir: None,
            project: Some("red-fox".to_string()),
            branch: Some("feat-x".to_string()),
            ports: crate::ipc::PortMap::new(),
            native_routes: routes,
            warnings: Vec::new(),
        }
    }

    fn svc(name: &str, running: bool) -> ServiceStatus {
        ServiceStatus {
            name: name.to_string(),
            running,
            health: "unknown".to_string(),
            endpoints: Vec::new(),
            shutdown_cmd: None,
            shared: false,
            port_names: Vec::new(),
            skipped: false,
        }
    }

    #[test]
    fn stopped_service_without_a_route_stays_listed() {
        let inst = instance(vec![svc("frontend", false)], Vec::new());
        let mut list = Vec::new();
        synthesize_native_routes(&mut list, &inst, "red-fox", "feat-x");
        attach_declared_endpoints(&mut list, &inst, "red-fox", "feat-x", &[], &[]);

        assert_eq!(list.len(), 1);
        assert_eq!(list[0].service, "frontend");
        assert_eq!(list[0].status.as_str(), "stopped");
        assert_eq!(list[0].pid, Some(4321));
        assert_eq!(list[0].container, "fog-4321-frontend");
    }

    #[test]
    fn stopped_service_keeps_its_declared_endpoints() {
        let inst = instance(
            vec![svc("frontend", false)],
            vec![NativeRouteInfo {
                host: String::new(),
                service: "frontend".to_string(),
                port: String::new(),
                path_prefix: None,
                endpoint: Some("web".to_string()),
            }],
        );
        let mut list = Vec::new();
        synthesize_native_routes(&mut list, &inst, "red-fox", "feat-x");
        attach_declared_endpoints(&mut list, &inst, "red-fox", "feat-x", &[], &[]);

        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status.as_str(), "stopped");
        assert_eq!(list[0].pid, Some(4321));
        assert_eq!(list[0].endpoints.len(), 1);
        assert_eq!(list[0].endpoints[0].name, "web");
    }

    #[test]
    fn stopped_routed_service_is_listed_by_its_route() {
        let mut inst = instance(
            vec![svc("api", false)],
            vec![NativeRouteInfo {
                host: "${branch}.red-fox".to_string(),
                service: "api".to_string(),
                port: "${ports.api}".to_string(),
                path_prefix: None,
                endpoint: None,
            }],
        );
        inst.ports.insert("api".to_string(), 50379);
        let mut list = Vec::new();
        synthesize_native_routes(&mut list, &inst, "red-fox", "feat-x");
        attach_declared_endpoints(&mut list, &inst, "red-fox", "feat-x", &[], &[]);

        assert_eq!(list.len(), 1);
        assert_eq!(list[0].service, "api");
        assert_eq!(list[0].status.as_str(), "stopped");
        assert_eq!(list[0].url, "https://feat-x.red-fox/");
        assert_eq!(list[0].pid, Some(4321));
    }

    #[test]
    fn instance_ports_classify_shared_external_and_consumers() {
        let mut web = svc("web", true);
        web.port_names = vec!["web".to_string(), "api@backend:?:dev".to_string()];
        let mut db = svc("db", true);
        db.shared = true;
        db.port_names = vec!["db".to_string()];
        let mut worker = svc("worker", true);
        worker.port_names = vec!["metrics".to_string()];

        let mut inst = instance(vec![web, db, worker], Vec::new());
        inst.ports.insert("web".to_string(), 57342);
        inst.ports.insert("db".to_string(), 5433);
        inst.ports.insert("metrics".to_string(), 9100);
        inst.ports.insert("unused".to_string(), 7000);
        inst.ports.insert("api@backend:?:dev".to_string(), 61126);

        let ports = instance_ports(&inst);
        assert_eq!(
            ports.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["db", "metrics", "unused", "web", "api@backend:?:dev"]
        );

        let db = &ports[0];
        assert!(db.shared);
        assert!(!db.external);
        assert_eq!(db.services, ["db"]);

        assert!(!ports[1].shared);
        assert_eq!(ports[1].services, ["worker"]);

        let unused = &ports[2];
        assert!(!unused.shared);
        assert!(!unused.external);
        assert!(unused.services.is_empty());

        assert_eq!(ports[3].services, ["web"]);

        let external = &ports[4];
        assert!(external.external);
        assert!(!external.shared);
        assert_eq!(external.port, 61126);
        assert_eq!(external.services, ["web"]);
    }

    fn branch_instance(
        pid: u32,
        ports: &[(&str, u16)],
        routes: Vec<NativeRouteInfo>,
    ) -> FogInstance {
        let mut inst = instance(vec![svc("web", true)], routes);
        inst.pid = pid;
        inst.project = Some("retail".to_string());
        inst.branch = Some("deepvision-x".to_string());
        for (name, port) in ports {
            inst.ports.insert((*name).to_string(), *port);
        }
        inst
    }

    #[test]
    fn same_worktree_instances_keep_their_own_service_rows() {
        let route = NativeRouteInfo {
            host: "${branch}.deepvision".to_string(),
            service: "web".to_string(),
            port: "${ports.web}".to_string(),
            path_prefix: None,
            endpoint: None,
        };
        let first = branch_instance(1001, &[("web", 49571)], vec![route.clone()]);
        let second = branch_instance(1002, &[("web", 57342)], vec![route]);

        let mut list = Vec::new();
        for inst in [&first, &second] {
            synthesize_native_routes(&mut list, inst, "retail", "deepvision-x");
            attach_declared_endpoints(&mut list, inst, "retail", "deepvision-x", &[], &[]);
        }

        let rows: Vec<_> = list.iter().filter(|e| e.service == "web").collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, Some(1001));
        assert_eq!(rows[0].container, "fog-1001-web");
        assert_eq!(rows[0].ports, vec!["0.0.0.0:49571->49571/tcp"]);
        assert_eq!(rows[1].pid, Some(1002));
        assert_eq!(rows[1].container, "fog-1002-web");
        assert_eq!(rows[1].ports, vec!["0.0.0.0:57342->57342/tcp"]);
    }

    #[test]
    fn same_worktree_instances_keep_their_own_endpoints() {
        let route = NativeRouteInfo {
            host: "${branch}.deepvision".to_string(),
            service: "web".to_string(),
            port: "${ports.metrics}".to_string(),
            path_prefix: None,
            endpoint: Some("metrics".to_string()),
        };
        let first = branch_instance(1001, &[("metrics", 61001)], vec![route.clone()]);
        let second = branch_instance(1002, &[("metrics", 61002)], vec![route]);

        let mut list = Vec::new();
        for inst in [&first, &second] {
            synthesize_native_routes(&mut list, inst, "retail", "deepvision-x");
            attach_declared_endpoints(&mut list, inst, "retail", "deepvision-x", &[], &[]);
        }

        let rows: Vec<_> = list.iter().filter(|e| e.service == "web").collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, Some(1001));
        assert_eq!(rows[0].endpoints[0].port, "61001");
        assert_eq!(rows[1].pid, Some(1002));
        assert_eq!(rows[1].endpoints[0].port, "61002");
    }
}
