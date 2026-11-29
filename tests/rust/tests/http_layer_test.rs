//! HTTP-layer oneshot test — the first router-level test in the repo.
//!
//! Drives the Router assembled by `_router::routes::router()` directly via
//! `tower::ServiceExt::oneshot`: no port, no DB. Every case short-circuits in
//! the middleware / entry layer (401 / 403 / 413 / 404 / JWKS), so none of
//! them depend on a live database — route mounting, the auth middleware
//! chain, the #135 security response headers, the 16 MiB body limit, the
//! unconfigured-CORS path, and the #134 WS handshake auth contract are all
//! exercised without touching handler-internal business paths.
//!
//! The `/ws` Socket.IO context (Java's `socketio.context: /ws`) is covered at
//! the end: engine.io handshakes on the default context path reach Socket.IO
//! through the context layer (polling OPEN packet; the websocket 101 upgrade
//! passes through with its `Sec-WebSocket-Accept` intact — oneshot never
//! completes a real upgrade), the bare `GET /ws/` probe, the raw endpoint
//! staying on the router, the handshake auth contract over a polling
//! session, and the `WS_SOCKETIO_PATH` override.
//!
//! Two planned cases had to be adapted to how axum 0.8 actually behaves
//! (found by reading the route table and the axum source, not assumed):
//!
//! - `POST /api/area/add` is actually a **PUT** route
//!   (`packages/router/src/routes/api/area/mod.rs`); a POST there would be
//!   rejected with 405 by method routing before the auth layer ever runs.
//! - The >16 MiB 413 case targets `/system/user/register/qq` (public, `Json`
//!   extractor) instead of `/oauth/token`: the oauth handler consumes its
//!   body via `Option<Multipart>` and maps read failures to a custom 400, so
//!   the router-level `DefaultBodyLimit` rejection (413) can never surface
//!   there. Both routes sit under the same router-level limit layer.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, Request, StatusCode, header},
};
use tower::ServiceExt;

/// Test JWT secret: set at the start of every test (idempotent, same value).
/// ≥32 chars so it would also satisfy the startup strength check if that
/// ever applies to tests.
const TEST_JWT_SECRET: &str = "http-layer-test-secret-0123456789abcdef";

/// Serializes every test that reads or toggles `WS_AUTH_REQUIRED`: the variable
/// is process-global and the handshake key (`ws_handshake_key`, shared by the
/// raw endpoint and the Socket.IO channel) reads it on every call. Async-aware
/// because a test must hold it across the awaits of its whole flow.
static WS_AUTH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serializes every test that sets or removes `WS_SOCKETIO_PATH`: the context
/// layer reads the variable once, while it is being mounted, so only that
/// synchronous section needs the lock (it is never held across an await).
static SOCKETIO_PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Common setup for every test in this binary: install the process-level
/// rustls CryptoProvider (the same call `main.rs` makes before building
/// anything — `router()` constructs reqwest clients for the CDN proxy at
/// assembly time, and with the workspace's provider-less rustls build they
/// panic without a process default, "No provider set"), then set the
/// process-wide JWT secret before anything touches the lazy key material
/// (`_utils::jwt::JWT_KEYS` panics without it).
fn setup() {
    // Idempotent at the process level: install_default() errs when a
    // provider is already installed (a parallel test may have won the race)
    // — that's success for our purposes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: every test in this binary sets the SAME value before any JWT
    // operation, so whichever test initializes the process-wide lazy keys
    // first, the captured value is deterministic (edition 2024 marks
    // set_var unsafe because concurrent readers could race).
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
}

/// mock 连接：HTTP 层测试只验证中间件短路与路由挂载，业务路径永不触达；
/// 无 mock 时构建 router 需要活库，会把这类测试打死在 CI 无 DB job 上。
/// Redis / MinIO 留 `None`（可选降级路径），401 短路仍由全局非阻塞读取
/// （未初始化即拒）产生，不经这份 mock。
fn mock_db() -> _router::routes::SharedDb {
    std::sync::Arc::new(_database::DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        redis_conn: None,
        minio_conn: None,
    })
}

/// Build a fresh Router. Route assembly is pure table building (no DB, no
/// network); each test builds its own because `oneshot` consumes the service.
async fn router() -> Router {
    _router::routes::router(mock_db())
        .await
        .expect("failed to assemble router")
}

/// Inject the `ConnectInfo` extension a real listener would provide
/// (`into_make_service_with_connect_info` in `main.rs`). Handlers whose first
/// extractor is `ConnectInfo<SocketAddr>` (oauth, register_qq) need it.
fn with_connect_info(req: Request<Body>) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .extensions
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 38000))));
    Request::from_parts(parts, body)
}

/// 1. Write endpoint without a token → 401 (auth middleware short-circuits).
///
/// NOTE: `/api/area/add` is mounted as PUT — see the module docs.
#[tokio::test]
async fn write_endpoint_without_token_is_401() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/area/add")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // The 401 body is the R-wrapped CommonResponse contract (real status
    // code so the frontend can trigger logout, JSON body for the message).
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(v["error"], serde_json::Value::Bool(true));
    assert_eq!(v["errorStatus"], serde_json::json!(401));
    assert_eq!(v["message"], "No Authorization header found");
}

/// 2. Garbage bearer token → 401, with the fixed message that does not echo
/// internal verification errors (algorithm/signature details).
#[tokio::test]
async fn write_endpoint_with_garbage_token_is_401() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/area/add")
                .header(header::AUTHORIZATION, "Bearer garbage")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(v["error"], serde_json::Value::Bool(true));
    assert_eq!(v["message"], "Invalid or expired token");
}

/// 3. JWKS is a public endpoint: 200 with a JSON `keys` array, and the #135
/// security response headers (`X-Content-Type-Options: nosniff`,
/// `Referrer-Policy: no-referrer`) are present on every response.
#[tokio::test]
async fn jwks_is_public_with_security_headers() {
    setup(); // jwks() touches the lazy key material even in HS256 mode
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/.well-known/jwks.json")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);

    // #135: overriding (per-response) security headers.
    assert_eq!(
        resp.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .expect("x-content-type-options present"),
        "nosniff"
    );
    assert_eq!(
        resp.headers()
            .get(header::REFERRER_POLICY)
            .expect("referrer-policy present"),
        "no-referrer"
    );

    // HS256 mode (no RSA key configured) publishes an EMPTY key set — the
    // array must exist, the HMAC secret must not leak.
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    let keys = v
        .get("keys")
        .and_then(|k| k.as_array())
        .expect("body has a keys array");
    assert!(keys.is_empty(), "HS256 mode must not publish key material");
}

/// 4. Body above the 16 MiB `DefaultBodyLimit` → 413 Payload Too Large.
///
/// Target is the public `/system/user/register/qq` (JSON extractor) — see
/// the module docs for why `/oauth/token` cannot surface this rejection.
#[tokio::test]
async fn oversized_body_is_413() {
    setup();
    let app = router().await;

    let oversized = vec![b'x'; 17 * 1024 * 1024]; // 17 MiB > 16 MiB limit
    let req = Request::builder()
        .method("POST")
        .uri("/system/user/register/qq")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(oversized))
        .expect("build request");

    let resp = app
        .oneshot(with_connect_info(req))
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// 5. Unconfigured CORS sends no `Access-Control-Allow-Origin`: without
/// `CORS_ALLOW_ORIGIN` the browser's default same-origin policy applies.
///
/// Only the unconfigured path is tested: the env var is process-global and
/// tokio tests in one binary run in parallel, so a configured-origin case
/// would race every other test that builds a Router (they would read a
/// half-configured CORS layer).
#[tokio::test]
async fn unconfigured_cors_sends_no_allow_origin_header() {
    // SAFETY: no test in this binary ever sets CORS_ALLOW_ORIGIN; removing
    // it only makes "unset" deterministic even when the ambient environment
    // happens to carry one.
    unsafe { std::env::remove_var("CORS_ALLOW_ORIGIN") };
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/.well-known/jwks.json")
                .header(header::ORIGIN, "https://example.com")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "no CORS headers may be sent when CORS_ALLOW_ORIGIN is unset"
    );
}

/// 6. WS handshake auth contract (#134): missing token → 401, garbage
/// token → 401.
///
/// The 401/403 decisions live in `ws_handshake_key`, asserted directly
/// here: a oneshot request has no real connection upgrade
/// (`hyper::upgrade::OnUpgrade` has no public constructor), so axum's
/// `WebSocketUpgrade` extractor rejects any non-upgrade request before the
/// handler — and its auth — ever runs. A router-level call is kept as a
/// mounting smoke check (400 from the WS extractor, not 404).
#[tokio::test]
async fn ws_handshake_auth_rejects_missing_and_garbage_tokens() {
    setup();

    // `WS_AUTH_REQUIRED` is process-global and the socket.io handshake tests
    // below toggle it: every reader in this binary goes through the same lock.
    let _serial = WS_AUTH_LOCK.lock().await;
    // SAFETY: an ambient `WS_AUTH_REQUIRED=false` would flip the contract under
    // test (auth on by default); the removal is serialized by WS_AUTH_LOCK.
    unsafe { std::env::remove_var("WS_AUTH_REQUIRED") };

    // Missing token (neither Authorization header nor ?token=).
    let db = mock_db();
    let err = _router::routes::ws::ws_handshake_key(db.as_ref(), &HeaderMap::new(), None, "123")
        .await
        .expect_err("handshake without a token must be rejected");
    assert_eq!(err, StatusCode::UNAUTHORIZED);

    // Garbage query token (?token=garbage — the browser-side channel). The
    // mock connection stays untouched here: JWT decode fails before any DB
    // lookup in oauth_parse_token.
    let err = _router::routes::ws::ws_handshake_key(
        db.as_ref(),
        &HeaderMap::new(),
        Some("garbage".into()),
        "123",
    )
    .await
    .expect_err("handshake with a garbage token must be rejected");
    assert_eq!(err, StatusCode::UNAUTHORIZED);

    // Mounting smoke check: the route exists (not 404); the 400 is axum's
    // WS-extractor rejection for a request without upgrade headers.
    let app = router().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/ws/123")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// 7. Unknown path → the fallback: Spring Boot `BasicErrorController`-shaped
/// 404 JSON (the Java gateway / MVC answer for an unmapped path), no longer the
/// old 501 text. Header/body details live in `http_framework_test.rs`.
#[tokio::test]
async fn unknown_path_hits_404_fallback() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/nonexistent")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("fallback body is JSON");
    assert_eq!(v["status"], serde_json::json!(404));
    assert_eq!(v["error"], "Not Found");
    assert_eq!(v["message"], "");
    assert_eq!(v["path"], "/nonexistent");
}

/// 8. `/health` never panics on a non-database environment: the mock
/// connection answers every query with a "no canned result" error, which the
/// probe maps to `db: false` → 503, and the documented JSON shape is still
/// produced in oneshot mode (no live Postgres in this test binary).
#[tokio::test]
async fn health_reports_unavailable_database_as_503_json() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("health body is JSON");
    assert_eq!(v["status"], "unavailable");
    assert_eq!(v["db"], false);
    assert!(
        v["redis"].is_null(),
        "unset Redis must be reported as null: {v}"
    );
}

/// 9. `/metrics` renders Prometheus text and exposes the HTTP request counter
/// plus the latency histogram recorded by the outermost access-log middleware
/// (the /health probe above is already counted by the time this scrape runs).
#[tokio::test]
async fn metrics_renders_prometheus_text() {
    setup();
    let app = router().await;

    // Record one request first: the counter is incremented in on_response of
    // the outermost access-log middleware, i.e. before this oneshot returns.
    let probe = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");
    assert_eq!(probe.status(), StatusCode::SERVICE_UNAVAILABLE);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .expect("content-type header")
        .to_str()
        .expect("content-type is UTF-8");
    assert!(
        content_type.starts_with("text/plain"),
        "unexpected content type: {content_type}"
    );

    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let text = String::from_utf8(body.to_vec()).expect("metrics body is UTF-8");
    assert!(
        text.contains("# TYPE http_requests_total counter"),
        "request counter missing from scrape:\n{text}"
    );
    assert!(
        text.contains("# TYPE http_request_duration_seconds histogram"),
        "latency histogram missing from scrape:\n{text}"
    );
}

// ── `/ws` Socket.IO context ─────────────────────────────────────────────────
//
// Java serves Socket.IO at context `/ws` (`socketio.context`); the Rust
// backend serves it on the same path by default, sharing `/ws` with the raw
// endpoint `GET /ws/{userId}`. These tests assemble the stack exactly as
// `main.rs` does — the route table wrapped in the context layer — and drive
// it oneshot. engine.io polling needs no connection upgrade, so the whole
// handshake (engine.io OPEN → socket.io CONNECT) runs for real here.

/// Wrap the route table in the `/ws` Socket.IO context layer on the default
/// context path, exactly as `main.rs` does.
///
/// SAFETY: `WS_SOCKETIO_PATH` is only touched under `SOCKETIO_PATH_LOCK`, and
/// no test leaves it set; removing it only makes the default deterministic
/// even when the ambient environment carries one.
fn with_socketio(base: Router) -> Router {
    let _serial = SOCKETIO_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::remove_var("WS_SOCKETIO_PATH") };
    _router::routes::socketio_layer(base, mock_db())
        .expect("failed to mount the /ws Socket.IO context")
}

/// Minimal `GET` with an empty body.
fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("build request")
}

/// RFC 6455 upgrade request using the sample key of RFC 6455 §1.3, whose
/// accept key is `s3pPLMBiTxaQ9kYGzzhZRbK+xOo=`.
fn ws_upgrade(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .body(Body::empty())
        .expect("build request")
}

async fn body_string(res: axum::response::Response) -> String {
    let bytes = to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("body is UTF-8")
}

/// Open an engine.io v4 polling session on the context path with the
/// frontend-shaped query (custom query on the handshake URL); returns the
/// engine.io `sid` read from the OPEN packet.
async fn open_polling_session(app: &Router, user_id: &str) -> String {
    let res = app
        .clone()
        .oneshot(get(&format!(
            "/ws/?EIO=4&transport=polling&userId={user_id}"
        )))
        .await
        .expect("call router");
    assert_eq!(res.status(), StatusCode::OK);
    let open = body_string(res).await;
    let packet: serde_json::Value =
        serde_json::from_str(open.strip_prefix('0').unwrap_or_default())
            .unwrap_or_else(|e| panic!("engine.io OPEN packet expected, got {open:?}: {e}"));
    packet["sid"]
        .as_str()
        .expect("OPEN packet carries the sid")
        .to_string()
}

/// URL shape of an engine.io session request after the handshake. Clients
/// differ: socket.io-client and python-socketio stay on the context root
/// (`/ws/?...&sid=`), other engine.io clients put the sid in a path segment
/// (`/ws/<sid>/?...`). The deeper shape is the one the dispatch rule has to
/// tell apart from the raw endpoint `/ws/{userId}` — it is Socket.IO traffic
/// only because it carries the engine.io params.
#[derive(Clone, Copy)]
enum SessionShape {
    Root,
    Deep,
}

fn session_uri(shape: SessionShape, sid: &str) -> String {
    match shape {
        SessionShape::Root => format!("/ws/?EIO=4&transport=polling&sid={sid}"),
        SessionShape::Deep => format!("/ws/{sid}/?EIO=4&transport=polling&sid={sid}"),
    }
}

/// Send the socket.io CONNECT packet (`40`, namespace `/`) on an engine.io
/// polling session — what socket.io-client does right after the handshake.
async fn post_socketio_connect(app: &Router, shape: SessionShape, sid: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(session_uri(shape, sid))
        .header(header::CONTENT_TYPE, "text/plain;charset=UTF-8")
        .body(Body::from("40"))
        .expect("build request");
    let res = app.clone().oneshot(req).await.expect("call router");
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_string(res).await, "ok");
}

/// One engine.io polling GET on an open session. Returns the payload, or
/// `None` when no packet arrived within the window (the pending poll is simply
/// dropped — the server releases its session lock when the request future is
/// dropped, so later polls keep working).
async fn poll_once(app: &Router, shape: SessionShape, sid: &str) -> Option<String> {
    let poll = app.clone().oneshot(get(&session_uri(shape, sid)));
    match tokio::time::timeout(Duration::from_millis(300), poll).await {
        Ok(Ok(res)) => Some(body_string(res).await),
        Ok(Err(_)) => panic!("call router"),
        Err(_elapsed) => None,
    }
}

/// 10. The `/ws` context serves engine.io on Java's context path: the polling
/// handshake (frontend-shaped URL) answers the engine.io OPEN packet, and the
/// websocket handshake answers 101 with its headers intact — the upgrade
/// response passes through the context layer untouched. The polling-to-
/// websocket upgrade request sits on a deeper path (`/ws/<sid>/?...`) and
/// must reach Socket.IO just the same.
#[tokio::test]
async fn socketio_context_serves_engine_io_handshakes_at_ws() {
    setup();
    let app = with_socketio(router().await);

    let sid = open_polling_session(&app, "42").await;
    assert!(!sid.is_empty(), "engine.io session id");

    let res = app
        .clone()
        .oneshot(ws_upgrade("/ws/?EIO=4&transport=websocket&userId=42"))
        .await
        .expect("call router");
    assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        res.headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok()),
        Some("websocket")
    );
    assert_eq!(
        res.headers()
            .get(header::SEC_WEBSOCKET_ACCEPT)
            .and_then(|v| v.to_str().ok()),
        Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
    );

    // Polling → websocket upgrade: same engine.io session, deeper path.
    let res = app
        .oneshot(ws_upgrade(&format!(
            "/ws/{sid}/?EIO=4&transport=websocket&sid={sid}"
        )))
        .await
        .expect("call router");
    assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        res.headers()
            .get(header::SEC_WEBSOCKET_ACCEPT)
            .and_then(|v| v.to_str().ok()),
        Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "the upgrade request on /ws/<sid>/ must reach Socket.IO"
    );
}

/// 11. A bare `GET /ws/` (no engine.io params) is the context's engine.io
/// endpoint, so engine.io answers it: 400 with a JSON error — the same status
/// and body family Java gives the `ws.endpoint.probe` scenario. It must not
/// fall through to the router's unknown-route response.
#[tokio::test]
async fn socketio_context_bare_probe_is_400_json() {
    setup();
    let app = with_socketio(router().await);

    let res = app.oneshot(get("/ws/")).await.expect("call router");
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        res.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        body_string(res).await,
        r#"{"code":"0","message":"Transport unknown"}"#
    );
}

/// 12. The context layer leaves router responses untouched: the raw endpoint
/// `GET /ws/{userId}` (with and without the `?token=` channel, in both shapes
/// axum can answer oneshot — a plain GET is the WS-extractor 400, an upgrade
/// request is 426 since oneshot has no upgrade state) and paths outside the
/// context answer exactly as they do without the Socket.IO layer. The
/// fallback's own status is not pinned here (it belongs to the route table);
/// only the raw-endpoint statuses are.
#[tokio::test]
async fn socketio_context_leaves_router_responses_untouched() {
    setup();
    let plain = router().await;
    let contextual = with_socketio(router().await);

    // `(uri, request builder, status without the Socket.IO layer)`
    type Case = (&'static str, fn(&str) -> Request<Body>, Option<StatusCode>);
    let cases: [Case; 5] = [
        ("/ws/123", get, Some(StatusCode::BAD_REQUEST)),
        ("/ws/123?token=abc", get, Some(StatusCode::BAD_REQUEST)),
        (
            "/ws/123?token=abc",
            ws_upgrade,
            Some(StatusCode::UPGRADE_REQUIRED),
        ),
        ("/wsfoo", get, None),
        ("/nonexistent", get, None),
    ];
    for (uri, make, expected) in cases {
        let baseline = plain.clone().oneshot(make(uri)).await.expect("call router");
        if let Some(expected) = expected {
            assert_eq!(baseline.status(), expected, "{uri}: raw endpoint contract");
        }
        let baseline = (baseline.status(), body_string(baseline).await);

        let res = contextual
            .clone()
            .oneshot(make(uri))
            .await
            .expect("call router");
        let status = res.status();
        let body = body_string(res).await;
        assert_eq!(
            (status, body.clone()),
            baseline,
            "{uri}: the context layer must not alter router responses"
        );
        assert!(
            !body.contains("Transport unknown"),
            "{uri}: request was swallowed by engine.io"
        );
    }
}

/// 13. The frontend-shaped handshake succeeds on `/ws` when auth is off
/// (`WS_AUTH_REQUIRED=false`, the documented Java pass-filter equivalent):
/// `io(origin, { path: '/ws', query: { userId } })` carries no token. A
/// targeted push then reaches the socket as the `message` event, payload =
/// the `W<T>` envelope as a JSON string.
#[tokio::test]
async fn socketio_frontend_shaped_handshake_connects_when_auth_is_off() {
    setup();
    let _serial = WS_AUTH_LOCK.lock().await;
    // SAFETY: WS_AUTH_LOCK serializes every reader of WS_AUTH_REQUIRED in
    // this binary.
    unsafe { std::env::set_var("WS_AUTH_REQUIRED", "false") };

    let user = "sio_ctx_ok";
    let shape = SessionShape::Root;
    let app = with_socketio(router().await);
    let sid = open_polling_session(&app, user).await;
    post_socketio_connect(&app, shape, &sid).await;

    // The connect handler registers the socket asynchronously: keep pushing
    // until the event comes back (a push that loses the race is dropped).
    let (mut connected, mut delivered) = (false, None);
    for _ in 0..20 {
        _functions::functions::ws::ws_send_to_users(
            &[user.to_string()],
            "MarkerAdded",
            serde_json::json!({ "id": 7 }),
        );
        if let Some(payload) = poll_once(&app, shape, &sid).await {
            for packet in payload.split('\x1e') {
                if packet.starts_with("40") {
                    connected = true;
                }
                if packet.starts_with("42") {
                    delivered = Some(packet.to_string());
                }
            }
        }
        if connected && delivered.is_some() {
            break;
        }
    }
    assert!(connected, "the socket.io CONNECT ack was never delivered");
    let event = delivered.expect("the pushed event was never delivered");
    // socket.io EVENT packet: `42[<event>, <args...>]`
    let args: serde_json::Value = serde_json::from_str(&event[2..])
        .unwrap_or_else(|e| panic!("EVENT packet carries a JSON array, got {event:?}: {e}"));
    assert_eq!(args[0], "message");
    let envelope: serde_json::Value = serde_json::from_str(
        args[1]
            .as_str()
            .expect("the payload is the envelope as a JSON string"),
    )
    .expect("envelope is a JSON string");
    assert_eq!(envelope["event"], "MarkerAdded");
    assert_eq!(envelope["data"], serde_json::json!({ "id": 7 }));
}

/// 14. Aligning the path does not weaken the handshake auth: on `/ws`, a
/// frontend-shaped handshake without a token is rejected by default
/// (`WS_AUTH_REQUIRED` unset). Java connecting anonymously (the parity
/// report's `ws.handshake.without-token`) is a deliberate deviation. The
/// engine.io and socket.io CONNECT acks precede the application-level check
/// — same as Java's connect listener, which disconnects after the fact — so
/// the observable contract is: the CONNECT ack arrives, the server then
/// disconnects the socket (`41`), and nothing is ever pushed to the rejected
/// identity. The session requests use the deeper `/ws/<sid>/?...` shape, so
/// this also proves that shape is Socket.IO traffic end to end.
#[tokio::test]
async fn socketio_handshake_without_token_is_rejected_by_default() {
    setup();
    let _serial = WS_AUTH_LOCK.lock().await;
    // SAFETY: an ambient `WS_AUTH_REQUIRED=false` would flip the contract
    // under test (auth on by default); the removal is serialized by
    // WS_AUTH_LOCK.
    unsafe { std::env::remove_var("WS_AUTH_REQUIRED") };

    let user = "sio_ctx_denied";
    let shape = SessionShape::Deep;
    let app = with_socketio(router().await);
    let sid = open_polling_session(&app, user).await;
    post_socketio_connect(&app, shape, &sid).await;

    let (mut connected, mut disconnected, mut packets) = (false, false, Vec::new());
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::Instant::now() < deadline && !(connected && disconnected) {
        _functions::functions::ws::ws_send_to_users(
            &[user.to_string()],
            "MarkerAdded",
            serde_json::json!(7),
        );
        if let Some(payload) = poll_once(&app, shape, &sid).await {
            for packet in payload.split('\x1e').filter(|p| !p.is_empty()) {
                connected |= packet.starts_with("40");
                disconnected |= packet.starts_with("41");
                packets.push(packet.to_string());
            }
        }
    }
    assert!(
        connected,
        "the socket.io CONNECT ack never arrived on /ws/<sid>/: {packets:?}"
    );
    assert!(
        disconnected,
        "the server never disconnected the rejected socket: {packets:?}"
    );
    assert!(
        !packets.iter().any(|p| p.contains("MarkerAdded")),
        "a rejected identity received a push: {packets:?}"
    );
}

/// 15. `WS_SOCKETIO_PATH` still moves the context: with the pre-2026-11-29
/// default `/socket.io`, engine.io is served there and `/ws/` is back on the
/// router (a plain route-table answer, not an engine.io packet).
#[tokio::test]
async fn socketio_context_path_override_moves_the_channel() {
    setup();
    let base = router().await;
    let app = {
        // The variable is read once, while the layer is mounted: the lock is
        // only held around that synchronous section, never across an await.
        let _serial = SOCKETIO_PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: WS_SOCKETIO_PATH is only touched under SOCKETIO_PATH_LOCK.
        unsafe { std::env::set_var("WS_SOCKETIO_PATH", "/socket.io") };
        let mounted = _router::routes::socketio_layer(base, mock_db());
        unsafe { std::env::remove_var("WS_SOCKETIO_PATH") };
        mounted.expect("failed to mount the /socket.io Socket.IO context")
    };

    let res = app
        .clone()
        .oneshot(get("/socket.io/?EIO=4&transport=polling"))
        .await
        .expect("call router");
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        body_string(res).await.starts_with("0{\"sid\":\""),
        "engine.io OPEN packet expected on /socket.io/"
    );

    let res = app
        .clone()
        .oneshot(get("/socket.io/"))
        .await
        .expect("call router");
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_string(res).await,
        r#"{"code":"0","message":"Transport unknown"}"#
    );

    // `/ws/` is no longer the context: it answers exactly like the route
    // table alone (the fallback's status is the route table's business).
    let baseline = router()
        .await
        .oneshot(get("/ws/?EIO=4&transport=polling"))
        .await
        .expect("call router");
    let baseline = (baseline.status(), body_string(baseline).await);
    let res = app
        .oneshot(get("/ws/?EIO=4&transport=polling"))
        .await
        .expect("call router");
    let status = res.status();
    let body = body_string(res).await;
    assert_eq!((status, body.clone()), baseline);
    assert!(
        !body.contains("\"sid\""),
        "/ws/ still reached engine.io with the context moved away: {body:?}"
    );
}
