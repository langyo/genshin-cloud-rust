//! CDN 反代模块（挂载于 `/cdn`）：
//! - 上游透传：其余 CDN 路径代理到 `CDN_UPSTREAM` 配置的上游；
//! - 白名单图片代理：`?u=` 参数仅在 host 白名单内放行（防 SSRF）；
//! - dadian 本地兜底：`/dadian-preview.json.bz2` 优先读本地预生成配置，
//!   未配置时返回内置空配置；
//! - bz2 缓存戳：兜底配置以 bz2 压缩输出。

use axum::Router;

/// CDN 上游地址：默认 `v3.yuanshen.site`，可用 `CDN_UPSTREAM` 环境变量覆盖
/// （例如自建 CDN 或内网镜像）。URL 不带尾斜杠。
fn cdn_upstream() -> String {
    std::env::var("CDN_UPSTREAM")
        .unwrap_or_else(|_| "https://v3.yuanshen.site".into())
        .trim_end_matches('/')
        .to_string()
}

/// 从 URL 字符串中提取 host（小写、去端口）；解析失败、非 http(s)、带 userinfo
/// 或畸形 URI 一律返回 None。必须使用与 reqwest 相同的 WHATWG 解析器，手写
/// 切分会在反斜杠/编码上与真实请求目标产生分歧（SSRF 白名单绕过）。
fn url_host(url: &str) -> Option<String> {
    // Parse with the same WHATWG URL parser reqwest uses; the previous manual
    // split treated `\@` as a userinfo separator while the URL parser treats
    // the backslash as a path delimiter, letting `http://127.0.0.1\@allowed`
    // pass the whitelist as `allowed` and then fetch 127.0.0.1 (SSRF).
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        // Whitelist entries are bare hosts; userinfo only creates ambiguity.
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(host)
}

/// `u=` 图片代理的 host 白名单（小写、无端口）。functions 层图片地址改写的
/// 触发 host（`IMAGE_PROXY_TRIGGER_HOST`）必须在其中——改写结果只经由
/// 本代理取图，见文件末尾的单测。
const IMG_PROXY_ALLOWED_HOSTS: [&str; 4] = [
    "ddns.minemc.top",
    "assets.yuanshen.site",
    "tiles.yuanshen.site",
    "v3.yuanshen.site",
];

/// 本地 dadian 配置文件路径（`CDN_DADIAN_CONFIG`，可选）。
/// 指向一个预生成的 bz2 压缩配置；未设置时 `/cdn/dadian-preview.json.bz2`
/// 降级为内置的空配置（开发期行为）。
fn dadian_config_file() -> Option<Vec<u8>> {
    let path = std::env::var("CDN_DADIAN_CONFIG").ok()?;
    std::fs::read(path).ok()
}

/// CDN proxy with fallback. Tries remote CDN first, falls back to a locally
/// generated minimal dadian config if the remote file is unavailable.
pub(super) fn cdn_proxy() -> axum::Router {
    use axum::extract::State;
    use axum::http::Request;
    use axum::response::{IntoResponse, Response};
    use futures_util::StreamExt;
    use std::time::Duration;

    // 白名单：初始 URL 与每一跳重定向的 host 都必须留在名单内（或是
    // CDN_UPSTREAM 配置的 host）——否则白名单站的 30x 可能把代理带进内网
    // 地址（重定向型 SSRF）。

    // 通用客户端（代理运维配置的 CDN_UPSTREAM，path 由调用方拼接）**不跟随
    // 重定向**（round-8 P2-03）：上游的 30x 原样透传给调用方（状态 + Location
    // 头，浏览器自行决定是否跟随），服务端绝不替调用方去访问 Location 指向的
    // 地址——否则上游一旦被劫持或存在开放重定向，代理就成了打内网的跳板。
    // 上游挂起时不能无限等待：连接 5s、整体 15s 超时。
    let client = std::sync::Arc::new(
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build cdn client"),
    );
    // Strict client for the user-influenced img-proxy only: every redirect
    // hop is re-validated against the whitelist (a whitelisted site's 30x must
    // not lead the proxy into an internal address); the generic CDN client
    // above follows no redirect at all.
    let img_client = {
        let allowed: std::sync::Arc<[String]> =
            std::sync::Arc::new(IMG_PROXY_ALLOWED_HOSTS.map(String::from));
        let upstream = cdn_upstream();
        let upstream_host = url_host(&upstream);
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                // Custom policies get no automatic loop cap — enforce one.
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                let host = attempt.url().host_str().unwrap_or_default();
                if allowed.iter().any(|a| a == host) || upstream_host.as_deref() == Some(host) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .expect("build img proxy client")
    };
    let upstream = cdn_upstream();
    let dadian_override = dadian_config_file();

    Router::new()
        .fallback(
            move |State(client): State<std::sync::Arc<reqwest::Client>>,
                  req: Request<axum::body::Body>| {
                let client = client.clone();
                let img_client = img_client.clone();
                let upstream = upstream.clone();
                let dadian_override = dadian_override.clone();
                async move {
                    let path = req.uri().path().trim_start_matches("/cdn");

                    // Special case: serve locally generated dadian config
                    if path == "/dadian-preview.json.bz2" {
                        let bz2_bytes = match dadian_override {
                            Some(bytes) => bytes,
                            None => {
                                let config = serde_json::json!({
                                    "tiles": {},
                                    "application": {"avatar": [], "nameCard": []},
                                    "editor": {},
                                    "plugins": {}
                                });
                                let json_bytes = serde_json::to_vec(&config).unwrap_or_default();
                                bz2_bump(&json_bytes)
                            },
                        };
                        return Response::builder()
                            .status(200)
                            .header("Content-Type", "application/octet-stream")
                            .header("Access-Control-Allow-Origin", "*")
                            .body(axum::body::Body::from(bz2_bytes))
                            .unwrap_or_else(|_| {
                                Response::builder()
                                    .status(500)
                                    .body(axum::body::Body::from("compress error"))
                                    .unwrap()
                            })
                            .into_response();
                    }

                    // Image proxy: forward to the icon host with wildcard CORS
                    // (the dev MinIO on ddns.minemc.top sends no CORS headers,
                    // which breaks the frontend sprite renderer).
                    // SSRF 防护：`u` 只能是白名单内的上游 host（图标/资源站 +
                    // CDN_UPSTREAM 配置的 host），其余一律 403，防止抓取内网
                    // 地址（169.254.169.254 等）或任意外部站点。
                    if let Some(query) = req.uri().query()
                        && let Some(u) = query.split('&').find_map(|kv| kv.strip_prefix("u="))
                    {
                        let decoded = urlencoding::decode(u).unwrap_or_default().into_owned();
                        let host = url_host(&decoded);
                        let upstream_host = url_host(&upstream);
                        let allowed: [&str; 4] = IMG_PROXY_ALLOWED_HOSTS;
                        let host_allowed = host.as_deref().is_some_and(|h| {
                            allowed.contains(&h) || upstream_host.as_deref() == Some(h)
                        });
                        if !host_allowed {
                            return Response::builder()
                                .status(403)
                                .header("Access-Control-Allow-Origin", "*")
                                .body(axum::body::Body::from("host not allowed"))
                                .unwrap()
                                .into_response();
                        }
                        match img_client.get(&decoded).send().await {
                            Ok(resp) => {
                                // 流式透传（round-7 R-3）：不再把整包读进内存，
                                // 由 body stream 的 TCP 反压限制占用；15s 整体
                                // 超时仍由 img_client 施加。
                                return Response::builder()
                                    .status(200)
                                    .header("Content-Type", "image/png")
                                    .header("Access-Control-Allow-Origin", "*")
                                    .header("Cache-Control", "no-store")
                                    .body(axum::body::Body::from_stream(resp.bytes_stream()))
                                    .unwrap()
                                    .into_response();
                            },
                            Err(_) => {
                                return Response::builder()
                                    .status(502)
                                    .header("Access-Control-Allow-Origin", "*")
                                    .body(axum::body::Body::from("img proxy error"))
                                    .unwrap()
                                    .into_response();
                            },
                        }
                    }
                    // All other CDN paths: proxy to the configured upstream
                    let url = format!("{upstream}{path}");

                    match client.get(&url).send().await {
                        Ok(mut resp) => {
                            let status = resp.status();
                            let headers = resp.headers().clone();

                            // SPA 兜底嗅探只看首个数据块（round-7 R-3：整包
                            // 缓冲会让内存随上游对象体积无界增长；流式透传下
                            // 由 TCP 反压限流，嗅探语义不变）。
                            let first = match resp.chunk().await {
                                Ok(Some(chunk)) => chunk,
                                Ok(None) | Err(_) => bytes::Bytes::new(),
                            };
                            if first.starts_with(b"<!DOCTYPE") || first.starts_with(b"<html") {
                                return Response::builder()
                                    .status(404)
                                    .header("Access-Control-Allow-Origin", "*")
                                    .body(axum::body::Body::from("not found"))
                                    .unwrap()
                                    .into_response();
                            }

                            let mut builder = Response::builder().status(status);
                            for (k, v) in headers.iter() {
                                if k != "transfer-encoding" && k != "content-length" {
                                    builder = builder.header(k, v);
                                }
                            }
                            builder = builder.header("Access-Control-Allow-Origin", "*");
                            // 上游响应无缓存头：浏览器可能启发式缓存到之前
                            // 网络抖动期的坏响应（502/空 body），禁止缓存。
                            builder = builder.header("Cache-Control", "no-store");
                            let body = axum::body::Body::from_stream(
                                futures_util::stream::once(async move {
                                    Ok::<bytes::Bytes, reqwest::Error>(first)
                                })
                                .chain(resp.bytes_stream()),
                            );
                            builder
                                .body(body)
                                .unwrap_or_else(|_| {
                                    Response::builder()
                                        .status(500)
                                        .body(axum::body::Body::from("proxy error"))
                                        .unwrap()
                                })
                                .into_response()
                        },
                        // 错误体不回显 {e}：reqwest 的 Display 会带出内部上游
                        // URL（round-7 R-04），对未认证调用方只给固定文案。
                        Err(_) => Response::builder()
                            .status(502)
                            .header("Access-Control-Allow-Origin", "*")
                            .header("Cache-Control", "no-store")
                            .body(axum::body::Body::from("CDN proxy error"))
                            .unwrap()
                            .into_response(),
                    }
                }
            },
        )
        .with_state(client)
}

/// Compress data with bz2 (pure Rust, no C dependency).
fn bz2_bump(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut writer = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    writer.write_all(data).ok();
    writer.finish().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{IMG_PROXY_ALLOWED_HOSTS, url_host};

    /// 白名单 host 解析必须与 reqwest 的 WHATWG 解析一致：反斜杠 userinfo
    /// 绕过（`http://127.0.0.1\@allowed`）必须解析成内网 Host 而不是 allowed。
    #[test]
    fn url_host_uses_whatwg_parsing_and_rejects_ambiguous_forms() {
        assert_eq!(
            url_host("https://v3.yuanshen.site/path.png").as_deref(),
            Some("v3.yuanshen.site")
        );
        assert_eq!(
            url_host("HTTPS://V3.YUANSHEN.SITE/a").as_deref(),
            Some("v3.yuanshen.site")
        );
        // userinfo / 反斜杠 userinfo：不得把 @ 后面的白名单 host 当 Host。
        assert_eq!(url_host("https://v3.yuanshen.site@127.0.0.1/x"), None);
        assert_eq!(
            url_host("http://127.0.0.1:80\\@v3.yuanshen.site/"),
            Some("127.0.0.1".to_string())
        );
        assert_eq!(url_host("http://127.0.0.1%5c@v3.yuanshen.site/"), None);
        // 非 HTTP(S) scheme / 畸形 URL 一律拒绝。
        for bad in [
            "file:///etc/passwd",
            "ftp://v3.yuanshen.site/x",
            "not a url",
            "//v3.yuanshen.site/x",
            "",
        ] {
            assert_eq!(url_host(bad), None, "{bad:?}");
        }
        // 解析结果再由 whitelist 过滤：127.0.0.1 不在白名单里。
        let parsed = url_host("http://127.0.0.1:80\\@v3.yuanshen.site/").unwrap();
        assert!(!IMG_PROXY_ALLOWED_HOSTS.contains(&parsed.as_str()));
    }

    /// 图片地址改写的触发 host 必须在 img-proxy 白名单内：functions 层把含
    /// 该 host 的地址改写为 `/cdn/img-proxy?u=`，这里不放行的话改写结果
    /// 一律 403。两处各自修改时由本用例报出漂移。
    #[test]
    fn image_proxy_trigger_host_is_whitelisted() {
        assert!(
            IMG_PROXY_ALLOWED_HOSTS.contains(&_functions::functions::api::IMAGE_PROXY_TRIGGER_HOST),
            "the rewrite trigger host must be reachable through the image proxy"
        );
    }
}
