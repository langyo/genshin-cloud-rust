//! HTTP framework-layer oneshot test — wire parity with the Java stack's
//! framework defaults (Spring Boot 2.3.12 + Spring Security 5.3.9), for the
//! behaviour that is shared by every route rather than owned by a domain.
//!
//! Like `http_layer_test.rs` this drives the Router assembled by
//! `_router::routes::router()` through `tower::ServiceExt::oneshot` (no port,
//! no DB), so every case has to short-circuit before any business path that
//! needs the database. Covered contract (`packages/router/src/framework.rs`):
//!
//! - the Spring Security 5.3 default response headers on every response
//!   (fixed security headers + the no-cache trio);
//! - the Spring Boot `BasicErrorController` JSON body for unknown routes (404);
//! - the same body for axum's framework-level rejections (400 / 405 / 415,
//!   with 422 normalised to 400);
//! - `Vary` only on requests that carry an `Origin` header.
//!
//! Auth-related cases (401 / 403) stay in `http_layer_test.rs`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
    middleware::from_fn,
    response::Response,
    routing::get,
};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Test JWT secret: set at the start of every test (same value everywhere).
/// ≥32 chars so it would also satisfy the startup strength check.
const TEST_JWT_SECRET: &str = "http-layer-test-secret-0123456789abcdef";

/// The Spring Security 5.3 `HeadersConfigurer` default set, as observed on the
/// Java side on every response (all statuses): three no-cache headers plus
/// four security headers.
const SPRING_SECURITY_HEADERS: [(&str, &str); 7] = [
    (
        "cache-control",
        "no-cache, no-store, max-age=0, must-revalidate",
    ),
    ("pragma", "no-cache"),
    ("expires", "0"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("x-xss-protection", "1; mode=block"),
];

/// Common setup for every test in this binary: install the process-level
/// rustls CryptoProvider (`router()` builds reqwest clients at assembly time)
/// and the JWT secret the lazy key material needs, and make "unconfigured
/// CORS" deterministic even when the ambient environment carries the variable.
fn setup() {
    // Idempotent at the process level: install_default() errs when a provider
    // is already installed (a parallel test may have won the race) — that's
    // success for our purposes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: every test in this binary sets the SAME value before any JWT
    // operation, so whichever test initializes the process-wide lazy keys
    // first, the captured value is deterministic (edition 2024 marks set_var
    // unsafe because concurrent readers could race).
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
    // SAFETY: no test in this binary ever sets CORS_ALLOW_ORIGIN (the
    // configured branch is covered through the env-free `cors_layer_from` on
    // a toy router below), so removing it only makes "unset" deterministic.
    unsafe { std::env::remove_var("CORS_ALLOW_ORIGIN") };
}

/// Mock connection so the router can be assembled without a live database
/// (same shape as `http_layer_test.rs`); no case here reaches it.
fn mock_db() -> _router::routes::SharedDb {
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        redis_conn: None,
        minio_conn: None,
    })
}

async fn router() -> Router {
    _router::routes::router(mock_db())
        .await
        .expect("failed to assemble router")
}

/// Inject the `ConnectInfo` extension a real listener would provide: handlers
/// whose first extractor is `ConnectInfo<SocketAddr>` (register_qq) need it
/// before their `Json` extractor can reject anything.
fn with_connect_info(req: Request<Body>) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .extensions
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 38000))));
    Request::from_parts(parts, body)
}

/// Body-less GET request.
fn plain_get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("build request")
}

/// Header value of `resp` as `&str` (None when absent or non-UTF-8).
fn header_of<'r>(resp: &'r Response, name: &str) -> Option<&'r str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

fn assert_no_vary(resp: &Response, context: &str) {
    assert!(
        !resp.headers().contains_key(header::VARY),
        "{context}: `Vary` must be absent, got {:?}",
        resp.headers().get(header::VARY)
    );
}

/// Every response carries the full Spring Security default set, each header
/// exactly once (no duplicated values from stacked layers).
fn assert_security_headers(resp: &Response, context: &str) {
    for (name, value) in SPRING_SECURITY_HEADERS {
        let values: Vec<&str> = resp
            .headers()
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(values, [value], "{context}: header `{name}`");
    }
}

/// Asserts the Spring Boot `BasicErrorController` body contract and returns
/// the parsed JSON:
///
/// ```text
/// {"timestamp":"<ISO-8601 UTC, ms, +00:00>","status":<n>,"error":"<reason>",
///  "message":"","path":"<request path>"}
/// ```
///
/// — five keys in that order, `content-type: application/json`, and a
/// `content-length` that matches the body actually sent.
async fn assert_spring_error(resp: Response, status: u16, reason: &str, path: &str) -> Value {
    let context = format!("{status} {path}");
    assert_security_headers(&resp, &context);
    assert_eq!(resp.status().as_u16(), status, "{context}: status");
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("application/json"),
        "{context}: content-type"
    );

    let content_length = header_of(&resp, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| panic!("{context}: content-length must be set"));
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(
        content_length,
        body.len(),
        "{context}: content-length must match the body"
    );

    // Key order is part of the Jackson contract — check it on the wire.
    let text = String::from_utf8(body.to_vec()).expect("spring error body is UTF-8");
    let tail = text
        .find(",\"status\":")
        .expect("status key follows timestamp");
    assert_eq!(
        &text[tail..],
        format!(
            ",\"status\":{status},\"error\":\"{reason}\",\"message\":\"\",\"path\":\"{path}\"}}"
        ),
        "{context}: body = {text}"
    );
    assert!(
        text.starts_with("{\"timestamp\":\""),
        "{context}: body = {text}"
    );

    let v: Value = serde_json::from_str(&text).expect("spring error body is JSON");
    assert_eq!(v.as_object().map(|o| o.len()), Some(5), "{context}: {v}");
    assert_eq!(v["status"], json!(status), "{context}: {v}");
    assert_eq!(v["error"], reason, "{context}: {v}");
    assert_eq!(v["message"], "", "{context}: {v}");
    assert_eq!(v["path"], path, "{context}: {v}");

    // Jackson's default Date format: ISO-8601, exactly 3 fractional digits,
    // UTC written as `+00:00`.
    let timestamp = v["timestamp"].as_str().expect("timestamp is a string");
    assert_eq!(timestamp.len(), 29, "{context}: timestamp {timestamp}");
    assert!(
        timestamp.ends_with("+00:00"),
        "{context}: timestamp {timestamp}"
    );
    chrono::DateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S%.3f%:z")
        .unwrap_or_else(|e| panic!("{context}: timestamp is not ISO-8601: {e}"));
    v
}

/// 1. Normal response: the full Spring Security default header set is present
/// and correct, and no `Vary` is sent to a client that sends no `Origin`.
#[tokio::test]
async fn normal_response_carries_spring_security_headers_and_no_vary() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(plain_get("/.well-known/jwks.json"))
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);
    assert_security_headers(&resp, "200 jwks");
    assert_no_vary(&resp, "200 jwks (no Origin)");
}

/// 2. Unknown route → 404 with the Spring Boot `BasicErrorController` body
/// (Java: `GET /api/__parity_not_exists__` → 404 JSON). The deliberately
/// unprovided Java domains (`/api/route/**`, `/api/punctuate/**`,
/// `/api/punctuate_audit/**`, `/v3/api-docs`) answer the same way.
#[tokio::test]
async fn unknown_route_is_spring_404_json() {
    setup();
    let app = router().await;

    for (method, path) in [
        ("GET", "/api/__parity_not_exists__"),
        ("GET", "/nonexistent"),
        ("POST", "/api/punctuate/get/page"),
        ("POST", "/api/punctuate_audit/get/page/all"),
        ("POST", "/api/route/get/page"),
        ("GET", "/v3/api-docs"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("build request");
        let resp = app.clone().oneshot(req).await.expect("call router");

        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {path}");
        assert_no_vary(&resp, &format!("{method} {path}"));
        assert_spring_error(resp, 404, "Not Found", path).await;
    }
}

/// 3. Existing path, wrong method → 405 with the Spring body; axum's `Allow`
/// header survives the rewrite and the security headers are present.
#[tokio::test]
async fn method_not_allowed_is_spring_405_json() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    // axum's `Allow` is an endpoint-independent response header and survives
    // the body rewrite.
    let allow = header_of(&resp, "allow").map(str::to_owned);
    assert_no_vary(&resp, "405 /health");
    assert_spring_error(resp, 405, "Method Not Allowed", "/health").await;
    assert_eq!(allow.as_deref(), Some("GET,HEAD"));
}

/// 4. JSON that does not deserialize into the target type — axum answers 422
/// (`JsonDataError`, text/plain) while Jackson's
/// `HttpMessageNotReadableException` is 400 on the Java side; the rewrite turns
/// it into the Spring 400 body.
#[tokio::test]
async fn json_shape_mismatch_is_rewritten_to_spring_400() {
    setup();

    // Wrong field type (number where a string is expected).
    assert_register_rejection(
        post_json(
            Some("application/json"),
            r#"{"username": 123, "password": "x"}"#,
        ),
        400,
        "Bad Request",
    )
    .await;
    // Missing required field.
    assert_register_rejection(
        post_json(Some("application/json"), r#"{"password": "x"}"#),
        400,
        "Bad Request",
    )
    .await;
    // A JSON `null` body (report case `scenario.boundary.item-null-body`).
    assert_register_rejection(
        post_json(Some("application/json"), "null"),
        400,
        "Bad Request",
    )
    .await;
}

/// 5. Syntactically broken JSON: 400 on both sides, body now Spring-shaped.
#[tokio::test]
async fn malformed_json_is_spring_400_json() {
    setup();

    assert_register_rejection(
        post_json(Some("application/json"), r#"{"username": "#),
        400,
        "Bad Request",
    )
    .await;
    assert_register_rejection(
        post_json(Some("application/json"), "not json"),
        400,
        "Bad Request",
    )
    .await;
}

/// 6. `Json` without a JSON content-type → 415 (same status as Spring's
/// `HttpMediaTypeNotSupportedException`), body now Spring-shaped.
#[tokio::test]
async fn missing_json_content_type_is_spring_415_json() {
    setup();

    let body = r#"{"username": "a", "password": "b"}"#;
    assert_register_rejection(post_json(None, body), 415, "Unsupported Media Type").await;
    assert_register_rejection(
        post_json(Some("text/plain"), body),
        415,
        "Unsupported Media Type",
    )
    .await;
}

/// 7. A non-upgrade probe of the WebSocket route: axum's `WebSocketUpgrade`
/// rejection (400 text/plain) becomes the Spring body — Java's WebSocket
/// service answers a plain probe with 400 JSON as well.
#[tokio::test]
async fn ws_probe_without_upgrade_headers_is_spring_400_json() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(plain_get("/ws/123"))
        .await
        .expect("call router");

    assert_no_vary(&resp, "400 /ws/123");
    assert_spring_error(resp, 400, "Bad Request", "/ws/123").await;
}

/// 7b. A WebSocket-handshake-shaped request: valid upgrade headers but no real
/// connection upgrade (oneshot has none), so axum's `WebSocketUpgrade` answers
/// 426 Upgrade Required — a status outside the rewrite table. The handshake
/// path is left alone: status and text body survive byte-for-byte and only the
/// header layers add to the response. (A successful 101 cannot be produced
/// without a real connection; it is outside the table as well.)
#[tokio::test]
async fn ws_handshake_shaped_request_is_not_rewritten() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/ws/123")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
    assert_security_headers(&resp, "426 /ws/123");
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("text/plain; charset=utf-8")
    );
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(
        &body[..],
        b"WebSocket request couldn't be upgraded since no upgrade state was present"
    );
}

/// One framework rejection of `POST /system/user/register/qq` — a public route
/// whose `Json` extractor rejects before any business logic runs.
async fn assert_register_rejection(req: Request<Body>, status: u16, reason: &str) {
    let app = router().await;
    let resp = app
        .oneshot(with_connect_info(req))
        .await
        .expect("call router");

    assert_no_vary(&resp, "register/qq rejection");
    assert_spring_error(resp, status, reason, "/system/user/register/qq").await;
}

fn post_json(content_type: Option<&str>, body: &'static str) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/system/user/register/qq");
    if let Some(mime) = content_type {
        builder = builder.header(header::CONTENT_TYPE, mime);
    }
    builder.body(Body::from(body)).expect("build request")
}

/// 8. Regression guard for the rewrite: normal responses pass through
/// byte-for-byte with their own content type (never treated as a rejection,
/// never re-serialised) — a JSON response and a binary one.
#[tokio::test]
async fn normal_json_and_binary_responses_are_untouched() {
    setup();
    let app = router().await;

    // JSON: HS256 mode publishes an empty key set — the exact `Json` output.
    let resp = app
        .clone()
        .oneshot(plain_get("/.well-known/jwks.json"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "content-type"), Some("application/json"));
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(&body[..], br#"{"keys":[]}"#);

    // Binary: the local dadian config is served as bzip2 (no upstream call).
    // `/cdn` is mounted after the rewrite layer, but still inside every
    // header layer.
    let resp = app
        .oneshot(plain_get("/cdn/dadian-preview.json.bz2"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(header_of(&resp, "access-control-allow-origin"), Some("*"));
    assert_no_vary(&resp, "200 /cdn (no Origin)");
    assert_security_headers(&resp, "200 /cdn/dadian-preview.json.bz2");
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert!(
        body.starts_with(b"BZh"),
        "expected a bzip2 payload, got {} bytes starting with {:?}",
        body.len(),
        &body[..body.len().min(4)]
    );
}

/// 9. `Vary`: absent without an `Origin` request header (Java's business
/// responses carry none), `Vary: origin` once the request carries one.
#[tokio::test]
async fn vary_is_sent_only_for_requests_with_origin() {
    setup();
    let app = router().await;

    let resp = app
        .clone()
        .oneshot(plain_get("/.well-known/jwks.json"))
        .await
        .expect("call router");
    assert_no_vary(&resp, "GET without Origin");

    let cross_origin = Request::builder()
        .uri("/.well-known/jwks.json")
        .header(header::ORIGIN, "https://example.com")
        .body(Body::empty())
        .expect("build request");
    let resp = app
        .clone()
        .oneshot(cross_origin)
        .await
        .expect("call router");
    assert_eq!(header_of(&resp, "vary"), Some("origin"));
    // Unconfigured CORS still grants nothing.
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );

    // `/cdn` is mounted outside the rewrite layer but inside this one.
    let cdn_cross_origin = Request::builder()
        .uri("/cdn/dadian-preview.json.bz2")
        .header(header::ORIGIN, "https://example.com")
        .body(Body::empty())
        .expect("build request");
    let resp = app
        .clone()
        .oneshot(cdn_cross_origin)
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "vary"), Some("origin"));

    // Preflight responses are short-circuited by the CORS layer, so the
    // `Vary` middleware only sees them from outside that layer.
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/api/area/get/list")
        .header(header::ORIGIN, "https://example.com")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .body(Body::empty())
        .expect("build request");
    let resp = app.clone().oneshot(preflight).await.expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "vary"), Some("origin"));

    // A bare OPTIONS (no Origin) is not a CORS request: no `Vary`.
    let resp = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");
    assert_no_vary(&resp, "OPTIONS without Origin");
}

/// 10. The env-free form of the configured CORS layer, paired with the same
/// `Vary` middleware the real router mounts: the allowed origin is echoed and
/// every Origin-bearing request varies; a request without an `Origin` gets
/// neither a CORS header nor a `Vary`.
#[tokio::test]
async fn configured_cors_allows_listed_origins_and_varies_on_origin() {
    let app = Router::new()
        .route("/", get(|| async { "ok" }))
        .layer(_router::routes::cors_layer_from(Some(vec![
            "https://app.example".to_string(),
        ])))
        .layer(from_fn(_router::framework::cors_vary));

    let with_origin = |origin: &str| {
        Request::builder()
            .uri("/")
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .expect("build request")
    };

    let resp = app
        .clone()
        .oneshot(with_origin("https://app.example"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_of(&resp, "access-control-allow-origin"),
        Some("https://app.example")
    );
    assert_eq!(header_of(&resp, "vary"), Some("origin"));

    let resp = app
        .clone()
        .oneshot(with_origin("https://other.example"))
        .await
        .expect("call router");
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert_eq!(header_of(&resp, "vary"), Some("origin"));

    let resp = app.oneshot(plain_get("/")).await.expect("call router");
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert_no_vary(&resp, "configured CORS, request without Origin");
}

/// 11. Endpoint-declared cache directives win: an endpoint that sets its own
/// `Cache-Control` (+ `Pragma`) gets no `Expires` appended — the contract
/// `/oauth/token` relies on (Java: `Cache-Control: no-store`,
/// `Pragma: no-cache`, no `Expires`).
#[tokio::test]
async fn endpoint_cache_directives_are_not_overridden() {
    let app = Router::new()
        .route(
            "/token",
            get(|| async {
                (
                    [
                        (header::CACHE_CONTROL, "no-store"),
                        (header::PRAGMA, "no-cache"),
                    ],
                    "{}",
                )
            }),
        )
        .layer(from_fn(_router::framework::cache_headers));

    let resp = app.oneshot(plain_get("/token")).await.expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "cache-control"), Some("no-store"));
    assert_eq!(header_of(&resp, "pragma"), Some("no-cache"));
    assert!(
        !resp.headers().contains_key(header::EXPIRES),
        "`Expires` must not be appended to an endpoint-declared cache policy"
    );
}
