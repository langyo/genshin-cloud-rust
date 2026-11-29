//! HTTP-layer oneshot test — the first router-level test in the repo.
//!
//! Drives the Router assembled by `_router::routes::router()` directly via
//! `tower::ServiceExt::oneshot`: no port, no DB. Every case short-circuits in the
//! middleware / entry layer (401 / 403 / 413 / 404 / JWKS / `/oauth/token` client
//! authentication), so none of them depend on a live database — route mounting,
//! the auth middleware chain, the #135 security response headers, the 16 MiB body
//! limit, the unconfigured-CORS path, the #134 WS handshake auth contract, and
//! the Java-parity auth semantics are all exercised without touching
//! handler-internal business paths. The only database involved is a sea-orm
//! `MockDatabase` with canned rows (see [`client_db`] / [`login_db`]).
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
//!   extractor) instead of `/oauth/token`: the oauth handler maps read failures
//!   to a custom 400, so the router-level `DefaultBodyLimit` rejection (413) can
//!   never surface there. Both routes sit under the same router-level limit layer.
//!
//! Auth semantics under test mirror the Java deployment (gateway `dev-single` +
//! Spring Security OAuth2 2.3.x); every case names the Java component it tracks:
//!
//! - Protected endpoint without an `Authorization` header: `/api/**` → 401 +
//!   bare `Bearer` challenge (resource-server entry point), everything else →
//!   403 (gateway `TokenConvertFilter`); both with an **empty** body.
//! - Present but invalid token → 401 + `invalid_token` challenge, empty body.
//! - Role below the extractor's threshold → 403, empty body (`SecurityFilter`).
//! - `/oauth/token` without valid **client** credentials → 401, never a token
//!   (`BasicAuthenticationEntryPoint` / `OAuth2AuthenticationEntryPoint`).

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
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

/// Obviously fake OAuth client credentials for the token-endpoint cases
/// （敏感信息红线：真实前端的 client id / secret 绝不进代码 / 测试）。
const TEST_CLIENT_ID: &str = "test-client";
const TEST_CLIENT_SECRET: &str = "test-secret";

/// 公开的 bcrypt 测试向量（`bcrypt` crate 自带用例，cost 4）：不是任何环境的
/// 真实凭据。明文是 `password`。
const BCRYPT_HASH_OF_PASSWORD: &str =
    "$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96";

/// `WWW-Authenticate` 值：Spring Security 5.3 资源服务器对无效令牌的固定输出。
const INVALID_TOKEN_CHALLENGE: &str = "Bearer error=\"invalid_token\", \
     error_description=\"Invalid or expired token\", \
     error_uri=\"https://tools.ietf.org/html/rfc6750#section-3.1\"";

/// `WWW-Authenticate` 值：令牌端点客户端鉴权的 Basic challenge（realm 是
/// `AuthorizationServerSecurityConfigurer` 的默认值 `oauth2/client`）。
const BASIC_CLIENT_CHALLENGE: &str = "Basic realm=\"oauth2/client\"";

/// `WWW-Authenticate` 值：请求参数通道客户端鉴权失败（`OAuth2AuthenticationEntryPoint`，
/// `typeName = "Form"`）。
const FORM_INVALID_CLIENT_CHALLENGE: &str = "Form realm=\"oauth2/client\", \
     Bearer error=\"invalid_client\", error_description=\"Bad client credentials\"";

type Row = BTreeMap<String, sea_orm::Value>;

/// Common setup for every test in this binary: install the process-level
/// rustls CryptoProvider (the same call `main.rs` makes before building
/// anything — `router()` constructs reqwest clients for the CDN proxy at
/// assembly time, and with the workspace's provider-less rustls build they
/// panic without a process default, "No provider set"), then set the
/// process-wide JWT secret before anything touches the lazy key material
/// (`_utils::jwt::JWT_KEYS` panics without it).
///
/// 最后把全局 `DB_CONN` 指向一份**不带任何预置行**的 mock 连接（幂等：
/// `OnceCell` 只认第一次，所有测试给的是同一种连接）。`ExtractAuthInfo` 只读
/// 这个全局：不初始化时任何合法令牌都在中间件层被拒，受保护 handler 之前的
/// 分支（角色 403、鉴权通过后的 200）在 oneshot 下就测不到。全局 mock 没有
/// 预置行，所以**具名用户**的令牌（要查 `sys_user`）在这里仍然 401，只有匿名
/// 身份（sub=0，`oauth_parse_token` 不查库）能通过——受保护路由上的用例只用
/// 匿名令牌。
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
    // 幂等：并发测试里只有第一次 set 成功，其余返回 Err 直接忽略。
    let _ = _database::DB_CONN.set(mock_db());
}

/// 把一条连接包成 router 用的 `SharedDb`（Redis / MinIO 留 `None`：可选降级路径）。
fn shared_db(pg_conn: sea_orm::DatabaseConnection) -> _router::routes::SharedDb {
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn,
        redis_conn: None,
        minio_conn: None,
    })
}

/// 不带预置结果的 mock 连接：任何查询 / 执行都返回「无预置结果」错误。
/// HTTP 层测试只验证中间件短路与路由挂载，业务路径永不触达；无 mock 时构建
/// router 需要活库，会把这类测试打死在 CI 无 DB job 上。
fn mock_db() -> _router::routes::SharedDb {
    shared_db(sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection())
}

/// `oauth_client_details` 的一行，只含客户端鉴权投影（`ClientAuthRow`）的三列。
fn client_row(client_id: &str, client_secret: &str, authorized_grant_types: Option<&str>) -> Row {
    BTreeMap::from([
        ("client_id".to_owned(), client_id.into()),
        ("client_secret".to_owned(), client_secret.into()),
        (
            "authorized_grant_types".to_owned(),
            authorized_grant_types.map(str::to_owned).into(),
        ),
    ])
}

/// 预置客户端表查询结果的 mock 连接：`rows` 的每一项是**一次**查询返回的单行
/// （空行列表 = 第一次查询就零行）。客户端鉴权对每次请求恰好发一次查询。
fn client_db(rows: Vec<Row>) -> _router::routes::SharedDb {
    let mut database = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres);
    for row in rows {
        database = database.append_query_results([vec![row]]);
    }
    shared_db(database.into_connection())
}

/// 客户端表查询直接报错（模拟表不存在 / 连接故障）的 mock 连接。
fn client_db_error() -> _router::routes::SharedDb {
    shared_db(
        sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom(
                "relation \"oauth_client_details\" does not exist".to_owned(),
            )])
            .into_connection(),
    )
}

/// 一次 `Entity::insert(…).exec(…)` 的返回行。sea-orm 2.0 在 Postgres 上的 INSERT
/// 带 `RETURNING "id"`，走的是**查询**接口，所以 mock 需要的是一条查询结果
/// （含主键列），而不是 exec 结果。设备登记（`record_device`）用的是这个形态。
fn insert_returning_row() -> Row {
    BTreeMap::from([("id".to_owned(), 1i64.into())])
}

/// 登录审计日志（`record_login_log`）INSERT 的返回行。它走
/// `ActiveModelTrait::insert`，该形态要把整行读回成 `Model`，所以 mock 必须给
/// 出实体的全部列——只给主键会以「Missing value for column」失败。
fn login_log_row() -> _database::models::system::sys_action_log::Model {
    let now = chrono::Utc::now().naive_utc();
    _database::models::system::sys_action_log::Model {
        version: 1,
        id: 1,
        create_time: now,
        update_time: Some(now),
        creator_id: Some(42),
        updater_id: Some(42),
        del_flag: false,
        user_id: Some(42),
        ipv4: Some("127.0.0.1".into()),
        device_id: String::new(),
        action: _utils::types::SystemActionLogAction::Login,
        is_error: false,
        extra_data: None,
    }
}

/// 完整密码登录所需的 mock，顺序即 `oauth_password_login` 的实际访问顺序：
/// 客户端行 → `sys_user` 行 → 访问策略用的最近设备查询（零行）→ 设备登记的
/// 存在性查询（零行）→ 设备登记 INSERT → 登录审计日志 INSERT。
fn login_db(
    client: Row,
    user: _database::models::system::sys_user::Model,
) -> _router::routes::SharedDb {
    let database = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([vec![client]])
        .append_query_results([[user]])
        .append_query_results([Vec::<Row>::new()])
        .append_query_results([Vec::<Row>::new()])
        .append_query_results([vec![insert_returning_row()]])
        .append_query_results([[login_log_row()]]);
    shared_db(database.into_connection())
}

/// 一次成功登录所需的 `sys_user` 行：口令哈希用公开的低 cost 测试向量（明文
/// `password`），避免 debug 构建下跑默认 cost 12 的 bcrypt。
fn password_user() -> _database::models::system::sys_user::Model {
    _database::models::system::sys_user::Model {
        version: 1,
        id: 42,
        create_time: chrono::Utc::now().naive_utc(),
        update_time: None,
        creator_id: None,
        updater_id: None,
        del_flag: false,
        username: "http-layer-user".into(),
        password: BCRYPT_HASH_OF_PASSWORD.into(),
        nickname: None,
        qq: None,
        phone: None,
        logo: None,
        role_id: _utils::types::SystemUserRole::MapUser,
        access_policy: None,
        remark: None,
    }
}

/// Build a fresh Router. Route assembly is pure table building (no DB, no
/// network); each test builds its own because `oneshot` consumes the service.
async fn router() -> Router {
    _router::routes::router(mock_db())
        .await
        .expect("failed to assemble router")
}

async fn router_with(db: _router::routes::SharedDb) -> Router {
    _router::routes::router(db)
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

/// `Authorization: Basic base64(client_id:client_secret)` 的头值。
fn basic_auth(client_id: &str, client_secret: &str) -> HeaderValue {
    use base64::Engine as _;

    let payload =
        base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
    HeaderValue::from_str(&format!("Basic {payload}")).expect("valid header value")
}

/// 手工拼一份 multipart/form-data（与前端 / python 回归套件发送的形态一致）。
fn multipart(fields: &[(&str, &str)]) -> (HeaderValue, Vec<u8>) {
    let boundary = "----gcs-http-layer-boundary-7f3a9c";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let content_type = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .expect("valid content type");
    (content_type, body)
}

/// 读完整响应，返回 (状态, 头, body 字节)。
async fn unwrap_response(response: axum::response::Response) -> (StatusCode, HeaderMap, Vec<u8>) {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("read body");
    (parts.status, parts.headers, bytes.to_vec())
}

async fn call(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("call router");
    unwrap_response(response).await
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .unwrap_or_else(|| panic!("header `{name}` must be present"))
        .to_str()
        .expect("header is UTF-8")
}

/// Spring Boot 默认错误体（`BasicErrorController`）的完整形状断言。
fn assert_spring_boot_unauthorized(body: &[u8], path: &str) {
    let value: serde_json::Value = serde_json::from_slice(body).expect("body is JSON");
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("body is a JSON object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["error", "message", "path", "status", "timestamp"]);
    assert_eq!(value["error"], "Unauthorized");
    assert_eq!(value["message"], "");
    assert_eq!(value["path"], path);
    assert_eq!(value["status"], 401);
    // UTC ISO-8601 with milliseconds and a `+00:00` offset (Jackson's default
    // date format under Spring Boot 2.3).
    let timestamp = value["timestamp"].as_str().expect("timestamp is a string");
    let pattern = regex_lite::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}\+00:00$")
        .expect("valid pattern");
    assert!(
        pattern.is_match(timestamp),
        "timestamp is not ISO-8601 UTC with ms: {timestamp}"
    );
}

/// 「空体、无 Content-Type、无 challenge」的 403（Java `SecurityFilter` /
/// `TokenConvertFilter` 的 `response.setComplete()`）。
fn assert_empty_403(status: StatusCode, headers: &HeaderMap, body: &[u8]) {
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.is_empty(), "403 body must be empty, got {body:?}");
    assert!(
        headers.get(header::CONTENT_TYPE).is_none(),
        "403 must not carry a content type: {headers:?}"
    );
    assert!(
        headers.get(header::WWW_AUTHENTICATE).is_none(),
        "403 must not carry a challenge: {headers:?}"
    );
}

/// 「空体、无 Content-Type、固定 invalid_token challenge」的 401（Spring
/// Security 5.3 `BearerTokenServerAuthenticationEntryPoint`）。
fn assert_invalid_token_401(status: StatusCode, headers: &HeaderMap, body: &[u8]) {
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.is_empty(), "401 body must be empty, got {body:?}");
    assert!(
        headers.get(header::CONTENT_TYPE).is_none(),
        "401 must not carry a content type: {headers:?}"
    );
    assert_eq!(
        header_value(headers, "www-authenticate"),
        INVALID_TOKEN_CHALLENGE
    );
}

/// 以测试密钥签一枚任意有效期的令牌（过期 / 用途由调用方决定）。
async fn signed_token(
    issued_at: chrono::DateTime<chrono::Utc>,
    ttl: chrono::Duration,
    token_type: &str,
) -> String {
    _utils::jwt::generate_token(issued_at, 0, uuid::Uuid::now_v7(), token_type, ttl)
        .await
        .expect("sign token")
}

/// 匿名（client_credentials）身份的**有效** access token。
async fn anonymous_token() -> String {
    signed_token(chrono::Utc::now(), chrono::Duration::hours(1), "access").await
}

// ── 受保护端点的鉴权口径（Java 网关 / 资源服务器）──────────────────────────

/// 1. `/api/**` without a token → 401 with an EMPTY body, no content type and a
/// bare `WWW-Authenticate: Bearer` challenge. Java: the resource server protects
/// `/api/**` with `.authenticated()` and rejects the request before it reaches
/// the gateway filters (`BearerTokenServerAuthenticationEntryPoint`, invoked
/// with a non-OAuth2 exception → no `error` parameters).
///
/// NOTE: `/api/area/add` is mounted as PUT — see the module docs.
#[tokio::test]
async fn api_endpoint_without_token_is_401_bearer_challenge() {
    setup();
    let (status, headers, body) = call(
        router().await,
        Request::builder()
            .method(Method::PUT)
            .uri("/api/area/add")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.is_empty(), "body must be empty, got {body:?}");
    assert!(
        headers.get(header::CONTENT_TYPE).is_none(),
        "no content type expected: {headers:?}"
    );
    assert_eq!(header_value(&headers, "www-authenticate"), "Bearer");
}

/// 1b. `/system/**` without a token → 403 with an empty body and no challenge.
/// Java: `anyExchange().permitAll()` lets the request through to the gateway,
/// where `TokenConvertFilter` answers `token == null` with a bare 403.
#[tokio::test]
async fn system_endpoint_without_token_is_403_empty_body() {
    setup();
    let (status, headers, body) = call(
        router().await,
        Request::builder()
            .uri("/system/role/list")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_empty_403(status, &headers, &body);
}

/// 2. Garbage bearer token → 401 with an empty body and the fixed
/// `invalid_token` challenge on both path families: a presented token is always
/// rejected by the resource server's bearer filter, regardless of path. The
/// message is fixed and never echoes internal verification errors
/// (algorithm / signature details).
#[tokio::test]
async fn garbage_token_is_401_invalid_token_challenge() {
    setup();
    for (method, uri) in [
        (Method::PUT, "/api/area/add"),
        (Method::GET, "/system/role/list"),
    ] {
        let (status, headers, body) = call(
            router().await,
            Request::builder()
                .method(method.clone())
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer garbage")
                .body(Body::empty())
                .expect("build request"),
        )
        .await;
        assert_invalid_token_401(status, &headers, &body);
    }
}

/// 2b. Expired token, refresh token used as an access token, and a token signed
/// with another key are all "present but invalid": same fixed 401, with nothing
/// in the body distinguishing the three cases.
#[tokio::test]
async fn expired_refresh_and_foreign_tokens_share_the_same_401() {
    setup();
    let expired = signed_token(
        chrono::Utc::now() - chrono::Duration::hours(2),
        chrono::Duration::hours(1),
        "access",
    )
    .await;
    let refresh = signed_token(chrono::Utc::now(), chrono::Duration::hours(1), "refresh").await;

    // 用另一把密钥签出的结构合法令牌（不碰进程级环境变量：JWT 密钥是进程
    // 全局 Lazy，改环境变量会与并发测试竞态）。
    let foreign = {
        use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

        let now = chrono::Utc::now();
        let claims = _utils::jwt::Claims {
            sub: 0,
            jti: uuid::Uuid::now_v7(),
            iss: "genshin-cloud".into(),
            aud: "genshin-map".into(),
            iat: now,
            exp: now + chrono::Duration::hours(1),
            token_type: Some("access".into()),
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(b"another-http-layer-secret-0123456789abcdef")
                .expect("foreign HMAC key"),
        )
        .expect("sign with a foreign key")
    };

    for token in [expired, refresh, foreign] {
        let (status, headers, body) = call(
            router().await,
            Request::builder()
                .uri("/system/role/list")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("build request"),
        )
        .await;
        assert_invalid_token_401(status, &headers, &body);
    }
}

/// 2c. A present `Authorization` header that is not a bearer token (`Basic`)
/// counts as "present but invalid" → the invalid-token 401. **Deliberate
/// deviation**: the Java gateway lets `Basic` headers through `TokenConvertFilter`
/// (`token.contains("Basic")` → pass); this repo requires a valid bearer on
/// every protected path instead of reproducing that gap.
#[tokio::test]
async fn basic_scheme_on_protected_path_is_rejected_as_invalid_token() {
    setup();
    let (status, headers, body) = call(
        router().await,
        Request::builder()
            .uri("/system/role/list")
            .header(
                header::AUTHORIZATION,
                basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET),
            )
            .body(Body::empty())
            .expect("build request"),
    )
    .await;
    assert_invalid_token_401(status, &headers, &body);
}

/// 2d. 角色不达 extractor 门槛 → 空体 403（Java 网关 `SecurityFilter`：URL 身份
/// 配置里没有任何角色匹配时 `setStatusCode(FORBIDDEN)` + `setComplete()`）。
/// 匿名身份（VISITOR）过得了 `ExtractAuthInfo`，过不了 `ExtractAdmin`
/// （`/system/user/{id}`）与 `ExtractManager`（`/api/area/add`）。
#[tokio::test]
async fn insufficient_role_is_403_empty_body() {
    setup();
    let token = anonymous_token().await;

    let (status, headers, body) = call(
        router().await,
        Request::builder()
            .method(Method::DELETE)
            .uri("/system/user/1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("build request"),
    )
    .await;
    assert_empty_403(status, &headers, &body);

    let (status, headers, body) = call(
        router().await,
        Request::builder()
            .method(Method::PUT)
            .uri("/api/area/add")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .expect("build request"),
    )
    .await;
    assert_empty_403(status, &headers, &body);
}

/// 2e. A valid token passes the middleware and reaches the handler: the role
/// listing only needs an authenticated caller, so an anonymous token gets 200.
#[tokio::test]
async fn valid_token_reaches_protected_handler() {
    setup();
    let token = anonymous_token().await;

    let (status, _, body) = call(
        router().await,
        Request::builder()
            .uri("/system/role/list")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(value["error"], serde_json::Value::Bool(false));
    let roles = value["data"].as_array().expect("data is an array");
    assert_eq!(roles.len(), 6);
}

/// 2f. Public routes are untouched by the auth middlewares: no `Authorization`
/// header must never produce 401 / 403 there (Java pass-filter).
#[tokio::test]
async fn public_routes_never_demand_authorization() {
    setup();
    for (method, uri) in [
        (Method::POST, "/system/invitation/info"),
        (Method::POST, "/system/invitation/consume"),
        (Method::POST, "/system/user/register/qq"),
        (Method::GET, "/.well-known/jwks.json"),
        (Method::GET, "/health"),
        (Method::GET, "/metrics"),
    ] {
        let (status, _, _) = call(
            router().await,
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("build request"),
        )
        .await;
        assert!(
            !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "{uri} is public but answered {status}"
        );
    }
}

// ── `/oauth/token` 客户端鉴权（Java Spring Security OAuth2 2.3.x）───────────

/// 密码 grant 的 multipart 请求体（与前端 `src/api/oauth/oauth.ts` 同形）。
fn password_grant(client: Option<HeaderValue>) -> Request<Body> {
    let (content_type, body) = multipart(&[
        ("grant_type", "password"),
        ("username", "http-layer-user"),
        ("password", "password"),
    ]);
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/oauth/token")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .expect("build request");
    if let Some(client) = client {
        request.headers_mut().insert(header::AUTHORIZATION, client);
    }
    with_connect_info(request)
}

#[tokio::test]
async fn token_endpoint_without_client_credentials_is_401() {
    setup();
    let (status, headers, body) = call(router().await, password_grant(None)).await;

    // Java `BasicAuthenticationEntryPoint`（`sendError(401)` → Spring Boot
    // 默认错误体）：`www-authenticate` 存在，体为 `{error, message, path,
    // status, timestamp}`，`error = "Unauthorized"`、`message = ""`。
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        BASIC_CLIENT_CHALLENGE
    );
    assert!(
        header_value(&headers, "content-type").starts_with("application/json"),
        "expected a JSON content type: {headers:?}"
    );
    assert_spring_boot_unauthorized(&body, "/oauth/token");
}

#[tokio::test]
async fn token_endpoint_with_malformed_basic_header_is_401() {
    setup();
    for raw in ["Basic !!!not-base64!!!", "Bearer abc.def", "Basic"] {
        let (status, headers, body) = call(
            router().await,
            password_grant(Some(
                HeaderValue::from_str(raw).expect("valid header value"),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{raw}");
        assert_eq!(
            header_value(&headers, "www-authenticate"),
            BASIC_CLIENT_CHALLENGE
        );
        assert_spring_boot_unauthorized(&body, "/oauth/token");
    }
}

/// 未知客户端（Basic 通道）：与「未携带凭据」同一响应——Java 上两者是同一个
/// 入口点（`BasicAuthenticationFilter` 的 `authenticationEntryPoint` 即
/// `BasicAuthenticationEntryPoint`），不暴露 client_id 是否存在。
#[tokio::test]
async fn token_endpoint_with_unknown_basic_client_is_401() {
    setup();
    let (status, headers, body) = call(
        router_with(client_db(vec![])).await,
        password_grant(Some(basic_auth("no-such-client", "whatever"))),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        BASIC_CLIENT_CHALLENGE
    );
    assert_spring_boot_unauthorized(&body, "/oauth/token");
}

/// Basic 通道密钥错误：同上（Spring `DaoAuthenticationProvider` 的
/// `BadCredentialsException` 走 Basic 入口点）。
#[tokio::test]
async fn token_endpoint_with_wrong_basic_secret_is_401() {
    setup();
    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            TEST_CLIENT_ID,
            &format!("{{noop}}{TEST_CLIENT_SECRET}"),
            Some("password,refresh_token"),
        )]))
        .await,
        password_grant(Some(basic_auth(TEST_CLIENT_ID, "wrong-secret"))),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        BASIC_CLIENT_CHALLENGE
    );
    assert_spring_boot_unauthorized(&body, "/oauth/token");
}

/// 请求参数通道密钥错误：Spring OAuth2 错误体 + no-store + `Form` challenge
/// （`ClientCredentialsTokenEndpointFilter` 的失败处理器把 `BadCredentialsException`
/// 包成 `BadClientCredentialsException`，交给 `OAuth2AuthenticationEntryPoint`）。
#[tokio::test]
async fn token_endpoint_with_wrong_form_secret_is_401_oauth_error() {
    setup();
    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            TEST_CLIENT_ID,
            &format!("{{noop}}{TEST_CLIENT_SECRET}"),
            Some("password,refresh_token,client_credentials"),
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=password&client_id=test-client&client_secret=wrong-secret",
                ))
                .expect("build request"),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        FORM_INVALID_CLIENT_CHALLENGE
    );
    assert_eq!(header_value(&headers, "cache-control"), "no-store");
    assert_eq!(header_value(&headers, "pragma"), "no-cache");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(
        value,
        serde_json::json!({"error": "invalid_client", "error_description": "Bad client credentials"})
    );
}

/// 客户端表读不出来（表缺失 / 连接故障 / 行无法解析）→ 拒绝签发，响应与
/// 「凭据无效」完全一致。表缺失意味着没人能登录，而不是人人都能登录。
#[tokio::test]
async fn token_endpoint_fails_closed_when_client_table_is_unreadable() {
    setup();
    let (status, headers, body) = call(
        router_with(client_db_error()).await,
        password_grant(Some(basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET))),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        BASIC_CLIENT_CHALLENGE
    );
    assert_spring_boot_unauthorized(&body, "/oauth/token");
}

/// 存储的密钥不是受支持的编码（无前缀 / 未知前缀）→ 判为无效客户端。
#[tokio::test]
async fn token_endpoint_rejects_unsupported_stored_secret_encodings() {
    setup();
    for stored in [
        TEST_CLIENT_SECRET.to_owned(),
        format!("{{sha256}}deadbeef{TEST_CLIENT_SECRET}"),
        "{bcrypt}not-a-bcrypt-hash".to_owned(),
        String::new(),
    ] {
        let (status, headers, body) = call(
            router_with(client_db(vec![client_row(TEST_CLIENT_ID, &stored, None)])).await,
            password_grant(Some(basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET))),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "stored = {stored:?}");
        assert_eq!(
            header_value(&headers, "www-authenticate"),
            BASIC_CLIENT_CHALLENGE
        );
        assert_spring_boot_unauthorized(&body, "/oauth/token");
    }
}

/// `{noop}` 客户端通过鉴权：请求继续走到 grant 校验（此处因缺 `username` 被
/// 400 `invalid_request` 拒绝——证明它**越过了**客户端鉴权的 401）。Basic 与
/// 请求参数两条通道各验一次。客户端行显式列出 grant：未配置 grant 的客户端
/// 在授权列表处就被拒（见 DB 套件的 `oauth_client_db`）。
#[tokio::test]
async fn token_endpoint_accepts_noop_client_on_both_channels() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let all_grants = Some("password,refresh_token,client_credentials");

    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(TEST_CLIENT_ID, &stored, all_grants)])).await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=x")
                .header(header::AUTHORIZATION, basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET))
                .body(Body::from(
                    "--x\r\nContent-Disposition: form-data; name=\"grant_type\"\r\n\r\npassword\r\n--x--\r\n",
                ))
                .expect("build request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(value["error"], "invalid_request");
    assert_eq!(value["error_description"], "Username is required");
    // OAuth2 错误体：no-store / no-cache，内容类型是 Jackson 转换器的默认值
    // （不带 charset，与 Java 的 400 一致）。
    assert_eq!(header_value(&headers, "cache-control"), "no-store");
    assert_eq!(header_value(&headers, "pragma"), "no-cache");
    assert_eq!(header_value(&headers, "content-type"), "application/json");
    assert!(headers.get(header::EXPIRES).is_none());

    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            TEST_CLIENT_ID,
            &stored,
            all_grants,
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=password&client_id=test-client&client_secret=test-secret",
                ))
                .expect("build request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(value["error"], "invalid_request");
    assert_eq!(value["error_description"], "Username is required");
}

/// `{bcrypt}` 客户端：正确密钥通过鉴权，错误密钥 401。
#[tokio::test]
async fn token_endpoint_accepts_bcrypt_client() {
    setup();
    let stored = format!("{{bcrypt}}{BCRYPT_HASH_OF_PASSWORD}");

    let (status, _, body) = call(
        router_with(client_db(vec![client_row(
            "bcrypt-client",
            &stored,
            Some("password"),
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token?grant_type=password")
                .header(
                    header::AUTHORIZATION,
                    basic_auth("bcrypt-client", "password"),
                )
                .body(Body::empty())
                .expect("build request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(value["error"], "invalid_request");

    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            "bcrypt-client",
            &stored,
            Some("password"),
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token?grant_type=password")
                .header(header::AUTHORIZATION, basic_auth("bcrypt-client", "wrong"))
                .body(Body::empty())
                .expect("build request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        BASIC_CLIENT_CHALLENGE
    );
    assert_spring_boot_unauthorized(&body, "/oauth/token");
}

/// 客户端的 `authorized_grant_types` 不含所请求的 grant → 400
/// `unauthorized_client`（Java `AbstractOAuth2TokenGranter.validateGrantType`）；
/// 校验顺序同 `TokenEndpoint`：不支持的 grant 先报 `unsupported_grant_type`，
/// 不受客户端授权列表影响。
#[tokio::test]
async fn token_endpoint_rejects_grant_the_client_is_not_authorized_for() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let db = || {
        client_db(vec![client_row(
            TEST_CLIENT_ID,
            &stored,
            Some("refresh_token"),
        )])
    };

    let (status, _, body) = call(
        router_with(db()).await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token?grant_type=password&username=u&password=p")
                .header(
                    header::AUTHORIZATION,
                    basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET),
                )
                .body(Body::empty())
                .expect("build request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(
        value,
        serde_json::json!({"error": "unauthorized_client", "error_description": "Unauthorized grant type: password"})
    );

    let (status, _, body) = call(
        router_with(db()).await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token?grant_type=bogus")
                .header(
                    header::AUTHORIZATION,
                    basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET),
                )
                .body(Body::empty())
                .expect("build request"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(
        value,
        serde_json::json!({"error": "unsupported_grant_type", "error_description": "Unsupported grant type"})
    );
}

/// B4：表单字段放进 JSON 体、query 不带参数 → 400 `invalid_request`。JSON 体
/// 不被当作参数源（Java 的 `request.getParameter` 同样只认 query 与
/// urlencoded 表单），所以 `grant_type` 视为缺失。
#[tokio::test]
async fn token_endpoint_treats_json_body_as_missing_parameters() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            TEST_CLIENT_ID,
            &stored,
            Some("password,refresh_token,client_credentials"),
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .header(
                    header::AUTHORIZATION,
                    basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET),
                )
                .body(Body::from(
                    "{\"grant_type\":\"password\",\"username\":\"u\",\"password\":\"p\"}",
                ))
                .expect("build request"),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(
        value,
        serde_json::json!({"error": "invalid_request", "error_description": "Missing grant type"})
    );
    assert_eq!(header_value(&headers, "cache-control"), "no-store");
    assert_eq!(header_value(&headers, "pragma"), "no-cache");
    assert_eq!(header_value(&headers, "content-type"), "application/json");
    assert!(headers.get(header::EXPIRES).is_none());
}

/// JSON 体里夹带 `client_id` / `client_secret` 同样不算携带客户端凭据 →
/// 与「未携带」同一 401。
#[tokio::test]
async fn token_endpoint_ignores_client_credentials_inside_json_body() {
    setup();
    let (status, headers, body) = call(
        router().await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    "{\"client_id\":\"test-client\",\"client_secret\":\"test-secret\",\"grant_type\":\"client_credentials\",\"scope\":\"all\"}",
                ))
                .expect("build request"),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_value(&headers, "www-authenticate"),
        BASIC_CLIENT_CHALLENGE
    );
    assert_spring_boot_unauthorized(&body, "/oauth/token");
}

/// 前端 refresh 契约不被 B4 误伤：`POST /oauth/token?grant_type=refresh_token&…`
/// 带 JSON content type 与空 body（`src/api/oauth/oauth.ts` 的 `refresh()`）。
/// 参数在 query 里，所以越过了客户端鉴权与 `invalid_request`，最终因 refresh
/// token 是伪造的而被 `invalid_grant` 拒绝。
#[tokio::test]
async fn token_endpoint_keeps_frontend_refresh_contract() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            TEST_CLIENT_ID,
            &stored,
            Some("refresh_token"),
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token?grant_type=refresh_token&refresh_token=abc.def")
                .header(header::CONTENT_TYPE, "application/json;charset=UTF-8")
                .header(
                    header::AUTHORIZATION,
                    basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET),
                )
                .body(Body::empty())
                .expect("build request"),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(value["error"], "invalid_grant");
    assert_eq!(header_value(&headers, "cache-control"), "no-store");
    assert_eq!(header_value(&headers, "pragma"), "no-cache");
}

/// `client_credentials` grant（访客态）在客户端鉴权之后照常签发。
#[tokio::test]
async fn token_endpoint_issues_client_credentials_token() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let (status, headers, body) = call(
        router_with(client_db(vec![client_row(
            TEST_CLIENT_ID,
            &stored,
            Some("client_credentials,password,refresh_token"),
        )]))
        .await,
        with_connect_info(
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token?grant_type=client_credentials&scope=all")
                .header(
                    header::AUTHORIZATION,
                    basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET),
                )
                .body(Body::empty())
                .expect("build request"),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert!(
        value["access_token"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );
    assert_eq!(value["token_type"], "bearer");
    assert!(value.get("refresh_token").is_none());
    assert_token_success_headers(&headers);
}

/// 令牌端点成功响应的头，对齐 Java `TokenEndpoint.getResponse`。
fn assert_token_success_headers(headers: &HeaderMap) {
    assert_eq!(
        header_value(headers, "content-type"),
        "application/json;charset=UTF-8"
    );
    assert_eq!(header_value(headers, "cache-control"), "no-store");
    assert_eq!(header_value(headers, "pragma"), "no-cache");
    assert!(
        headers.get(header::EXPIRES).is_none(),
        "token responses carry no Expires header: {headers:?}"
    );
    assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
}

/// 完整密码登录：客户端鉴权 → grant 校验 → 签发，令牌响应的头对齐 Java
/// `TokenEndpoint.getResponse`。
#[tokio::test]
async fn token_endpoint_issues_tokens_for_password_grant_with_java_headers() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let (status, headers, body) = call(
        router_with(login_db(
            client_row(TEST_CLIENT_ID, &stored, Some("password")),
            password_user(),
        ))
        .await,
        password_grant(Some(basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET))),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "login body = {}",
        String::from_utf8_lossy(&body)
    );
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert!(
        value["access_token"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );
    assert!(
        value["refresh_token"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );
    assert_eq!(value["token_type"], "bearer");
    assert_eq!(value["userId"], 42);
    assert_eq!(value["userRoles"], serde_json::json!(["MAP_USER"]));
    assert!(value["expires_in"].as_i64().is_some_and(|s| s > 0));
    assert_token_success_headers(&headers);
}

/// 密码 grant 的 400（账密错误）同样带 no-store / no-cache，且无 `Expires`。
#[tokio::test]
async fn token_endpoint_bad_password_keeps_java_error_headers() {
    setup();
    let stored = format!("{{noop}}{TEST_CLIENT_SECRET}");
    let mut request = password_grant(Some(basic_auth(TEST_CLIENT_ID, TEST_CLIENT_SECRET)));
    let (content_type, body) = multipart(&[
        ("grant_type", "password"),
        ("username", "http-layer-user"),
        ("password", "wrong-password"),
    ]);
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    *request.body_mut() = Body::from(body);

    // 口令不匹配：用户查询返回一行后即失败，失败路径只再写一条登录审计日志
    // （INSERT 在 mock 上是一条带主键的查询结果）。
    let database = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([vec![client_row(TEST_CLIENT_ID, &stored, Some("password"))]])
        .append_query_results([[password_user()]])
        .append_query_results([[login_log_row()]]);
    let (status, headers, body) = call(
        router_with(shared_db(database.into_connection())).await,
        request,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(
        value,
        serde_json::json!({"error": "invalid_grant", "error_description": "Bad credentials"})
    );
    assert_eq!(header_value(&headers, "cache-control"), "no-store");
    assert_eq!(header_value(&headers, "pragma"), "no-cache");
    assert_eq!(header_value(&headers, "content-type"), "application/json");
    assert!(headers.get(header::EXPIRES).is_none());
}

// ── 其余 HTTP 层契约（与鉴权无关，原样保留）──────────────────────────────────

/// 3. JWKS is a public endpoint: 200 with a JSON `keys` array, and the #135
/// security response headers (`X-Content-Type-Options: nosniff`,
/// `Referrer-Policy: no-referrer`) are present on every response.
#[tokio::test]
async fn jwks_is_public_with_security_headers() {
    setup(); // jwks() touches the lazy key material even in HS256 mode
    let (status, headers, body) = call(
        router().await,
        Request::builder()
            .uri("/.well-known/jwks.json")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);

    // #135: overriding (per-response) security headers.
    assert_eq!(header_value(&headers, "x-content-type-options"), "nosniff");
    assert_eq!(header_value(&headers, "referrer-policy"), "no-referrer");

    // HS256 mode (no RSA key configured) publishes an EMPTY key set — the
    // array must exist, the HMAC secret must not leak.
    let value: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    let keys = value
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
    let oversized = vec![b'x'; 17 * 1024 * 1024]; // 17 MiB > 16 MiB limit
    let request = Request::builder()
        .method(Method::POST)
        .uri("/system/user/register/qq")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(oversized))
        .expect("build request");

    let (status, _, _) = call(router().await, with_connect_info(request)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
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
    let (status, headers, _) = call(
        router().await,
        Request::builder()
            .uri("/.well-known/jwks.json")
            .header(header::ORIGIN, "https://example.com")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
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
    let (status, _, _) = call(
        router().await,
        Request::builder()
            .uri("/ws/123")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// 7. Unknown path → the fallback: Spring Boot `BasicErrorController`-shaped
/// 404 JSON (the Java gateway / MVC answer for an unmapped path), no longer the
/// old 501 text. Header/body details live in `http_framework_test.rs`.
#[tokio::test]
async fn unknown_path_hits_404_fallback() {
    setup();
    let (status, _, body) = call(
        router().await,
        Request::builder()
            .uri("/nonexistent")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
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
    let (status, _, body) = call(
        router().await,
        Request::builder()
            .uri("/health")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let value: serde_json::Value = serde_json::from_slice(&body).expect("health body is JSON");
    assert_eq!(value["status"], "unavailable");
    assert_eq!(value["db"], false);
    assert!(
        value["redis"].is_null(),
        "unset Redis must be reported as null: {value}"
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

    let (status, headers, body) = call(
        app,
        Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        header_value(&headers, "content-type").starts_with("text/plain"),
        "unexpected content type: {headers:?}"
    );

    let text = String::from_utf8(body).expect("metrics body is UTF-8");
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

/// A router response made comparable across two calls: a JSON body with the
/// Spring error-body `timestamp` removed (the fallback and the framework
/// rejections stamp every response with the current time, so two calls never
/// produce byte-identical bodies); any other body is compared verbatim.
fn comparable(body: &str) -> serde_json::Value {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.remove("timestamp");
            }
            value
        },
        Err(_) => serde_json::Value::String(body.to_owned()),
    }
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
        let baseline = (baseline.status(), comparable(&body_string(baseline).await));

        let res = contextual
            .clone()
            .oneshot(make(uri))
            .await
            .expect("call router");
        let status = res.status();
        let body = body_string(res).await;
        assert_eq!(
            (status, comparable(&body)),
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
    // The fallback's Spring error body carries a per-request `timestamp`;
    // compare status and everything but that field.
    assert_eq!(status, baseline.0);
    assert_eq!(comparable(&body), comparable(&baseline.1));
    assert!(
        !body.contains("\"sid\""),
        "/ws/ still reached engine.io with the context moved away: {body:?}"
    );
}
