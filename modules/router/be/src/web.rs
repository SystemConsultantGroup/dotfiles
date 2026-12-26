use crate::{
    config::Config,
    controller::{Operation, Reply, Request as ControlRequest},
};
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use axum_server::tls_rustls::RustlsConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};

fn allowed_origin(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Ok(uri) = origin.parse::<axum::http::Uri>() else {
        return false;
    };
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return false;
    };
    if !matches!(scheme, "http" | "https")
        || origin != format!("{scheme}://{authority}")
        || authority.as_str().contains('@')
    {
        return false;
    }
    let host = authority.host().to_ascii_lowercase();
    ["skku.ac.kr", "scg.sh"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| allowed_origin(origin)))
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([header::CONTENT_TYPE])
}

#[derive(Clone)]
struct WebState {
    config: Arc<Config>,
}

fn error(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"error": message})),
    )
        .into_response()
}

fn request_host(request: &Request) -> &str {
    // HTTP/2 carries the hostname in :authority rather than a Host header.
    request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(|authority| authority.as_str())
        })
        .unwrap_or_default()
}

async fn guard(State(state): State<WebState>, request: Request, next: Next) -> Response {
    let host = request_host(&request);
    if host != state.config.hostname && host != format!("{}:443", state.config.hostname) {
        return error(
            StatusCode::MISDIRECTED_REQUEST,
            "Unexpected portal hostname",
        );
    }
    let ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    if !matches!(ip, Some(IpAddr::V4(ip)) if state.config.kind(ip).is_some() && ip != state.config.address)
    {
        return error(
            StatusCode::FORBIDDEN,
            "This source address cannot use self-service",
        );
    }
    let trusted_origin = request
        .headers()
        .get(header::ORIGIN)
        .is_some_and(allowed_origin);
    if request.uri().path().starts_with("/api/")
        && !trusted_origin
        && request
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|value| value == "cross-site")
    {
        return error(
            StatusCode::FORBIDDEN,
            "Cross-site API requests are not allowed",
        );
    }
    if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !trusted_origin
            || !content_type
                .split(';')
                .next()
                .is_some_and(|value| value.trim() == "application/json")
        {
            return error(
                StatusCode::FORBIDDEN,
                "A trusted-origin JSON request is required",
            );
        }
    }
    let mut response = next.run(request).await;
    for (name, value) in [
        ("strict-transport-security", "max-age=31536000"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "same-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'",
        ),
        ("cache-control", "no-store"),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn activity_guard(State(state): State<WebState>, request: Request, next: Next) -> Response {
    let Some(api) = state.config.activity_api.as_ref() else {
        return error(StatusCode::NOT_FOUND, "Activity API is disabled");
    };
    let host = request_host(&request);
    let expected_with_port = format!("{}:{}", api.hostname, api.port);
    let host_ok = if api.port == 443 {
        host == api.hostname || host == expected_with_port
    } else {
        host == expected_with_port
    };
    if !host_ok {
        return error(
            StatusCode::MISDIRECTED_REQUEST,
            "Unexpected activity API hostname",
        );
    }
    let ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    if !matches!(ip, Some(IpAddr::V4(ip)) if api.allows(ip)) {
        return error(
            StatusCode::FORBIDDEN,
            "This source address cannot access the activity API",
        );
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    let mut response = next.run(request).await;
    for (name, value) in [
        ("strict-transport-security", "max-age=31536000"),
        ("x-content-type-options", "nosniff"),
        ("cache-control", "no-store"),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

fn activity_router(state: WebState) -> Router {
    let api = Router::new()
        .route("/activity/{id}", get(activity_current))
        .route("/activity/{id}/{view}", get(activity_read))
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json::<Value>(json!({"error": "Unknown API endpoint"})),
            )
        });
    Router::new()
        .nest("/api", api)
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json::<Value>(json!({"error": "Unknown API endpoint"})),
            )
        })
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            activity_guard,
        ))
        .with_state(state)
}

async fn controller_reply(state: &WebState, ip: Ipv4Addr, operation: Operation) -> Result<Reply> {
    tokio::time::timeout(Duration::from_secs(25), async {
        let mut stream = UnixStream::connect(&state.config.socket).await?;
        let mut bytes = serde_json::to_vec(&ControlRequest { ip, operation })?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        let mut read = BufReader::new(tokio::io::AsyncReadExt::take(stream, 65537));
        let mut bytes = Vec::new();
        read.read_until(b'\n', &mut bytes).await?;
        anyhow::ensure!(
            bytes.len() <= 65536 && bytes.last() == Some(&b'\n'),
            "invalid controller response"
        );
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await
    .map_err(|_| anyhow::anyhow!("controller timeout"))?
}

async fn control(state: &WebState, ip: Ipv4Addr, operation: Operation) -> Response {
    match controller_reply(state, ip, operation).await {
        Ok(reply) if reply.status == 204 => StatusCode::NO_CONTENT.into_response(),
        Ok(reply) => (
            StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.data),
        )
            .into_response(),
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The controller is unavailable; existing policy remains in effect",
        ),
    }
}

async fn request(state: WebState, peer: SocketAddr, operation: Operation) -> Response {
    let IpAddr::V4(ip) = peer.ip() else {
        return error(StatusCode::FORBIDDEN, "IPv4 is required");
    };
    tokio::time::timeout(Duration::from_secs(25), control(&state, ip, operation))
        .await
        .unwrap_or_else(|_| {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The controller is busy; retry shortly",
            )
        })
}

async fn me(State(state): State<WebState>, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    request(state, peer, Operation::View).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dns {
    name: Option<String>,
}
async fn dns(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Dns>,
) -> Response {
    request(state, peer, Operation::Dns { name: body.name }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    ingress: String,
    upstream: String,
}
async fn route(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Route>,
) -> Response {
    request(
        state,
        peer,
        Operation::Route {
            ingress: body.ingress,
            upstream: body.upstream,
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    url: String,
}

fn hook(operation: crate::webhooks::Operation) -> Operation {
    Operation::Webhook { operation }
}

async fn hooks_list(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    request(state, peer, hook(crate::webhooks::Operation::List)).await
}

async fn hooks_delete(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> Response {
    request(state, peer, hook(crate::webhooks::Operation::Delete { id })).await
}

async fn hooks_register(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Result<Json<Registration>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "Invalid registration body");
    };
    let IpAddr::V4(ip) = peer.ip() else {
        return error(StatusCode::FORBIDDEN, "IPv4 is required");
    };
    let begin = controller_reply(
        &state,
        ip,
        hook(crate::webhooks::Operation::Begin {
            url: body.url.clone(),
        }),
    )
    .await;
    let Ok(reply) = begin else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The controller is unavailable",
        );
    };
    if reply.status != 200 {
        return (
            StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.data),
        )
            .into_response();
    }
    let Some(id) = reply.data["id"].as_str() else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid subscription response",
        );
    };
    if reply.data["existing"] == true {
        return Json(json!({"id": id})).into_response();
    }
    // Continue verification even if the registering client disconnects. Pending
    // records also expire if the HTTPS process exits during the handshake.
    let id = id.to_owned();
    let state_copy = state.clone();
    let task = tokio::spawn(async move {
        let accepted = crate::webhooks::callback(&body.url, Some(&id)).await;
        control(
            &state_copy,
            ip,
            hook(crate::webhooks::Operation::Finish { id, accepted }),
        )
        .await
    });
    task.await.unwrap_or_else(|_| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Callback verification interrupted",
        )
    })
}

async fn activity_current(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    query: Result<Query<crate::webhooks::Query>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return error(StatusCode::BAD_REQUEST, "Invalid activity query");
    };
    request(
        state,
        peer,
        hook(crate::webhooks::Operation::Read {
            id,
            view: String::new(),
            query,
        }),
    )
    .await
}

async fn activity_read(
    State(state): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((id, view)): Path<(String, String)>,
    query: Result<Query<crate::webhooks::Query>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return error(StatusCode::BAD_REQUEST, "Invalid activity query");
    };
    request(
        state,
        peer,
        hook(crate::webhooks::Operation::Read { id, view, query }),
    )
    .await
}

async fn delivery_worker(state: WebState) {
    loop {
        let jobs = controller_reply(
            &state,
            state.config.address,
            hook(crate::webhooks::Operation::Jobs),
        )
        .await;
        if let Ok(Reply { status: 200, data }) = jobs
            && let Some(jobs) = data.as_array()
        {
            let mut tasks = tokio::task::JoinSet::new();
            for job in jobs {
                let (Some(id), Some(url), Some(revision)) = (
                    job["id"].as_str(),
                    job["url"].as_str(),
                    job["revision"].as_i64(),
                ) else {
                    continue;
                };
                let (id, url, state) = (id.to_owned(), url.to_owned(), state.clone());
                tasks.spawn(async move {
                    let success = crate::webhooks::callback(&url, None).await;
                    let _ = controller_reply(
                        &state,
                        state.config.address,
                        hook(crate::webhooks::Operation::Delivered {
                            id,
                            revision,
                            success,
                        }),
                    )
                    .await;
                });
            }
            while tasks.join_next().await.is_some() {}
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn run(
    config: Config,
    assets: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    port: u16,
) -> Result<()> {
    let address = SocketAddr::from((config.address, port));
    let tls = RustlsConfig::from_pem_file(cert, key).await?;
    let state = WebState {
        config: Arc::new(config.clone()),
    };
    let api = Router::new()
        .route("/me", get(me))
        .route("/me/dns", axum::routing::patch(dns))
        .route("/me/routes", axum::routing::patch(route))
        .route(
            "/me/activity/webhooks",
            get(hooks_list).post(hooks_register),
        )
        .route(
            "/me/activity/webhooks/{id}",
            axum::routing::delete(hooks_delete),
        )
        .route("/activity/{id}", get(activity_current))
        .route("/activity/{id}/{view}", get(activity_read))
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json::<Value>(json!({"error": "Unknown API endpoint"})),
            )
        });
    let app = Router::new()
        .nest("/api", api.layer(cors()))
        .fallback_service(ServeDir::new(assets))
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state.clone());
    let worker = tokio::spawn(delivery_worker(state.clone()));
    let handle = axum_server::Handle::new();
    let shutdown = handle.clone();
    tokio::spawn(async move {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
        shutdown.graceful_shutdown(Some(Duration::from_secs(5)));
    });
    tracing::info!(%address, "be HTTPS ready");
    let portal = axum_server::bind_rustls(address, tls.clone())
        .handle(handle.clone())
        .serve(app.into_make_service_with_connect_info::<SocketAddr>());
    if let Some(api_cfg) = &config.activity_api {
        let api_address = SocketAddr::from((api_cfg.address, api_cfg.port));
        let api_app = activity_router(state);
        tracing::info!(address = %api_address, hostname = %api_cfg.hostname, "activity API HTTPS ready");
        let activity_server = axum_server::bind_rustls(api_address, tls)
            .handle(handle.clone())
            .serve(api_app.into_make_service_with_connect_info::<SocketAddr>());
        let result = tokio::try_join!(portal, activity_server);
        handle.graceful_shutdown(Some(Duration::from_secs(5)));
        worker.abort();
        result?;
    } else {
        let result = portal.await;
        worker.abort();
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cors_preflights_and_responses() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let app = Router::new()
            .route(
                "/api/me",
                get(|| async { StatusCode::OK }).patch(|| async { StatusCode::NO_CONTENT }),
            )
            .layer(cors());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/me", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // This loopback HTTP test must not depend on system CA roots in the Nix sandbox.
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([])
            .build()
            .unwrap();
        for origin in [
            "https://app.scg.sh",
            "https://app.skku.ac.kr:8443",
            "https://scg.sh.evil.example",
        ] {
            let allowed = allowed_origin(&HeaderValue::from_str(origin).unwrap());
            let preflight = client
                .request(Method::OPTIONS, &url)
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "PATCH")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                .send()
                .await
                .unwrap();
            assert_eq!(preflight.status(), StatusCode::OK);
            assert_eq!(
                preflight
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                allowed.then_some(origin)
            );
            assert!(
                preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS]
                    .to_str()
                    .unwrap()
                    .contains("PATCH")
            );
            assert_eq!(
                preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
                "content-type"
            );
            for method in [Method::GET, Method::PATCH] {
                let response = client
                    .request(method, &url)
                    .header(header::ORIGIN, origin)
                    .send()
                    .await
                    .unwrap();
                assert!(response.status().is_success());
                assert_eq!(
                    response
                        .headers()
                        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                        .and_then(|v| v.to_str().ok()),
                    allowed.then_some(origin)
                );
                assert!(
                    !response
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                );
                assert!(response.headers().contains_key(header::VARY));
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn activity_api_enforces_host_source_method_and_routes() {
        let config: Config = serde_json::from_value(json!({
            "hostname": "router.scg.sh",
            "address": "10.0.0.1",
            "domain": "home.arpa",
            "state_dir": "/unused",
            "socket": "/nonexistent-router-test.sock",
            "lease_file": "/unused",
            "ip": "/does-not-exist",
            "nft": "/does-not-exist",
            "activity": {"idle_seconds": 300, "retention_days": 30},
            "reserved_names": [],
            "internal_networks": [],
            "upstreams": {},
            "ingresses": {},
            "activity_api": {
                "hostname": "activity.router.scg.sh",
                "address": "127.0.0.1",
                "port": 443,
                "allowed_sources": ["127.0.0.1/32"]
            }
        }))
        .unwrap();
        let state = WebState {
            config: Arc::new(config),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                activity_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([])
            .build()
            .unwrap();

        // Wrong Host rejected with 421.
        let wrong_host = client
            .get(format!("http://{addr}/api/activity/abc"))
            .header(header::HOST, "router.scg.sh")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_host.status(), StatusCode::MISDIRECTED_REQUEST);

        // Non-GET/HEAD method rejected with 405.
        let wrong_method = client
            .post(format!("http://{addr}/api/activity/abc"))
            .header(header::HOST, "activity.router.scg.sh")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);

        // Management routes are not mounted on the activity API listener.
        let mgmt = client
            .get(format!("http://{addr}/api/me"))
            .header(header::HOST, "activity.router.scg.sh")
            .send()
            .await
            .unwrap();
        assert_eq!(mgmt.status(), StatusCode::NOT_FOUND);

        // Valid Host and source reaches activity handler (503 here since test has no controller socket).
        let ok_route = client
            .get(format!("http://{addr}/api/activity/abc"))
            .header(header::HOST, "activity.router.scg.sh")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_route.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(ok_route.headers()["cache-control"], "no-store");

        server.abort();
    }

    #[tokio::test]
    async fn activity_api_rejects_disallowed_source_ip() {
        let config: Config = serde_json::from_value(json!({
            "hostname": "router.scg.sh",
            "address": "10.0.0.1",
            "domain": "home.arpa",
            "state_dir": "/unused",
            "socket": "/nonexistent-router-test.sock",
            "lease_file": "/unused",
            "ip": "/does-not-exist",
            "nft": "/does-not-exist",
            "activity": {"idle_seconds": 300, "retention_days": 30},
            "reserved_names": [],
            "internal_networks": [],
            "upstreams": {},
            "ingresses": {},
            "activity_api": {
                "hostname": "activity.router.scg.sh",
                "address": "127.0.0.1",
                "port": 443,
                "allowed_sources": ["192.0.2.10/32"]
            }
        }))
        .unwrap();
        let state = WebState {
            config: Arc::new(config),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                activity_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([])
            .build()
            .unwrap();
        let blocked = client
            .get(format!("http://{addr}/api/activity/abc"))
            .header(header::HOST, "activity.router.scg.sh")
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
        server.abort();
    }

    #[test]
    fn cors_origin_domain_boundaries() {
        for origin in [
            "https://scg.sh",
            "https://router.scg.sh",
            "https://a.b.scg.sh",
            "http://skku.ac.kr",
            "https://portal.skku.ac.kr:8443",
            "http://dev.scg.sh:5173",
            "https://SCG.SH",
        ] {
            assert!(
                allowed_origin(&HeaderValue::from_str(origin).unwrap()),
                "{origin}"
            );
        }
        for origin in [
            "null",
            "https://evilscg.sh",
            "https://ev il.scg.sh",
            "https://evilskku.ac.kr",
            "https://scg.sh.evil.example",
            "https://scg.sh@evil.example",
            "https://evil.example@scg.sh",
            "https://scg.sh/",
            "https://scg.sh/path",
            "https://scg.sh?query",
            "https://scg.sh#fragment",
            "ftp://scg.sh",
            "scg.sh",
            "https://localhost:5173",
            "https://10.0.0.1",
        ] {
            assert!(
                !allowed_origin(&HeaderValue::from_str(origin).unwrap()),
                "{origin}"
            );
        }
    }
}
