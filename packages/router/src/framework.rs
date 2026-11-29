//! HTTP 框架层行为对齐（Java 基线 = Spring Boot 2.3.12 + Spring Security 5.3.9）。
//!
//! Java 侧与业务无关的「框架级」线上行为全部来自 Spring 默认配置。本模块在
//! axum 上复刻其中前端可观测、又无法直接用现成层表达的部分，均由
//! [`crate::routes::router`] 挂载：
//!
//! - [`cache_headers`]：Spring Security 禁缓存三件套（`Cache-Control` /
//!   `Pragma` / `Expires`）的整组判定（固定安全头由 `SetResponseHeaderLayer`
//!   负责，见 router）；
//! - [`rewrite_framework_rejection`]：axum 提取器 / 方法路由的纯文本拒绝改写为
//!   Spring Boot `BasicErrorController` 错误体（400 / 405 / 415，422 归并为 400）；
//! - [`spring_error_response`]：上述错误体的构造器，未知路由的 404 兜底同用；
//! - [`cors_vary`]：`Vary` 头仅在请求携带 `Origin` 时出现。
//!
//! 业务层契约不在本模块范围：`RouteError` 的 R 包装（HTTP 200 + `errorStatus`）
//! 见 [`crate::routes::internal_error`]，鉴权的 401/403 保持各自形状。

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// Spring Boot 2.3 `BasicErrorController` 的错误体；字段顺序即 JSON 键序。
///
/// `message` 恒为空串：Boot 2.3 起 `server.error.include-message=never` 为
/// 默认值，异常文案不出网（Rust 侧同理——axum 的拒绝文案只进服务端日志）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpringError<'a> {
    pub timestamp: String,
    pub status: u16,
    pub error: &'static str,
    pub message: &'static str,
    pub path: &'a str,
}

/// 构造指定状态码的 Spring 错误体。
///
/// - `timestamp`：Jackson 对 `java.util.Date` 的默认输出——ISO-8601、毫秒精度、
///   UTC 偏移写作 `+00:00`；
/// - `error`：Spring `HttpStatus.getReasonPhrase()`，与 HTTP 规范的 reason
///   phrase 同文（"Not Found" / "Bad Request" / "Method Not Allowed" …）。
pub fn spring_error(status: StatusCode, path: &str) -> SpringError<'_> {
    SpringError {
        timestamp: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3f+00:00")
            .to_string(),
        status: status.as_u16(),
        error: status.canonical_reason().unwrap_or(""),
        message: "",
        path,
    }
}

/// [`spring_error`] 的 JSON 文本。
pub fn spring_error_body(status: StatusCode, path: &str) -> String {
    // 结构体字段均为字符串 / 整数，序列化不可能失败。
    serde_json::to_string(&spring_error(status, path)).expect("spring error body serializes")
}

/// 以 Spring 错误体响应：状态码原样，`content-type: application/json`。
pub fn spring_error_response(status: StatusCode, path: &str) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        spring_error_body(status, path),
    )
        .into_response()
}

/// 响应若属于「框架级拒绝」，返回它应改写成的 Spring 状态码。
///
/// axum 的提取器以纯文本回应请求错误，状态码与 Spring MVC 不尽相同：
///
/// | 情形 | axum | Spring MVC |
/// | --- | --- | --- |
/// | JSON 合法但字段类型不符 / 缺字段 | 422 | 400 |
/// | JSON 语法错误、`Path`/`Query` 反序列化失败 | 400 | 400 |
/// | 路径存在但方法不匹配 | 405（空体） | 405 |
/// | `Json` 缺少 JSON content-type | 415 | 415 |
///
/// 只认「无 content-type 或 `text/plain`」的响应——即 axum 拒绝或临时纯文本
/// 错误；已带 JSON 等类型的响应（`RouteError`、OAuth 错误体）不在此列。
/// 401/403 与 408 超时不改写。
fn spring_status(response: &Response) -> Option<StatusCode> {
    let status = match response.status().as_u16() {
        400 | 405 | 415 => response.status(),
        422 => StatusCode::BAD_REQUEST,
        _ => return None,
    };
    let plain = match content_type(response.headers()) {
        None => true,
        Some(mime) => mime.eq_ignore_ascii_case("text/plain"),
    };
    plain.then_some(status)
}

/// `content-type` 的 media type 部分（去掉 `; charset=...` 等参数）。
fn content_type(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    Some(value.split(';').next().unwrap_or("").trim())
}

/// 读取被丢弃的 axum 拒绝文案的上限：只为写日志，超限即放弃读取。
const REJECTION_LOG_LIMIT: usize = 8 * 1024;

/// 框架级拒绝 → Spring 错误体（判定见 [`spring_status`]）。
///
/// 改写只动状态码、`content-type` 与响应体，其余响应头（如 405 的 `Allow`、
/// CORS 头）原样保留。**仅当判定命中时才读取原始响应体**（有上限），正常
/// 响应与流式响应（二进制文档端点等）不会被缓冲；读到的拒绝文案只写服务端
/// 日志（WARN，与 Spring 的 `DefaultHandlerExceptionResolver` 同级），不上行
/// 给客户端。`/cdn` 代理不挂本层——它的响应体属于上游，见 `routes::router`。
pub async fn rewrite_framework_rejection(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    rewrite_rejection(response, &method, &path).await
}

/// [`rewrite_framework_rejection`] 的核心；`method` 与 `path` 只进日志。
async fn rewrite_rejection(
    mut response: Response,
    method: &axum::http::Method,
    path: &str,
) -> Response {
    let Some(status) = spring_status(&response) else {
        return response;
    };

    let rejection = axum::body::to_bytes(
        std::mem::replace(response.body_mut(), Body::empty()),
        REJECTION_LOG_LIMIT,
    )
    .await;
    let rejection = match rejection {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => "<unreadable>".to_string(),
    };
    // `{:?}` 转义控制字符：文案含请求体片段，不能让换行伪造日志行。
    log::warn!(
        target: "genshin_cloud::framework",
        "framework rejection rewritten: {method} {path} -> {}: {:?}",
        status.as_u16(),
        rejection
    );

    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // 响应体已整体替换，旧的分帧头作废（content-length 由 axum 按新体重算）。
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::TRANSFER_ENCODING);
    *response.body_mut() = Body::from(spring_error_body(status, path));
    response
}

/// 禁缓存三件套（Spring `CacheControlHeadersWriter` 的取值）。
const CACHE_HEADERS: [(header::HeaderName, HeaderValue); 3] = [
    (
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, max-age=0, must-revalidate"),
    ),
    (header::PRAGMA, HeaderValue::from_static("no-cache")),
    (header::EXPIRES, HeaderValue::from_static("0")),
];

/// 逐响应补齐 Spring Security 5.3 的禁缓存三件套。
///
/// 只改响应头，不碰响应体——WebSocket 的 101 升级与流式响应不受影响。
pub async fn cache_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    apply_cache_headers(response.status(), response.headers_mut());
    response
}

/// [`cache_headers`] 的纯函数形态。
///
/// 三件套是**整组**判定（Spring `CacheControlHeadersWriter` 的语义）：响应
/// 已声明 `Cache-Control` / `Pragma` / `Expires` 任一则三件全不写，304 Not
/// Modified 也不写。因此端点自己给出的缓存指令原样保留——例如 `/oauth/token`
/// 的 `Cache-Control: no-store` + `Pragma: no-cache` 不会被补上 `Expires`，
/// 与 Java 一致。
fn apply_cache_headers(status: StatusCode, headers: &mut HeaderMap) {
    let declares_cache = CACHE_HEADERS
        .iter()
        .any(|(name, _)| headers.contains_key(name));
    if status == StatusCode::NOT_MODIFIED || declares_cache {
        return;
    }
    for (name, value) in CACHE_HEADERS {
        headers.insert(name, value);
    }
}

/// CORS 的 `Vary` 头：仅当请求携带 `Origin` 时回 `Vary: origin`。
///
/// tower-http 0.7 的 `CorsLayer` 无条件追加 `Vary: origin`（不区分请求是否
/// 带 Origin）；Java 侧的普通响应不带 `Vary`，同源页面与 API 客户端的请求
/// 因此多出一个响应头。这里把 CORS 层自身的 `Vary` 钉死为空（见
/// [`crate::routes::cors_layer_from`]），由本中间件按请求决定：
///
/// - 无 `Origin`：不是 CORS 请求，没有任何响应头随 Origin 变化，不写 `Vary`；
/// - 有 `Origin`：按 CORS 请求对待，写 `Vary: origin`（响应已声明覆盖
///   `origin` 的 `Vary` 时不重复）。配置了白名单时
///   `Access-Control-Allow-Origin` 随 Origin 变化，缓存必须按 Origin 分键；
///   未配置时多写一个 `Vary` 只是少命中缓存，不会放宽任何访问。
///
/// 必须挂在 CORS 层**外层**：预检（OPTIONS）响应由 CORS 层直接短路返回，
/// 不再经过内层中间件。
pub async fn cors_vary(request: Request, next: Next) -> Response {
    let cors_request = request.headers().contains_key(header::ORIGIN);
    let mut response = next.run(request).await;
    if cors_request && !vary_covers_origin(response.headers()) {
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("origin"));
    }
    response
}

/// 现有 `Vary` 是否已覆盖 `Origin`（多个头值、逗号分隔、`*` 通配均算）。
fn vary_covers_origin(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|name| {
            let name = name.trim();
            name == "*" || name.eq_ignore_ascii_case("origin")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 辅助：某个响应头有且仅有一个值时返回它。
    fn only_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        let mut values = headers.get_all(name).iter();
        let value = values.next()?.to_str().ok()?;
        if values.next().is_some() {
            return None;
        }
        Some(value)
    }

    /// 辅助：构造指定状态码与 content-type 的空体响应。
    fn plain(status: StatusCode, content_type: Option<&str>) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap();
        if let Some(mime) = content_type {
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_str(mime).unwrap());
        }
        response
    }

    /// 错误体的键序与取值对齐 Spring Boot 2.3 `BasicErrorController`。
    #[test]
    fn spring_error_body_matches_basic_error_controller_shape() {
        let body = spring_error_body(StatusCode::NOT_FOUND, "/api/__missing__");
        let prefix = "{\"timestamp\":\"";
        let Some(rest) = body.strip_prefix(prefix) else {
            panic!("body must start with the timestamp key: {body}");
        };
        let (timestamp, tail) = rest.split_once('"').expect("timestamp is quoted");
        assert_eq!(
            tail,
            ",\"status\":404,\"error\":\"Not Found\",\"message\":\"\",\"path\":\"/api/__missing__\"}"
        );

        // Jackson 默认格式：ISO-8601、恰好 3 位毫秒、UTC 偏移 `+00:00`。
        assert_eq!(timestamp.len(), 29, "unexpected timestamp: {timestamp}");
        assert!(
            timestamp.ends_with("+00:00"),
            "unexpected timestamp: {timestamp}"
        );
        chrono::DateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S%.3f%:z")
            .unwrap_or_else(|e| panic!("timestamp is not ISO-8601: {e}"));
    }

    /// `error` 取 Spring 的 reason phrase，`status` / `message` / `path` 原样。
    #[test]
    fn spring_error_reason_phrase_follows_status() {
        let cases = [
            (StatusCode::BAD_REQUEST, "Bad Request"),
            (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"),
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type"),
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        ];
        for (status, reason) in cases {
            let error = spring_error(status, "/x");
            assert_eq!(error.error, reason);
            assert_eq!(error.status, status.as_u16());
            assert_eq!(error.message, "");
            assert_eq!(error.path, "/x");
        }
    }

    /// 端点未声明缓存指令 → 写入 Spring 的禁缓存三件套（取值逐一对齐
    /// `CacheControlHeadersWriter`）。
    #[test]
    fn cache_headers_insert_the_trio_when_nothing_is_declared() {
        let mut headers = HeaderMap::new();
        apply_cache_headers(StatusCode::OK, &mut headers);

        assert_eq!(headers.len(), 3);
        assert_eq!(
            only_header(&headers, "cache-control"),
            Some("no-cache, no-store, max-age=0, must-revalidate")
        );
        assert_eq!(only_header(&headers, "pragma"), Some("no-cache"));
        assert_eq!(only_header(&headers, "expires"), Some("0"));
    }

    /// 整组判定：端点已声明三者任一，三件全不写（/oauth/token 的
    /// `Cache-Control: no-store` + `Pragma: no-cache` 因此不会被补 `Expires`）。
    #[test]
    fn cache_trio_is_skipped_as_a_group_once_any_is_declared() {
        for (name, value) in [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
            (header::EXPIRES, "0"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
            headers.insert(&name, HeaderValue::from_static(value));
            apply_cache_headers(StatusCode::OK, &mut headers);

            assert_eq!(only_header(&headers, name.as_str()), Some(value));
            for (other, _) in CACHE_HEADERS {
                if other != name {
                    assert!(
                        !headers.contains_key(&other),
                        "{other} must not be added when {name} is declared"
                    );
                }
            }
            // 其它响应头原样保留。
            assert_eq!(only_header(&headers, "x-frame-options"), Some("DENY"));
        }
    }

    /// 304 Not Modified 不写禁缓存三件套（Spring 同款例外）。
    #[test]
    fn cache_trio_is_skipped_on_not_modified() {
        let mut headers = HeaderMap::new();
        apply_cache_headers(StatusCode::NOT_MODIFIED, &mut headers);

        assert!(headers.is_empty());
    }

    /// 框架拒绝判定表：axum 的纯文本 400/405/415/422 命中（422 → 400），
    /// 其它状态码或带类型的响应不命中。
    #[test]
    fn spring_status_only_matches_plain_framework_rejections() {
        // (axum 状态码, content-type, 改写后的 Spring 状态码)
        let cases: &[(u16, Option<&str>, Option<u16>)] = &[
            (422, None, Some(400)),
            (422, Some("text/plain; charset=utf-8"), Some(400)),
            (400, Some("text/plain; charset=utf-8"), Some(400)),
            (405, None, Some(405)),
            (415, Some("text/plain; charset=utf-8"), Some(415)),
            // 不命中：已带类型（业务 JSON 错误体、OAuth 错误体）。
            (400, Some("application/json"), None),
            (400, Some("application/json; charset=utf-8"), None),
            (405, Some("text/html"), None),
            (422, Some("application/problem+json"), None),
            // 不命中：其它状态码一律原样放行（含 401/403/408）。
            (401, None, None),
            (401, Some("text/plain; charset=utf-8"), None),
            (403, None, None),
            (408, None, None),
            (413, Some("text/plain; charset=utf-8"), None),
            (404, Some("text/plain; charset=utf-8"), None),
            (500, Some("text/plain; charset=utf-8"), None),
            (200, Some("text/plain; charset=utf-8"), None),
            (101, None, None),
        ];
        for &(status, content_type, expected) in cases {
            let status = StatusCode::from_u16(status).unwrap();
            let expected = expected.map(|code| StatusCode::from_u16(code).unwrap());
            assert_eq!(
                spring_status(&plain(status, content_type)),
                expected,
                "unexpected decision for {status} / {content_type:?}"
            );
        }
    }

    /// 辅助：读出响应体文本。
    async fn text_of(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// 改写命中（422 纯文本 → Spring 400）：content-type 换成 JSON，旧分帧头
    /// 作废，其余响应头保留，响应体是 Spring 错误体。
    #[tokio::test]
    async fn rewrite_rejection_turns_plain_422_into_spring_400() {
        let response = Response::builder()
            .status(StatusCode::UNPROCESSABLE_ENTITY)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CONTENT_LENGTH, "5")
            .header("x-trace", "abc")
            .body(Body::from("nope!"))
            .unwrap();

        let response = rewrite_rejection(response, &axum::http::Method::POST, "/api/x").await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let headers = response.headers();
        assert_eq!(content_type(headers), Some("application/json"));
        assert!(!headers.contains_key(header::CONTENT_LENGTH));
        assert!(!headers.contains_key(header::TRANSFER_ENCODING));
        assert_eq!(only_header(headers, "x-trace"), Some("abc"));

        // The body carries the current time, so compare it field by field
        // instead of against a freshly generated string: two calls may land in
        // different milliseconds (and do on some platforms).
        let body: serde_json::Value =
            serde_json::from_str(&text_of(response).await).expect("spring error body is JSON");
        assert_eq!(body["status"], serde_json::json!(400));
        assert_eq!(body["error"], "Bad Request");
        assert_eq!(body["message"], "");
        assert_eq!(body["path"], "/api/x");
        let timestamp = body["timestamp"].as_str().expect("timestamp is a string");
        assert!(
            chrono::DateTime::parse_from_rfc3339(timestamp).is_ok(),
            "timestamp is ISO-8601: {timestamp}"
        );
    }

    /// 改写命中（405）：状态码与 `Allow` 保留，空体换成 Spring 错误体。
    #[tokio::test]
    async fn rewrite_rejection_keeps_405_status_and_allow_header() {
        let response = Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap();

        let response = rewrite_rejection(response, &axum::http::Method::POST, "/health").await;

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(only_header(response.headers(), "allow"), Some("GET"));
        let body = text_of(response).await;
        let tail = body
            .find(",\"status\":")
            .expect("status key follows timestamp");
        assert_eq!(
            &body[tail..],
            ",\"status\":405,\"error\":\"Method Not Allowed\",\"message\":\"\",\"path\":\"/health\"}"
        );
    }

    /// 未命中：响应原样返回——状态码、全部响应头（含 content-length）与
    /// 响应体逐字节不变，响应体不会被读取后重组。
    #[tokio::test]
    async fn rewrite_rejection_leaves_non_rejections_untouched() {
        let cases = [
            (StatusCode::OK, "application/json", "{\"ok\":true}"),
            (
                StatusCode::BAD_REQUEST,
                "application/json",
                "{\"error\":\"invalid_request\"}",
            ),
            (
                StatusCode::UNAUTHORIZED,
                "text/plain; charset=utf-8",
                "no token",
            ),
            (StatusCode::REQUEST_TIMEOUT, "", ""),
        ];
        for (status, content_type_value, text) in cases {
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_LENGTH, text.len());
            if !content_type_value.is_empty() {
                builder = builder.header(header::CONTENT_TYPE, content_type_value);
            }
            let response = builder.body(Body::from(text)).unwrap();

            let response = rewrite_rejection(response, &axum::http::Method::GET, "/x").await;

            assert_eq!(response.status(), status);
            let length = text.len().to_string();
            assert_eq!(
                only_header(response.headers(), "content-length"),
                Some(length.as_str())
            );
            let expected_mime = content_type_value
                .split(';')
                .next()
                .filter(|mime| !mime.is_empty());
            assert_eq!(content_type(response.headers()), expected_mime);
            assert_eq!(text_of(response).await, text);
        }
    }

    /// `Vary` 覆盖判定：大小写、逗号列表、多值与 `*` 通配。
    #[test]
    fn vary_covers_origin_handles_lists_case_and_wildcard() {
        let mut headers = HeaderMap::new();
        assert!(!vary_covers_origin(&headers));

        for vary in ["Origin", "origin", "accept-encoding, ORIGIN", "*"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::VARY, HeaderValue::from_str(vary).unwrap());
            assert!(vary_covers_origin(&headers), "{vary} must cover origin");
        }

        headers = HeaderMap::new();
        headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        headers.append(header::VARY, HeaderValue::from_static("origin"));
        assert!(vary_covers_origin(&headers));

        headers = HeaderMap::new();
        headers.insert(
            header::VARY,
            HeaderValue::from_static("accept-encoding, accept-language"),
        );
        assert!(!vary_covers_origin(&headers));
    }
}
