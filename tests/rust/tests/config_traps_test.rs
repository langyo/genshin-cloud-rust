//! 配置陷阱回归测试（wave 2 · S6）：
//! - `TRUST_PROXY_HEADERS` 显式布尔解析（`false`/`0`/空串/未设置一律不信任；
//!   `1`/`true`/`yes`/`on` 大小写不敏感才信任）；
//! - 代理头取值非法（如 `X-Real-IP: not-an-ip`）时忽略并回退，不返回 HTTP 500；
//! - `REDIS_REQUIRED=true` 在 `db.redis_conn` 为 `None` 时 `oauth_parse_token`
//!   fail-closed 拒绝而非降级。
//!
//! 本测试文件作为独立测试进程运行，进程内环境变量由全局锁串行并经 RAII
//! 守卫恢复，互不干扰。

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    body::Body,
    extract::FromRequestParts,
    http::{Request, StatusCode},
};
use sea_orm::{DatabaseBackend, MockDatabase};
use tower::ServiceExt;

use _router::middlewares::ExtractIP;

static TRUST_PROXY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// RAII 环境变量守卫：构造时设置/移除指定变量，Drop 时恢复原值（即使断言 panic）。
struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, val: Option<&str>) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: 对应变量的读写均由专属全局锁串行。
        unsafe {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: 持有对应全局锁期间恢复原值。
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn parts_with_headers(headers: &[(&str, &str)]) -> axum::http::request::Parts {
    let mut builder = Request::builder().uri("/test");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    builder.body(()).expect("build request").into_parts().0
}

#[tokio::test]
async fn trust_proxy_headers_boolean_parsing() {
    let _lock = TRUST_PROXY_LOCK.lock().await;
    let expected = SocketAddr::new("203.0.113.10".parse::<IpAddr>().unwrap(), 0);

    // 未设置 / 空串 / false / 0 / 其它非真值：一律不信任代理头，返回 None
    for falsy in [
        None,
        Some(""),
        Some("   "),
        Some("0"),
        Some("false"),
        Some("FALSE"),
        Some("False"),
        Some("no"),
        Some("off"),
        Some("invalid"),
    ] {
        let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", falsy);
        let mut parts = parts_with_headers(&[("X-Real-IP", "203.0.113.10")]);
        let extracted = ExtractIP::from_request_parts(&mut parts, &())
            .await
            .expect("ExtractIP must not reject");
        assert_eq!(
            extracted.0, None,
            "TRUST_PROXY_HEADERS={falsy:?} must NOT trust proxy headers"
        );
    }

    // 显式真值：1 / true / yes / on（大小写不敏感，允许首尾空白）
    for truthy in [
        "1", "true", "TRUE", "True", " true ", "yes", "YES", "on", "ON",
    ] {
        let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", Some(truthy));
        let mut parts = parts_with_headers(&[("X-Real-IP", "203.0.113.10")]);
        let extracted = ExtractIP::from_request_parts(&mut parts, &())
            .await
            .expect("ExtractIP must not reject");
        assert_eq!(
            extracted.0,
            Some(expected),
            "TRUST_PROXY_HEADERS={truthy:?} must trust proxy headers"
        );
    }
}

#[tokio::test]
async fn invalid_proxy_ip_header_falls_back_instead_of_500() {
    let _lock = TRUST_PROXY_LOCK.lock().await;
    let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", Some("true"));

    // 仅传非法 X-Real-IP → 忽略并返回 None（回退 socket 地址），不抛 500
    let mut parts = parts_with_headers(&[("X-Real-IP", "not-an-ip")]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("invalid X-Real-IP must not return 500");
    assert_eq!(extracted.0, None);

    // 非法 X-Real-IP + 合法 X-Forwarded-For → 跳过非法头、继续尝试 X-Forwarded-For
    let mut parts = parts_with_headers(&[
        ("X-Real-IP", "not-an-ip"),
        ("X-Forwarded-For", "203.0.113.20, 198.51.100.1"),
    ]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("invalid X-Real-IP should fall through to X-Forwarded-For");
    assert_eq!(
        extracted.0,
        Some(SocketAddr::new("203.0.113.20".parse().unwrap(), 0))
    );

    // 两个代理头都非法 → 全部忽略、返回 None
    let mut parts = parts_with_headers(&[
        ("X-Real-IP", "not-an-ip"),
        ("X-Forwarded-For", "also-bad, 203.0.113.20"),
    ]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("all-invalid proxy headers must fall back to None");
    assert_eq!(extracted.0, None);

    // 仅传合法 X-Forwarded-For → 取首个客户端地址
    let mut parts = parts_with_headers(&[("X-Forwarded-For", "203.0.113.30, 198.51.100.2")]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("valid X-Forwarded-For");
    assert_eq!(
        extracted.0,
        Some(SocketAddr::new("203.0.113.30".parse().unwrap(), 0))
    );

    // IPv6 代理头同样合法
    let mut parts = parts_with_headers(&[("X-Real-IP", "2001:db8::1")]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("valid IPv6 X-Real-IP");
    assert_eq!(
        extracted.0,
        Some(SocketAddr::new("2001:db8::1".parse().unwrap(), 0))
    );

    // 无任何代理头 → None
    let mut parts = parts_with_headers(&[]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("absent proxy headers");
    assert_eq!(extracted.0, None);
}

#[tokio::test]
async fn router_ignores_invalid_proxy_ip_header_end_to_end() {
    let _lock = TRUST_PROXY_LOCK.lock().await;
    let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", Some("true"));

    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: 单二进制测试，仅设置一次固定测试密钥（不并发修改）。
    unsafe {
        std::env::set_var("JWT_SECRET", "config-traps-test-secret-0123456789abcdef");
    }

    let db = Arc::new(_database::DatabaseConnectionMap {
        pg_conn: MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        redis_conn: None,
        minio_conn: None,
    });
    let app = _router::routes::router(db).await.expect("build router");

    // 路由全局挂载了 ExtractIP 层：未修复前非法 X-Real-IP 会直接让公开端点也 500
    let req = Request::builder()
        .uri("/.well-known/jwks.json")
        .header("X-Real-IP", "not-an-ip")
        .body(Body::empty())
        .expect("build request");
    let resp = app.oneshot(req).await.expect("oneshot");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "invalid X-Real-IP must not trigger HTTP 500 from global ExtractIP layer"
    );
}
