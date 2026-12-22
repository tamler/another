//! `another serve`: the local daemon. Serves MCP over stdio or loopback streamable HTTP and
//! runs the sweeper that expires lapsed holds and marks overdue requests stale.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use another_core::Store;
use anyhow::{bail, Context, Result};
use axum::response::IntoResponse;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ServiceExt;
use tokio_util::sync::CancellationToken;

use crate::mcp::AnotherMcp;

pub const DEFAULT_BIND: &str = "127.0.0.1:7466";

pub(crate) const LOCAL_LISTENER_WARNING: &str =
    "another: warning: do not tunnel or reverse-proxy this port; it checks no token. \
     A proxy that rewrites Host to loopback makes remote callers look local, so they could \
     read the feed and act as any agent. Use a separate authenticated or federation-only listener for remote access.";

/// HTTP serving options.
#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    /// Explicit operator repair of legacy records; false for ordinary participation.
    pub legacy_repair: bool,
    /// Require bearer tokens on `/mcp` and `/activity`.
    pub auth: bool,
    /// Explicitly allow a non-loopback bind (only together with `auth`).
    pub allow_remote_bind: bool,
    /// Extra `Host` header values to accept (tunnel hostnames).
    /// An entry with no port matches only a `Host` header with no port.
    pub allowed_hosts: Vec<String>,
    /// Public origin for OAuth (`--public-url`). Bearer tokens work without it.
    pub oauth: Option<crate::oauth_http::OAuthConfig>,
    /// TCP port this process bound. Loopback `Host` values are accepted only with it.
    pub bound_port: u16,
    /// Serve the federation hub endpoints (`/fed/*`), authenticated by node signatures.
    pub federation: bool,
    /// `Some(true)` is `--dashboard`, `Some(false)` is `--no-dashboard`, `None` is the default.
    pub dashboard_flag: Option<bool>,
    /// Effective dashboard mode. [`serve_http`] sets this from the bind and [`dashboard_flag`].
    pub dashboard: crate::dashboard::DashboardMode,
    /// Address actually bound, so the dashboard can accept that exact `Host`.
    /// `127.0.0.1`, `localhost`, and `[::1]` are always allowed as well.
    pub dashboard_bound: Option<SocketAddr>,
    /// Run the waker this often (sweep the transports, wake idle sessions with unannounced
    /// mail). `None` turns off every transport call; only the local loopback daemon should
    /// run one.
    pub push_every: Option<Duration>,
    /// Run the alert dispatcher on this home (docs/ALERTS.md). `None` delivers no alerts;
    /// only the local loopback daemon without auth should run one.
    pub alerts_home: Option<std::path::PathBuf>,
}

/// Resolve a bind address and refuse anything that is not loopback.
pub fn local_bind(addr: &str) -> Result<SocketAddr> {
    check_bind(addr, &HttpOptions::default())
}

/// Resolve a bind address. Loopback is always fine; anything else needs both `--auth` and
/// `--allow-remote-bind`.
pub fn check_bind(addr: &str, opts: &HttpOptions) -> Result<SocketAddr> {
    let resolved: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .with_context(|| format!("invalid bind address {addr:?} (expected host:port)"))?
        .collect();
    let Some(first) = resolved.first().copied() else {
        bail!("bind address {addr:?} did not resolve");
    };
    if resolved.iter().all(|a| a.ip().is_loopback()) {
        return Ok(first);
    }
    if opts.auth && opts.allow_remote_bind {
        return Ok(first);
    }
    bail!(
        "refusing to bind {addr}: another serves on loopback (127.0.0.1 / ::1 / localhost) unless \
         both --auth and --allow-remote-bind are given; prefer a tunnel to a loopback --auth server"
    )
}

/// Periodically expire holds and stale requests, and release queue claims past the grace
/// period, until cancelled.
pub fn spawn_sweeper(store: Store, every: Duration, ct: CancellationToken) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        let mut ticks: u64 = 0;
        loop {
            tokio::select! {
                _ = ct.cancelled() => break,
                _ = tick.tick() => {
                    ticks = ticks.wrapping_add(1);
                    let sweeper = store.clone();
                    match tokio::task::spawn_blocking(move || sweeper.sweep()).await {
                        Ok(Ok(r)) if r.expired_holds + r.stale_requests > 0 => tracing::info!(
                            expired_holds = r.expired_holds,
                            stale_requests = r.stale_requests,
                            "sweep"
                        ),
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => tracing::warn!(error = %e, "sweep failed"),
                        Err(e) => tracing::warn!(error = %e, "sweep task failed"),
                    }
                    let sweeper = store.clone();
                    match tokio::task::spawn_blocking(move || sweeper.queue_sweep()).await {
                        Ok(Ok(r)) if !r.released_claims.is_empty() => tracing::info!(
                            released_claims = r.released_claims.len(),
                            "queue sweep"
                        ),
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => tracing::warn!(error = %e, "queue sweep failed"),
                        Err(e) => tracing::warn!(error = %e, "queue sweep task failed"),
                    }
                    if ticks.is_multiple_of(10) {
                        let sweeper = store.clone();
                        match tokio::task::spawn_blocking(move || sweeper.checkpoint_wal(false)).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => tracing::warn!(error = %e, "wal checkpoint failed"),
                            Err(e) => tracing::warn!(error = %e, "wal checkpoint task failed"),
                        }
                    }
                }
            }
        }
    });
}

/// How often the waker also drops wake targets and session rows that have aged out.
const PRUNE_EVERY: Duration = Duration::from_secs(600);
/// How often the daemon runs the alert dispatcher.
const ALERT_EVERY: Duration = Duration::from_secs(2);

/// Run the waker (see [`crate::wake::Waker`]): the transport sweep when it is due, the
/// wake pass, and periodic pruning, on one task until cancelled. Each pass runs on the
/// blocking pool, since it touches SQLite and may start a transport process.
pub fn spawn_waker(store: Store, every: Duration, ct: CancellationToken) {
    let first = crate::wake::Waker::new();
    // On shutdown, tell a pass in progress to stop its adapter commands now; the blocking
    // pass then returns within moments instead of waiting out a stuck adapter.
    let cancel = first.cancel.clone();
    let stop = ct.clone();
    tokio::spawn(async move {
        stop.cancelled().await;
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    tokio::spawn(async move {
        let mut waker = Some(first);
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut prune_tick = tokio::time::interval(PRUNE_EVERY);
        loop {
            tokio::select! {
                _ = ct.cancelled() => break,
                _ = tick.tick() => {
                    let Some(mut w) = waker.take() else { break };
                    let store = store.clone();
                    match tokio::task::spawn_blocking(move || {
                        let out = w.run(&store);
                        (w, out)
                    })
                    .await
                    {
                        Ok((w, out)) => {
                            waker = Some(w);
                            match out {
                                Ok(events) => {
                                    for e in events {
                                        if e.action == crate::wake::CONFIG_REFUSED {
                                            tracing::warn!(detail = %e.detail, "transports config refused");
                                            continue;
                                        }
                                        tracing::info!(
                                            agent = %e.agent,
                                            target = %e.target,
                                            action = %e.action,
                                            detail = %e.detail,
                                            "push"
                                        );
                                    }
                                }
                                Err(e) => tracing::warn!(error = %format!("{e:#}"), "push pass failed"),
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "push task failed; push delivery stopped");
                            break;
                        }
                    }
                }
                _ = prune_tick.tick() => {
                    let store = store.clone();
                    match tokio::task::spawn_blocking(move || crate::wake::prune(&store, false)).await {
                        Ok(Ok(rows)) => {
                            for r in rows.iter().filter(|r| r.pruned) {
                                tracing::info!(agent = %r.agent, target = %r.target, session = r.session_id.as_deref().unwrap_or(""), reason = %r.reason, "pruned");
                            }
                        }
                        Ok(Err(e)) => tracing::warn!(error = %format!("{e:#}"), "prune failed"),
                        Err(e) => tracing::warn!(error = %e, "prune task failed"),
                    }
                }
            }
        }
    });
}

/// Resolves on Ctrl-C, or on SIGTERM (what launchd and systemd send to stop a service).
pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

pub async fn serve_stdio(store: Store, sweep_every: Duration) -> Result<()> {
    serve_stdio_with_policy(store, sweep_every, false).await
}

/// Run an explicit single-actor MCP connection and close its actor when stdio ends.
pub(crate) async fn serve_joined_stdio(
    store: Store,
    sweep_every: Duration,
    label: &str,
) -> Result<()> {
    let session = Arc::new(crate::adapter_stdio::Session::open(store.clone(), label)?);
    let ct = CancellationToken::new();
    spawn_sweeper(store.clone(), sweep_every, ct.clone());
    let result = async {
        let service = AnotherMcp::joined_stdio(store, session.clone())
            .serve(rmcp::transport::stdio())
            .await
            .context("starting joined stdio MCP server")?;
        service.waiting().await?;
        Ok(())
    }
    .await;
    ct.cancel();
    let closed = session.close().context("closing joined stdio MCP actor");
    result.and(closed)
}

/// Serve the isolated ready-work catalog without sweeper or wake background tasks.
pub async fn serve_stdio_ready_work(store: Store) -> Result<()> {
    serve_stdio_ready_work_scoped(store, None).await
}

pub(crate) async fn serve_stdio_ready_work_scoped(
    store: Store,
    scope: Option<String>,
) -> Result<()> {
    tracing::info!(
        node_id = store.node_id(),
        "serving read-only admitted work on stdio"
    );
    let service = AnotherMcp::ready_work_stdio(store, scope)
        .serve(rmcp::transport::stdio())
        .await
        .context("starting ready-work stdio MCP server")?;
    service.waiting().await?;
    Ok(())
}

pub async fn serve_stdio_with_policy(
    store: Store,
    sweep_every: Duration,
    legacy_repair: bool,
) -> Result<()> {
    let ct = CancellationToken::new();
    spawn_sweeper(store.clone(), sweep_every, ct.clone());
    tracing::info!(node_id = store.node_id(), "serving MCP on stdio");
    let handler = if legacy_repair {
        AnotherMcp::legacy_repair(store)
    } else {
        AnotherMcp::joinable_stdio(store)
    };
    let result = async {
        let service = handler
            .clone()
            .serve(rmcp::transport::stdio())
            .await
            .context("starting stdio MCP server")?;
        service.waiting().await?;
        Ok(())
    }
    .await;
    ct.cancel();
    result.and(handler.close_joined())
}

/// Largest request body a route accepts unless the route states its own: covers the OAuth,
/// dashboard, `/fed/pair`, and `/mcp` POST routes.
pub const HTTP_BODY_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Enforce [`HTTP_BODY_LIMIT_BYTES`] on `/mcp` requests before `rmcp` reads the body.
async fn limit_mcp_body(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) {
        return next.run(req).await;
    }
    if let Some(len) = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len > HTTP_BODY_LIMIT_BYTES {
            return (
                axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds 2 MiB limit",
            )
                .into_response();
        }
    }
    let (parts, body) = req.into_parts();
    match axum::body::to_bytes(body, HTTP_BODY_LIMIT_BYTES).await {
        Ok(bytes) => {
            let req = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
            next.run(req).await
        }
        Err(_) => (
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 2 MiB limit",
        )
            .into_response(),
    }
}

/// Build the HTTP app: MCP at `/mcp`, the activity feed at `GET /activity`, and
/// `GET /health`. With `auth`, `/mcp` and `/activity` require a bearer token.
pub fn http_router(store: Store, ct: CancellationToken, opts: &HttpOptions) -> axum::Router {
    let factory_store = store.clone();
    let legacy_repair = opts.legacy_repair;
    let mut config =
        StreamableHttpServerConfig::default().with_cancellation_token(ct.child_token());
    if opts.auth && (!opts.allowed_hosts.is_empty() || opts.oauth.is_some()) {
        let mut hosts = config.allowed_hosts.clone();
        hosts.extend(opts.allowed_hosts.iter().cloned());
        if let Some(oauth) = &opts.oauth {
            hosts.push(oauth.hostname.clone());
        }
        config = config.with_allowed_hosts(hosts);
    }
    let mcp: StreamableHttpService<AnotherMcp, LocalSessionManager> = StreamableHttpService::new(
        move || {
            Ok(AnotherMcp::with_policy(
                factory_store.clone(),
                legacy_repair,
            ))
        },
        Default::default(),
        config,
    );
    let mcp_router = axum::Router::new()
        .nest_service("/mcp", mcp)
        .layer(axum::middleware::from_fn(limit_mcp_body));
    let protected = mcp_router
        .route("/activity", axum::routing::get(crate::remote::activity))
        .with_state(store.clone());
    let federation_only = opts.federation && !opts.auth;
    let protected = if federation_only {
        axum::Router::new()
    } else {
        protected
    };
    let protected = if opts.auth {
        protected.layer(axum::middleware::from_fn_with_state(
            store.clone(),
            crate::remote::require_token,
        ))
    } else {
        protected
    };
    let protected = if opts.federation {
        protected.merge(crate::fed::router(store.clone()))
    } else {
        protected
    };
    let node_id = store.node_id().to_string();
    let auth = opts.auth;
    let dashboard_mode = if federation_only {
        crate::dashboard::DashboardMode::Off
    } else {
        opts.dashboard
    };
    let dashboard = dashboard_mode.as_str().to_string();
    let mut app = protected.route(
        "/health",
        axum::routing::get(move || {
            let node_id = node_id.clone();
            let dashboard = dashboard.clone();
            async move {
                axum::Json(serde_json::json!({
                    "ok": true,
                    "node_id": node_id,
                    "auth": auth,
                    "dashboard": dashboard,
                }))
            }
        }),
    );
    if opts.auth && opts.oauth.is_some() {
        app = app.merge(crate::oauth_http::router().with_state(store.clone()));
    }
    // Federation-only listeners have no dashboard. With federation and auth it
    // requires a token; other listeners retain the existing dashboard policy.
    // The dashboard also enforces loopback Host and bound-port Origin checks.
    if dashboard_mode.enabled() {
        let dashboard = crate::dashboard::router_with_shutdown(
            store.clone(),
            dashboard_mode,
            opts.dashboard_bound,
            ct.child_token(),
        );
        let dashboard = if opts.federation && opts.auth {
            dashboard.layer(axum::middleware::from_fn_with_state(
                store,
                crate::remote::require_token,
            ))
        } else {
            dashboard
        };
        app = app.merge(dashboard);
    }
    if opts.auth {
        app = app.layer(axum::Extension(crate::oauth_http::AuthContext {
            oauth: opts.oauth.clone(),
        }));
    }
    // DNS-rebinding checks run for unauthenticated loopback too, not only `--auth`.
    let guard = crate::oauth_http::EdgeGuard::from_http(
        opts.bound_port,
        &opts.allowed_hosts,
        opts.oauth.as_ref(),
        opts.federation,
    );
    // `/fed/push` states its own, larger limit on its route, which wins over this one.
    app.layer(axum::extract::DefaultBodyLimit::max(HTTP_BODY_LIMIT_BYTES))
        .layer(axum::middleware::from_fn(move |req, next| {
            let guard = guard.clone();
            async move { enforce_edge(guard, req, next).await }
        }))
}

/// `Host` on every route, and `Origin` on state-changing requests that send one.
/// Federation authenticates with node signatures and keeps its own checks.
async fn enforce_edge(
    guard: crate::oauth_http::EdgeGuard,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path();
    if path.starts_with("/fed/") {
        if path == "/fed/pair" {
            if let Some(limits) = &guard.limits {
                let ip = req
                    .extensions()
                    .get::<axum::extract::ConnectInfo<SocketAddr>>()
                    .map(|peer| peer.0.ip())
                    .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
                if let Err(retry_after) = limits.allow("pair", ip) {
                    return too_many(retry_after);
                }
            }
        }
        return next.run(req).await;
    }
    let host_ok = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| guard.hosts.allows(h));
    if !host_ok {
        return (
            axum::http::StatusCode::FORBIDDEN,
            "host is not allowed; pass the tunnel hostname with --allowed-host or --public-url",
        )
            .into_response();
    }
    if changes_state(req.method()) {
        if let Some(origin) = req
            .headers()
            .get(axum::http::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        {
            if !guard.origins.allows(origin) {
                return (axum::http::StatusCode::FORBIDDEN, "origin is not allowed")
                    .into_response();
            }
        }
    }
    if let Some(limits) = &guard.limits {
        if let Some(class) = limit_class(path) {
            let ip = req
                .extensions()
                .get::<axum::extract::ConnectInfo<SocketAddr>>()
                .map(|peer| peer.0.ip())
                .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
            if let Err(retry_after) = limits.allow(class, ip) {
                return too_many(retry_after);
            }
        }
    }
    next.run(req).await
}

fn changes_state(method: &axum::http::Method) -> bool {
    matches!(
        *method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    )
}

fn limit_class(path: &str) -> Option<&'static str> {
    if path == "/oauth/token" {
        Some("token")
    } else if path == "/oauth/register" {
        Some("register")
    } else if path == "/authorize" {
        Some("authorize")
    } else if path == "/oauth/revoke" {
        Some("revoke")
    } else if path.starts_with("/oauth/pending/") || path.starts_with("/oauth/wait/") {
        Some("pending")
    } else {
        None
    }
}

fn too_many(retry_after: u64) -> axum::response::Response {
    let mut res = (
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        axum::Json(serde_json::json!({
            "error": "slow_down",
            "error_description": "too many requests",
        })),
    )
        .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&retry_after.to_string()) {
        res.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, value);
    }
    res.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    res
}

pub async fn serve_http(
    store: Store,
    bind: &str,
    opts: HttpOptions,
    sweep_every: Duration,
) -> Result<()> {
    let addr = check_bind(bind, &opts)?;
    let mut opts = opts;
    opts.dashboard = crate::dashboard::resolve_dashboard(
        addr.ip().is_loopback(),
        opts.auth,
        opts.dashboard_flag,
    )?;
    if opts.federation && !opts.auth {
        opts.dashboard = crate::dashboard::DashboardMode::Off;
    }
    let ct = CancellationToken::new();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    if addr.ip().is_loopback() && !opts.auth && !opts.federation {
        eprintln!("{LOCAL_LISTENER_WARNING}");
    }
    // Background work starts only once the port is ours, so a second daemon that fails to
    // bind never sweeps or wakes alongside the first.
    spawn_sweeper(store.clone(), sweep_every, ct.clone());
    if let Some(every) = opts.push_every {
        spawn_waker(store.clone(), every, ct.clone());
        eprintln!(
            "another: push delivery on: idle Herdr agents with new messages are woken (every {}s)",
            every.as_secs().max(1)
        );
    }
    if let Some(home) = &opts.alerts_home {
        if addr.ip().is_loopback() && !opts.auth {
            crate::alerts_cli::spawn_alerter(
                store.clone(),
                home.clone(),
                ALERT_EVERY,
                ct.clone(),
                opts.push_every.is_some(),
            );
            eprintln!("another: alert delivery on (beta): subscriptions in another subscribe list");
        }
    }
    let local = listener.local_addr()?;
    opts.bound_port = local.port();
    opts.dashboard_bound = Some(local);
    if !local.ip().is_loopback() {
        // Accept requests addressed to the bound IP itself, on this port only.
        opts.allowed_hosts.push(socket_host(local));
    }
    let auth_note = if opts.oauth.is_some() {
        " (OAuth or bearer token)"
    } else if opts.auth {
        " (bearer token required)"
    } else {
        ""
    };
    if opts.federation && !opts.auth {
        eprintln!(
            "another: federation-only HTTP on http://{local}, node {}",
            store.node_id()
        );
    } else {
        eprintln!(
            "another: MCP (streamable HTTP) on http://{local}/mcp{auth_note}, node {}",
            store.node_id()
        );
    }
    if let Some(oauth) = &opts.oauth {
        eprintln!("another: hosted apps connect to {}", oauth.resource);
        eprintln!(
            "another: approve a client with `another oauth approve <code> --agent NAME --project '/path/*'`"
        );
    } else if opts.auth {
        eprintln!(
            "another: OAuth is off. Pass --public-url (the tunnel origin) so ChatGPT and Claude can connect. Bearer tokens still work."
        );
    }
    if opts.dashboard.enabled() {
        eprintln!(
            "another: dashboard at http://{local}/ui ({})",
            opts.dashboard.as_str()
        );
    }
    if opts.dashboard == crate::dashboard::DashboardMode::Redacted {
        eprintln!(
            "another: warning: --dashboard on an --auth server is read-only and omits message \
             bodies. A tunnel pointed at this port exposes that view. Actions stay off."
        );
    }
    let app = http_router(store, ct.clone(), &opts);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        ct.cancel();
    })
    .await?;
    Ok(())
}

fn socket_host(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V4(ip) => format!("{ip}:{}", addr.port()),
        IpAddr::V6(ip) => format!("[{ip}]:{}", addr.port()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_binds_are_allowed() {
        assert!(local_bind("127.0.0.1:0").is_ok());
        assert!(local_bind("[::1]:0").is_ok());
        assert!(local_bind("localhost:0").is_ok());
        assert!(local_bind("0.0.0.0:7466").is_err());
        assert!(local_bind("[::]:7466").is_err());
        assert!(local_bind("192.168.1.10:7466").is_err());
        assert!(local_bind("not an address").is_err());
    }

    #[test]
    fn remote_binds_need_auth_and_explicit_flag() {
        let auth_only = HttpOptions {
            auth: true,
            ..Default::default()
        };
        assert!(check_bind("0.0.0.0:0", &auth_only).is_err());
        let flag_only = HttpOptions {
            allow_remote_bind: true,
            ..Default::default()
        };
        assert!(check_bind("0.0.0.0:0", &flag_only).is_err());
        let both = HttpOptions {
            auth: true,
            allow_remote_bind: true,
            ..Default::default()
        };
        assert!(check_bind("0.0.0.0:0", &both).is_ok());
        assert!(check_bind("127.0.0.1:0", &auth_only).is_ok());
    }
}
