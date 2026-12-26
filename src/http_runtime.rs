//! Loopback Streamable HTTP runtime for android-computer-use-mcp.
//!
//! ## Rationale
//! Implements a loopback HTTP transport layer for the MCP server, providing
//! a reliable, streamable interface for local communication between the
//! LLM controller and the emulator server.
//!
//! ## Security Boundaries
//! * Server binds strictly to loopback interface.
//! * Does not expose external network ports.
//!
//! ## References
//! * [Model Context Protocol Specification](https://modelcontextprotocol.io)

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv6Addr},
    sync::Arc,
};

use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use http::{
    HeaderMap, StatusCode,
    header::{HOST, ORIGIN},
    uri::Authority,
};
use mcp_toolkit_http::{
    host::{parse_host_header, validate_host_header},
    oauth::protected_resource_well_known_paths,
    session::{BoundedSessionManager, RecordingSessionManager, SessionStats},
    streamable::{
        LocalStreamableHttpServiceConfig, build_local_streamable_http_service,
        handle_stateful_mcp_request,
    },
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::SessionConfig,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::{config::Config, server::AndroidEmulatorMcp};

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    service: StreamableHttpService<AndroidEmulatorMcp, RecordingSessionManager>,
    session_manager: Arc<BoundedSessionManager>,
}

fn build_router(config: Arc<Config>, shutdown: &CancellationToken) -> Router {
    let mut session_config = SessionConfig::default();
    session_config.channel_capacity = config.streamable_http.channel_capacity;
    let runtime = build_local_streamable_http_service(
        {
            let config = config.clone();
            move || Ok(AndroidEmulatorMcp::new((*config).clone()))
        },
        LocalStreamableHttpServiceConfig {
            max_sessions: config.streamable_http.max_sessions,
            allow_resume: config.streamable_http.allow_resume,
            session_config,
            server_config: StreamableHttpServerConfig::default()
                .with_allowed_hosts(config.streamable_http.allowed_hosts.clone())
                .with_cancellation_token(shutdown.child_token()),
        },
    );

    let state = AppState {
        config: config.clone(),
        service: runtime.service.clone(),
        session_manager: runtime.session_manager.clone(),
    };

    let mut router = Router::new();
    for path in protected_resource_well_known_paths("/mcp") {
        router = router.route(&path, get(oauth_protected_resource_not_configured));
    }
    router
        .route("/health", get(health))
        .route("/mcp", any(handle_mcp))
        .layer(middleware::from_fn_with_state(config, local_admission))
        .with_state(state)
}

pub async fn serve(config: Config) -> Result<()> {
    validate_local_config(&config)?;
    let config = Arc::new(config);
    let shutdown = CancellationToken::new();
    let router = build_router(config.clone(), &shutdown);
    let listener = tokio::net::TcpListener::bind(config.streamable_http.bind_addr).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(bind_addr = %local_addr, "android-computer-use-mcp listening");

    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            tokio::signal::ctrl_c().await.ok();
            shutdown.cancel();
        }
    });

    axum::serve(listener, router)
        .with_graceful_shutdown(async move { shutdown.cancelled_owned().await })
        .await?;

    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn host_and_port(value: &str, allow_bare_ipv6: bool) -> Option<(String, Option<u16>)> {
    let bare;
    let value = if allow_bare_ipv6 && value.parse::<Ipv6Addr>().is_ok() {
        bare = format!("[{value}]");
        bare.as_str()
    } else {
        value
    };
    // Keep the pinned Toolkit host parser, and require the HTTP authority
    // syntax plus a representable numeric port before matching a policy entry.
    let _: Authority = value.parse().ok()?;
    let parsed = parse_host_header(value)?;
    let port = parsed
        .port
        .as_deref()
        .map(str::parse::<u16>)
        .transpose()
        .ok()?;
    Some((parsed.host, port))
}

fn validate_local_config(config: &Config) -> Result<()> {
    anyhow::ensure!(
        config.streamable_http.bind_addr.ip().is_loopback(),
        "HTTP runtime requires a loopback bind"
    );
    let allowed = &config.streamable_http.allowed_hosts;
    anyhow::ensure!(
        !allowed.is_empty()
            && allowed.iter().all(|entry| {
                host_and_port(entry, true).is_some_and(|(host, _)| is_loopback_host(&host))
            }),
        "HTTP runtime requires loopback Host allowlist entries"
    );
    Ok(())
}

fn validate_local_headers(headers: &HeaderMap, allowed_hosts: &[String]) -> Result<(), StatusCode> {
    let mut host_values = headers.get_all(HOST).iter();
    let host = host_values.next().ok_or(StatusCode::BAD_REQUEST)?;
    if host_values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (_, request_port) = host
        .to_str()
        .ok()
        .and_then(|value| host_and_port(value, false))
        .ok_or(StatusCode::BAD_REQUEST)?;

    // The old shared helper validates bare hostnames. Preserve configured
    // port-qualified entries by admitting only those matching this port.
    let eligible: HashSet<String> = allowed_hosts
        .iter()
        .filter_map(|entry| host_and_port(entry, true))
        .filter(|(host, port)| is_loopback_host(host) && (port.is_none() || *port == request_port))
        .map(|(host, _)| host)
        .collect();
    validate_host_header(headers, &eligible).map_err(|error| error.status_code())?;

    // This product is a trusted CLI/runner endpoint, not a browser server.
    // No browser Origin is admitted without a separate explicit policy.
    if headers.contains_key(ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

async fn local_admission(State(config): State<Arc<Config>>, req: Request, next: Next) -> Response {
    match validate_local_headers(req.headers(), &config.streamable_http.allowed_hosts) {
        Ok(()) => next.run(req).await,
        Err(status) => (status, "Local HTTP admission rejected").into_response(),
    }
}

async fn handle_mcp(State(state): State<AppState>, req: Request) -> Response {
    handle_stateful_mcp_request(state.service.clone(), state.session_manager.clone(), req).await
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let stats = state.session_manager.stats().await;
    Json(json!({
        "status": "ok",
        "bind_addr": state.config.streamable_http.bind_addr.to_string(),
        "artifact_dir": state.config.artifact_dir.display().to_string(),
        "sdk_root": state.config.sdk_root.display().to_string(),
        "resume_enabled": state.config.streamable_http.allow_resume,
        "session": session_stats_json(stats),
    }))
}

fn session_stats_json(stats: SessionStats) -> serde_json::Value {
    json!({
        "active_sessions": stats.active_sessions,
        "max_sessions": stats.max_sessions,
        "resume_enabled": stats.resume_enabled,
        "lifecycle_mode": format!("{:?}", stats.lifecycle_mode).to_lowercase(),
        "lifecycle_connected_streams": stats.lifecycle_connected_streams,
        "lifecycle_disconnected_sessions": stats.lifecycle_disconnected_sessions,
        "lifecycle_expired_sessions_total": stats.lifecycle_expired_sessions_total,
    })
}

async fn oauth_protected_resource_not_configured() -> impl IntoResponse {
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({
            "status": "not_configured",
            "error": "OAuth protected resource metadata is not configured for this local loopback slice."
        })),
    )
}

#[cfg(test)]
mod loopback_admission {
    use super::*;
    use std::path::PathBuf;

    use crate::config::StreamableHttpConfig;

    fn synthetic_config(addr: std::net::SocketAddr) -> Config {
        let root = PathBuf::from("/__synthetic_fixture_no_sdk_access__");
        Config {
            sdk_root: root.clone(),
            adb_path: root.join("no-adb"),
            emulator_path: root.join("no-emulator"),
            avdmanager_path: root.join("no-avdmanager"),
            artifact_dir: root.join("no-artifacts"),
            emulator_grpc_port: None,
            use_sg_kvm: false,
            streamable_http: StreamableHttpConfig {
                bind_addr: addr,
                allowed_hosts: vec!["localhost".into(), "127.0.0.1".into(), "::1".into()],
                max_sessions: 2,
                channel_capacity: 2,
                allow_resume: true,
            },
            interactive_session: None,
        }
    }

    #[test]
    fn synthetic_loopback_admission_header_policy() {
        use http::HeaderValue;

        let allowed = vec!["localhost:9123".to_string(), "::1".to_string()];
        let mut headers = HeaderMap::new();
        assert_eq!(
            validate_local_headers(&headers, &allowed),
            Err(StatusCode::BAD_REQUEST)
        );
        headers.insert(HOST, HeaderValue::from_static("LOCALHOST:9123"));
        assert_eq!(validate_local_headers(&headers, &allowed), Ok(()));
        headers.insert(HOST, HeaderValue::from_static("localhost:9124"));
        assert_eq!(
            validate_local_headers(&headers, &allowed),
            Err(StatusCode::FORBIDDEN)
        );
        headers.insert(HOST, HeaderValue::from_static("[::1]:9124"));
        assert_eq!(validate_local_headers(&headers, &allowed), Ok(()));
        headers.append(HOST, HeaderValue::from_static("localhost:9123"));
        assert_eq!(
            validate_local_headers(&headers, &allowed),
            Err(StatusCode::BAD_REQUEST)
        );
        headers.remove(HOST);
        headers.insert(HOST, HeaderValue::from_static("localhost:99999"));
        assert_eq!(
            validate_local_headers(&headers, &allowed),
            Err(StatusCode::BAD_REQUEST)
        );
        headers.insert(HOST, HeaderValue::from_static("localhost/path"));
        assert_eq!(
            validate_local_headers(&headers, &allowed),
            Err(StatusCode::BAD_REQUEST)
        );
        headers.insert(HOST, HeaderValue::from_static("localhost:9123"));
        for origin in [
            "",
            "null",
            "https://fixture.invalid",
            "http://localhost:9123",
        ] {
            headers.insert(ORIGIN, HeaderValue::from_str(origin).unwrap());
            assert_eq!(
                validate_local_headers(&headers, &allowed),
                Err(StatusCode::FORBIDDEN)
            );
        }
        headers.append(ORIGIN, HeaderValue::from_static("http://localhost:9123"));
        assert_eq!(
            validate_local_headers(&headers, &allowed),
            Err(StatusCode::FORBIDDEN)
        );
        headers.remove(ORIGIN);
        assert_eq!(validate_local_headers(&headers, &allowed), Ok(()));
    }

    #[tokio::test]
    async fn synthetic_loopback_admission_direct_non_loopback_denied() {
        let config = synthetic_config("192.0.2.1:0".parse().unwrap());
        let error = serve(config).await.unwrap_err().to_string();
        assert!(error.contains("requires a loopback bind"));
        let mut config = synthetic_config("127.0.0.1:0".parse().unwrap());
        config.streamable_http.allowed_hosts = vec!["fixture.invalid".into()];
        let error = serve(config).await.unwrap_err().to_string();
        assert!(error.contains("requires loopback Host allowlist"));
    }

    #[tokio::test]
    async fn synthetic_loopback_admission_socket() {
        // Real local HTTP socket and application router. Only health and a
        // protocol handshake, no tool dispatch or device/filesystem operations.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let router = build_router(Arc::new(synthetic_config(addr)), &shutdown);
        let token = shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(token.cancelled_owned())
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let base = format!("http://{addr}");
        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "synthetic-fixture", "version": "1"}}
        });
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        assert_eq!(
            health.json::<serde_json::Value>().await.unwrap()["session"]["active_sessions"],
            0
        );
        let mut guarded = protected_resource_well_known_paths("/mcp");
        guarded.push("/health".into());
        for path in guarded {
            let r = client
                .get(format!("{base}{path}"))
                .header("Host", "fixture.invalid")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
            let r = client
                .get(format!("{base}{path}"))
                .header("Origin", "https://fixture.invalid")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
            let r = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(
                r.status(),
                if path == "/health" {
                    reqwest::StatusCode::OK
                } else {
                    reqwest::StatusCode::NOT_FOUND
                }
            );
        }
        for (header, value) in [
            ("Origin", "https://fixture.invalid"),
            ("Host", "fixture.invalid"),
        ] {
            let r = client
                .post(format!("{base}/mcp"))
                .header(header, value)
                .header("Accept", "application/json, text/event-stream")
                .json(&initialize)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
            assert!(!r.headers().contains_key("Mcp-Session-Id"));
        }
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(
            health.json::<serde_json::Value>().await.unwrap()["session"]["active_sessions"],
            0
        );
        let handshake = client
            .post(format!("{base}/mcp"))
            .header("Accept", "application/json, text/event-stream")
            .json(&initialize)
            .send()
            .await
            .unwrap();
        assert_eq!(handshake.status(), reqwest::StatusCode::OK);
        assert!(handshake.headers().contains_key("Mcp-Session-Id"));
        drop(handshake);
        println!(
            "Synthetic admission: all routes reject foreign Host/Origin, denied initialization creates no session, local legacy handshake remains accepted."
        );
        shutdown.cancel();
        server.abort();
        let _ = server.await;
    }
}
