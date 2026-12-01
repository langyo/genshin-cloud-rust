use base64::Engine as _;
use serde::Deserialize;
use std::{collections::HashMap, net::SocketAddr};

use axum::{
    extract::{ConnectInfo, Json, Multipart, Query, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::framework;
use crate::middlewares::{ExtractIP, ExtractUserAgent};
use _functions::functions::system::oauth::{
    ClientCredentials, ClientCredentialsChannel, OauthClientAuthError, authenticate_oauth_client,
    oauth_client_credentials, oauth_password_login, oauth_refresh,
};

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    grant_type: Option<String>,
    // ClientCredentials
    scope: Option<String>,
    // RefreshToken
    refresh_token: Option<String>,
    // 客户端鉴权（Java `allowFormAuthenticationForClients()`：`client_id` /
    // `client_secret` 可作为请求参数出现，query 与表单同权）
    client_id: Option<String>,
    client_secret: Option<String>,
}

/// 本端点支持的 grant（Java 注册了 password / client_credentials / refresh_token
/// 三个 TokenGranter）。
const SUPPORTED_GRANTS: [&str; 3] = ["password", "client_credentials", "refresh_token"];

/// 令牌端点客户端鉴权的 realm 是 Spring
/// `AuthorizationServerSecurityConfigurer` 的默认值 `oauth2/client`。
/// `WWW-Authenticate: Basic realm="oauth2/client"`——
/// `BasicAuthenticationEntryPoint.commence` 的输出（未携带客户端凭据，或 Basic
/// 通道凭据无效）。
const BASIC_CHALLENGE: &str = "Basic realm=\"oauth2/client\"";

/// 请求参数通道凭据无效时的 challenge：`OAuth2AuthenticationEntryPoint`
/// （`typeName = "Form"`，realm 同上）把 `Form realm=…` 前置到
/// `DefaultWebResponseExceptionTranslator` 写的 `Bearer <error summary>` 之前。
const FORM_INVALID_CLIENT_CHALLENGE: &str = "Form realm=\"oauth2/client\", \
     Bearer error=\"invalid_client\", error_description=\"Bad client credentials\"";

/// `/oauth/token` 实际服务的 HTTP 方法列表（规整后的 `Allow` 头格式：大写、
/// 字母序、`", "` 分隔；`HEAD` 由 `GET` 隐式提供）。
const TOKEN_ALLOW_HEADER: &str = "GET, HEAD, POST";

/// `/oauth/token` 的错误响应：Spring OAuth2 错误体
/// （`{"error": …, "error_description": …}`）或 Spring Boot 默认错误体，外加该
/// 响应在 Java 侧附带的头。
///
/// Content-Type 一律 `application/json`：Spring 的 `DefaultOAuth2ExceptionRenderer`
/// 按内容协商选 Jackson 转换器的默认媒体类型（不带 charset），与成功响应显式
/// 写的 `application/json;charset=UTF-8` 不同——这是 Java 的实测行为，不是笔误。
pub struct OAuthError {
    status: StatusCode,
    /// 已序列化的 JSON 文本：Spring Boot 默认错误体经
    /// [`framework::spring_error_body`] 构造以保持 Java 键序
    /// （`timestamp`, `status`, `error`, `message`, `path`），避免
    /// `serde_json::Value`（`BTreeMap`）按键名字母序重排；OAuth2 错误体
    /// `{"error","error_description"}` 本身已是 Java 键序。
    body: String,
    /// OAuth2 错误体带 `Cache-Control: no-store` / `Pragma: no-cache`（Spring
    /// `handleOAuth2Exception` 对每个响应都设）。Spring Boot 默认错误体不带：
    /// Java 上它由网关的 Spring Security 响应头层补齐，本仓库由全局响应头层负责。
    no_store: bool,
    www_authenticate: Option<HeaderValue>,
    allow: Option<HeaderValue>,
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            self.body,
        )
            .into_response();
        let headers = response.headers_mut();
        if self.no_store {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        }
        if let Some(value) = self.www_authenticate {
            headers.insert(header::WWW_AUTHENTICATE, value);
        }
        if let Some(value) = self.allow {
            headers.insert(header::ALLOW, value);
        }
        response
    }
}

/// OAuth2 错误体：JSON 体 `{"error": "...", "error_description": "..."}`
/// （Spring OAuth2 契约；前端 axios 按 `error_description` 提取文案）。
fn oauth_error(code: StatusCode, error: &str, description: &str) -> OAuthError {
    OAuthError {
        status: code,
        body: serde_json::json!({
            "error": error,
            "error_description": description,
        })
        .to_string(),
        no_store: true,
        www_authenticate: None,
        allow: None,
    }
}

/// 未携带客户端凭据 / Basic 通道凭据无效 / 客户端表查询失败：401 + Spring Boot
/// 默认错误体 + Basic challenge。三种情况在 Java 上是同一个入口点
/// （`BasicAuthenticationEntryPoint` → `sendError(401)`），响应完全一致——查询
/// 失败并入其中也是有意为之：不向调用方透露「这个 client_id 存在但后端出错」。
fn client_auth_required(path: &str) -> OAuthError {
    OAuthError {
        status: StatusCode::UNAUTHORIZED,
        body: framework::spring_error_body(StatusCode::UNAUTHORIZED, path),
        no_store: false,
        www_authenticate: Some(HeaderValue::from_static(BASIC_CHALLENGE)),
        allow: None,
    }
}

/// 请求参数通道凭据无效：401 + Spring OAuth2 错误体。未知客户端与密钥错误给
/// 同一响应（Java 在该通道会以 `{"error":"unauthorized","error_description":
/// "客户端不存在"}` 暴露 client_id 是否存在；这里不区分）。
fn client_auth_invalid_form() -> OAuthError {
    OAuthError {
        status: StatusCode::UNAUTHORIZED,
        body: serde_json::json!({
            "error": "invalid_client",
            "error_description": "Bad client credentials",
        })
        .to_string(),
        no_store: true,
        www_authenticate: Some(HeaderValue::from_static(FORM_INVALID_CLIENT_CHALLENGE)),
        allow: None,
    }
}

/// 客户端鉴权通过后的方法不匹配：405 + Spring Boot 默认错误体 + 规整后的 `Allow`。
fn method_not_allowed(path: &str) -> OAuthError {
    OAuthError {
        status: StatusCode::METHOD_NOT_ALLOWED,
        body: framework::spring_error_body(StatusCode::METHOD_NOT_ALLOWED, path),
        no_store: false,
        www_authenticate: None,
        allow: Some(HeaderValue::from_static(TOKEN_ALLOW_HEADER)),
    }
}

/// 令牌端点的成功响应。Java `TokenEndpoint.getResponse` 显式写
/// `Cache-Control: no-store` / `Pragma: no-cache` / `Content-Type:
/// application/json;charset=UTF-8`，且**不带** `Expires`。
fn token_response(body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=UTF-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// 解码 `Authorization: Basic` 的 base64 载荷。Spring `BasicAuthenticationConverter`
/// 用 `Base64.getDecoder()`（标准字母表、不强制补位）；解析失败被当作「未携带
/// 凭据」，这里同样返回 `None`。
fn decode_basic_payload(encoded: &str) -> Option<String> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

    let bytes = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded.trim_end_matches('=')))
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// 解析 OAuth 客户端凭据，通道优先级同 Java：
///
/// 1. 请求参数带 `client_id` → 由 `ClientCredentialsTokenEndpointFilter` 鉴权：
///    `client_id` 去空白（Java `clientId.trim()`），`client_secret` 缺省为空串。
///    此时 Basic 头被忽略——参数鉴权一旦失败即 401，不会回退到 Basic；
/// 2. 否则解析 `Authorization: Basic base64(client_id:client_secret)`（scheme 大小
///    写不敏感；载荷按**第一个** `:` 切分，没有 `:` 时密钥视为空串）；
/// 3. 两者皆无，或 Basic 头畸形 → `None`。
fn extract_client_credentials(
    authorization: Option<&HeaderValue>,
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Option<ClientCredentials> {
    if let Some(client_id) = client_id {
        return Some(ClientCredentials {
            client_id: client_id.trim().to_string(),
            client_secret: client_secret.unwrap_or_default(),
            channel: ClientCredentialsChannel::RequestParameter,
        });
    }

    let header = authorization?.to_str().ok()?.trim();
    let encoded = header
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("Basic "))
        .map(|_| header[6..].trim())?;
    let decoded = decode_basic_payload(encoded)?;
    let (client_id, client_secret) = decoded.split_once(':').unwrap_or((decoded.as_str(), ""));
    Some(ClientCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        channel: ClientCredentialsChannel::Basic,
    })
}

#[tracing::instrument(skip(db, req, query))]
pub async fn oauth(
    State(db): State<crate::routes::SharedDb>,
    ConnectInfo(native_ip): ConnectInfo<SocketAddr>,
    ExtractIP(ip): ExtractIP,
    ExtractUserAgent(user_agent): ExtractUserAgent,
    Query(query): Query<LoginQuery>,
    req: axum::extract::Request,
) -> Result<Response, OAuthError> {
    use axum::extract::FromRequest;

    let ip = ip.unwrap_or(native_ip);

    // 表单字段的三种到达通道（Java Spring OAuth2 全兼容：GET/POST ×
    // query/form，form 同时接受 multipart 与 x-www-form-urlencoded）：
    // - multipart/form-data（前端 FormData 登录）；
    // - application/x-www-form-urlencoded（标准 OAuth2 客户端与旧前端的
    //   refresh 请求）；
    // - 其余（JSON / 空 body）：字段只可能在 query 里。JSON 体**不**解析——
    //   Java 的 `request.getParameter` 同样只认 query 与 urlencoded 表单，
    //   把表单字段放进 JSON 体等于没带（B4）。
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let authorization = parts.headers.get(header::AUTHORIZATION).cloned();
    let path = parts.uri.path().to_string();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .map_err(|err| {
            oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("Failed to read body: {err}"),
            )
        })?;
    let req = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));

    let form_fields: HashMap<String, String> = if content_type.starts_with("multipart/form-data") {
        let mut ret = HashMap::new();
        if let Ok(mut form) = Multipart::from_request(req, &()).await {
            while let Some(field) = form.next_field().await.map_err(|err| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &format!("Failed to read form field: {err}"),
                )
            })? {
                let name = field
                    .name()
                    .ok_or_else(|| {
                        oauth_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_request",
                            "Field name is required",
                        )
                    })?
                    .to_string();
                let value = field.text().await.map_err(|err| {
                    oauth_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        &format!("Failed to read form field {name}: {err}"),
                    )
                })?;
                ret.insert(name, value);
            }
        }
        ret
    } else if content_type.starts_with("application/x-www-form-urlencoded") {
        axum::extract::Form::from_request(req, &())
            .await
            .map(|axum::extract::Form(map)| map)
            .unwrap_or_default()
    } else {
        HashMap::new()
    };
    // 统一参数视图：form 字段优先、query 兜底 —— Java Spring OAuth2 的
    // GET/POST × query/form 四种组合全兼容。password 的 username/password
    // 只可能来自 form（query 里没有这两个字段，避免把口令塞进 URL）。
    let param = |name: &str| -> Option<String> {
        form_fields.get(name).cloned().or_else(|| match name {
            "grant_type" => query.grant_type.clone(),
            "scope" => query.scope.clone(),
            "refresh_token" => query.refresh_token.clone(),
            "client_id" => query.client_id.clone(),
            "client_secret" => query.client_secret.clone(),
            _ => None,
        })
    };

    // ① 客户端鉴权。Java 上它发生在过滤器层（BasicAuthenticationFilter /
    // ClientCredentialsTokenEndpointFilter），先于 `TokenEndpoint` 的一切参数
    // 校验——凭据不过关时，请求体长什么样无关紧要。
    let Some(credentials) = extract_client_credentials(
        authorization.as_ref(),
        param("client_id"),
        param("client_secret"),
    ) else {
        return Err(client_auth_required(&path));
    };
    let client = match authenticate_oauth_client(db.as_ref(), &credentials).await {
        Ok(client) => client,
        Err(OauthClientAuthError::Lookup(err)) => {
            // fail-closed：客户端表不可读（表缺失 / 连接故障 / 行无法解析）时
            // 拒绝签发。错误链只进服务端日志，不回传客户端。
            tracing::error!(
                error = %format!("{err:#}"),
                "oauth client lookup failed; refusing to issue a token"
            );
            return Err(client_auth_required(&path));
        },
        Err(OauthClientAuthError::InvalidCredentials) => {
            // 不回显 client_id：它来自不受信的请求，写进日志等于给日志注入入口。
            tracing::warn!(
                channel = ?credentials.channel,
                "oauth client authentication failed"
            );
            return Err(match credentials.channel {
                ClientCredentialsChannel::Basic => client_auth_required(&path),
                ClientCredentialsChannel::RequestParameter => client_auth_invalid_form(),
            });
        },
    };

    // ①b 方法校验：Java 先在过滤器层完成客户端鉴权，再在 `TokenEndpoint`
    // 拒绝非允许方法——无凭据的 `DELETE /oauth/token` 因此返回 401 而非 405。
    // 仅在客户端凭据通过后拒绝其余方法（保留 POST 与 GET，HEAD 由 GET 隐式提供）。
    if !matches!(method, Method::POST | Method::GET | Method::HEAD) {
        return Err(method_not_allowed(&path));
    }

    // ② grant 校验，顺序同 `TokenEndpoint.postAccessToken` → 各 TokenGranter：
    //    缺 grant_type → 不支持的 grant → 该客户端未获授权使用此 grant。
    let grant_type = param("grant_type")
        .map(|g| g.trim().to_string())
        .ok_or_else(|| {
            oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Missing grant type",
            )
        })?;
    if !SUPPORTED_GRANTS.contains(&grant_type.as_str()) {
        return Err(oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Unsupported grant type",
        ));
    }
    client
        .authorize_grant(&grant_type)
        .map_err(|message| oauth_error(StatusCode::BAD_REQUEST, "unauthorized_client", &message))?;

    match grant_type.as_str() {
        "password" => {
            let username = param("username").ok_or_else(|| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Username is required",
                )
            })?;
            let password = param("password").ok_or_else(|| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Password is required",
                )
            })?;
            Ok(token_response(
                Json(
                    oauth_password_login(db.as_ref(), username, password, ip, user_agent)
                        .await
                        .map_err(|e| {
                            // Java/Spring OAuth2 契约：账密失败 -> 400 invalid_grant
                            // "Bad credentials"（前端据此映射「账号或密码错误」）。
                            tracing::warn!("password grant failed: {e}");
                            oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "Bad credentials")
                        })?,
                )
                .into_response(),
            ))
        },
        "client_credentials" => {
            let scope = param("scope").ok_or_else(|| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Scope is required for client credentials",
                )
            })?;
            Ok(token_response(
                Json(
                    oauth_client_credentials(db.as_ref(), ip, scope)
                        .await
                        .map_err(|e| {
                            tracing::warn!("client_credentials grant failed: {e}");
                            oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &e.to_string())
                        })?,
                )
                .into_response(),
            ))
        },
        "refresh_token" => {
            let refresh_token = param("refresh_token").ok_or_else(|| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Refresh token is required for refresh token grant type",
                )
            })?;
            let ret = oauth_refresh(db.as_ref(), refresh_token, ip, user_agent)
                .await
                .map_err(|e| {
                    tracing::warn!("refresh grant failed: {e}");
                    oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", &e.to_string())
                })?;
            Ok(token_response(Json(ret).into_response()))
        },
        // 已在上方按 `SUPPORTED_GRANTS` 拦截；此处只为穷尽匹配。
        _ => Err(oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Unsupported grant type",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientCredentialsChannel, LoginQuery, extract_client_credentials};
    use axum::{extract::Query, http::HeaderValue};
    use base64::Engine as _;

    fn basic(client_id: &str, client_secret: &str) -> HeaderValue {
        let payload = base64::engine::general_purpose::STANDARD
            .encode(format!("{client_id}:{client_secret}"));
        HeaderValue::from_str(&format!("Basic {payload}")).expect("valid header value")
    }

    fn basic_raw(value: &str) -> HeaderValue {
        HeaderValue::from_str(value).expect("valid header value")
    }

    /// The frontend refresh grant posts `/oauth/token?grant_type=refresh_token&…`
    /// with a JSON content type (no form body); client credentials similarly
    /// arrive as query params. The `LoginQuery` shape must deserialize the
    /// exact query strings the frontend sends — an earlier typed enum variant
    /// rejected every value at the extractor stage and silently killed token
    /// refresh for all clients.
    #[test]
    fn login_query_parses_frontend_refresh_and_client_credentials_params() {
        let uri = "/oauth/token?grant_type=refresh_token&refresh_token=abc.def"
            .parse::<axum::http::Uri>()
            .unwrap();
        let Query(q) = Query::<LoginQuery>::try_from_uri(&uri).expect("refresh query must parse");
        assert_eq!(q.grant_type.as_deref(), Some("refresh_token"));
        assert_eq!(q.refresh_token.as_deref(), Some("abc.def"));

        let uri = "/oauth/token?grant_type=client_credentials&scope=all"
            .parse::<axum::http::Uri>()
            .unwrap();
        let Query(q) =
            Query::<LoginQuery>::try_from_uri(&uri).expect("client_credentials query must parse");
        assert_eq!(q.grant_type.as_deref(), Some("client_credentials"));
        assert_eq!(q.scope.as_deref(), Some("all"));

        let uri = "/oauth/token".parse::<axum::http::Uri>().unwrap();
        let Query(q) = Query::<LoginQuery>::try_from_uri(&uri).expect("bare query must parse");
        assert!(q.grant_type.is_none());
    }

    /// 前端 refresh 的真实 query（`URLSearchParams` 序列化）里的客户端参数也能被
    /// `LoginQuery` 接住（`allowFormAuthenticationForClients` 的 query 通道）。
    #[test]
    fn login_query_parses_client_credentials_params() {
        let uri = "/oauth/token?grant_type=refresh_token&refresh_token=abc.def&client_id=web&client_secret=test-secret"
            .parse::<axum::http::Uri>()
            .unwrap();
        let Query(q) = Query::<LoginQuery>::try_from_uri(&uri).expect("query must parse");
        assert_eq!(q.client_id.as_deref(), Some("web"));
        assert_eq!(q.client_secret.as_deref(), Some("test-secret"));
    }

    /// Basic 通道：`base64(client_id:client_secret)`，按第一个 `:` 切分——密钥里
    /// 的 `:` 不丢。scheme 名大小写不敏感（Spring `startsWithIgnoreCase`）。
    #[test]
    fn basic_credentials_are_decoded_and_split_on_first_colon() {
        let creds = extract_client_credentials(Some(&basic("web", "s3:cr:et")), None, None)
            .expect("basic credentials");
        assert_eq!(creds.client_id, "web");
        assert_eq!(creds.client_secret, "s3:cr:et");
        assert_eq!(creds.channel, ClientCredentialsChannel::Basic);

        let lower = extract_client_credentials(
            Some(&basic_raw(&format!(
                "bAsIc {}",
                base64::engine::general_purpose::STANDARD.encode("web:test-secret")
            ))),
            None,
            None,
        )
        .expect("scheme is case-insensitive");
        assert_eq!(lower.client_id, "web");
        assert_eq!(lower.client_secret, "test-secret");

        // 头值前后空白不影响解析（Spring 先 `header.trim()`）。
        let padded = extract_client_credentials(
            Some(&basic_raw(&format!(
                "  Basic {}  ",
                base64::engine::general_purpose::STANDARD.encode("web:test-secret")
            ))),
            None,
            None,
        )
        .expect("surrounding whitespace is ignored");
        assert_eq!(padded.client_secret, "test-secret");
    }

    /// 请求参数通道优先于 Basic 头（Java 先跑 ClientCredentialsTokenEndpointFilter），
    /// `client_id` 去空白，`client_secret` 缺省为空串。
    #[test]
    fn request_parameters_take_precedence_over_basic_header() {
        let creds = extract_client_credentials(
            Some(&basic("basic-client", "basic-secret")),
            Some("  web ".into()),
            None,
        )
        .expect("parameter credentials");
        assert_eq!(creds.client_id, "web");
        assert_eq!(creds.client_secret, "");
        assert_eq!(creds.channel, ClientCredentialsChannel::RequestParameter);
    }

    /// 两个通道都没带、或 Basic 头畸形 → `None`（= 「未携带客户端凭据」）。
    #[test]
    fn missing_or_malformed_credentials_resolve_to_none() {
        assert!(extract_client_credentials(None, None, None).is_none());
        // 畸形 Basic：非 base64 / 非 UTF-8 载荷 / scheme 不是 Basic。
        assert!(
            extract_client_credentials(Some(&basic_raw("Basic !!!not-base64!!!")), None, None)
                .is_none()
        );
        assert!(
            extract_client_credentials(
                Some(&basic_raw(&format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0xfd])
                ))),
                None,
                None
            )
            .is_none()
        );
        assert!(
            extract_client_credentials(Some(&basic_raw("Bearer abc.def.ghi")), None, None)
                .is_none()
        );
        assert!(extract_client_credentials(Some(&basic_raw("")), None, None).is_none());
    }

    /// Basic 载荷没有 `:` → 密钥为空串（Spring 的 `indexOf(":") == -1` 分支）；
    /// base64 不补位也能解（Java `Base64.getDecoder()` 不强制 padding）。
    #[test]
    fn basic_payload_without_colon_or_padding_is_tolerated() {
        let creds = extract_client_credentials(
            Some(&basic_raw("Basic d2Vi")), // "web"
            None,
            None,
        )
        .expect("payload without colon");
        assert_eq!(creds.client_id, "web");
        assert_eq!(creds.client_secret, "");
    }

    /// `/oauth/token` 的 Spring Boot 错误体（401 / 405）经 `framework::spring_error_body`
    /// 输出，键序保持 Java 的 `timestamp, status, error, message, path`（不按
    /// 字母序重排）；405 附带规整后的 `Allow: GET, HEAD, POST`。
    #[tokio::test]
    async fn spring_boot_oauth_errors_preserve_java_key_order_and_headers() {
        use axum::http::header;
        use axum::response::IntoResponse;

        let unauth = super::client_auth_required("/oauth/token").into_response();
        assert_eq!(unauth.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static("Basic realm=\"oauth2/client\""))
        );
        assert!(unauth.headers().get(header::ALLOW).is_none());
        let bytes = axum::body::to_bytes(unauth.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.starts_with("{\"timestamp\":\""), "body = {text}");
        let tail = text.find(",\"status\":").expect("status follows timestamp");
        assert_eq!(
            &text[tail..],
            ",\"status\":401,\"error\":\"Unauthorized\",\"message\":\"\",\"path\":\"/oauth/token\"}"
        );

        let mna = super::method_not_allowed("/oauth/token").into_response();
        assert_eq!(mna.status(), axum::http::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            mna.headers().get(header::ALLOW),
            Some(&HeaderValue::from_static("GET, HEAD, POST"))
        );
        assert!(mna.headers().get(header::WWW_AUTHENTICATE).is_none());
        let bytes = axum::body::to_bytes(mna.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.starts_with("{\"timestamp\":\""), "body = {text}");
        let tail = text.find(",\"status\":").expect("status follows timestamp");
        assert_eq!(
            &text[tail..],
            ",\"status\":405,\"error\":\"Method Not Allowed\",\"message\":\"\",\"path\":\"/oauth/token\"}"
        );
    }
}
