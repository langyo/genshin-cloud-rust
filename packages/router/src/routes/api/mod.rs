pub mod app;
pub mod area;
pub mod cache;
pub mod history;
pub mod icon;
pub mod icon_doc;
pub mod icon_type;
pub mod item;
pub mod item_common;
pub mod item_doc;
pub mod item_type;
pub mod marker;
pub mod marker_doc;
pub mod marker_link;
pub mod marker_link_doc;
pub mod notice;
pub mod res;
// 已弃用（对齐决策，见 docs/zh-Hans/guides/sync-with-java-roadmap.md）：
// Java 的 /api/route（RouteController）与 /api/punctuate、/api/punctuate_audit
// 三域不在本后端提供；route 模块与路由挂载因此保持注释状态。
// pub mod route;
pub mod score;
pub mod tag;
pub mod tag_doc;
pub mod tag_type;

use anyhow::Result;

use std::net::SocketAddr;

use axum::response::IntoResponse as _;
use axum::{
    Router,
    extract::{ConnectInfo, Request},
    middleware::{Next, from_extractor, from_fn},
    response::Response,
};

use crate::middlewares::ExtractIP;
use _functions::functions::system::rate_limit::enforce_local_ip_rate_limit;
use _utils::errors::DomainError;

/// 档案类（`*_doc`）端点的默认每 IP 读速率上限（次/分钟，round-8 P2-05
/// 余项）。这些端点只挂任意有效令牌即可读，冷未命中要按可见 flag 组全量扫描
/// 并序列化压缩；single-flight 已把同一 key 的并发冷未命中合并成一次计算，
/// 这里再按 IP 给整个读路径封顶，让「循环打不同 key / 等 TTL 过期再打」也无法
/// 持续触发计算。默认值远高于前端的真实节奏（一次同步 = 各域一次 md5 清单 +
/// 若干变更页），只截得住脚本化的紧循环。
const DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE: u32 = 600;

/// 读取 `ARCHIVE_READ_RATE_LIMIT_PER_MINUTE`（`0` / 非法值回退默认并告警）。
fn doc_read_rate_limit() -> u32 {
    let raw = std::env::var("ARCHIVE_READ_RATE_LIMIT_PER_MINUTE").ok();
    match raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => {
                log::warn!(
                    "ARCHIVE_READ_RATE_LIMIT_PER_MINUTE={text:?} is not a positive integer, falling back to {DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE}"
                );
                DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE
            },
            Ok(limit) => limit,
        },
    }
}

/// 把一个子路由包上缓存清除限流层（`route_layer` 只作用于已匹配的路由）。
fn cache_clear_limited(router: Router<crate::routes::SharedDb>) -> Router<crate::routes::SharedDb> {
    router.route_layer(from_fn(cache_clear_limit_layer))
}

/// 把一个 `*_doc` 子路由包上读限流层（`route_layer` 只作用于已匹配的路由）。
fn doc_read_limited(router: Router<crate::routes::SharedDb>) -> Router<crate::routes::SharedDb> {
    router.route_layer(from_fn(doc_read_limit_layer))
}

/// 按客户端 IP 的进程内固定窗口限流（不走 Redis，理由见
/// `enforce_local_ip_rate_limit`），超限按业务错误的 R 包装应答（HTTP 200 +
/// `errorStatus 500`，与函数层限流器同一形态）。oneshot 等没有 `ConnectInfo`
/// 的调用方不计数（请求 extensions 里没有就跳过）；代理头受
/// `TRUST_PROXY_HEADERS` 管控。`ConnectInfo` 不实现 Optional 提取器，故直接读
/// extensions。
async fn ip_rate_limit_layer(
    bucket: &'static str,
    limit: u32,
    proxy_ip: Option<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let native_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0);
    let client = proxy_ip.or(native_ip);
    if let Some(ip) = client
        && enforce_local_ip_rate_limit(bucket, ip.ip(), limit, 60).is_err()
    {
        tracing::warn!("{bucket} rate-limited (ip={})", ip.ip());
        return crate::routes::internal_error(DomainError::Business(
            "Too many requests; please try again later".into(),
        ))
        .into_response();
    }
    next.run(req).await
}

/// `*_doc` 读路径的限流层。
async fn doc_read_limit_layer(
    ExtractIP(proxy_ip): ExtractIP,
    req: Request,
    next: Next,
) -> Response {
    ip_rate_limit_layer("doc_read", doc_read_rate_limit(), proxy_ip, req, next).await
}

/// `/api/cache/*` 的默认每 IP 上限（次/分钟）。缓存清除会让 16 个结果键全部
/// 打冷并触发全表重算，是「单点凭据失效放大成整库扫描」的杠杆；正常运维节奏
/// 是「发版后点一下」，30 次/分钟足够，脚本化紧循环会被截住。
const DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE: u32 = 30;

/// 读取 `CACHE_CLEAR_RATE_LIMIT_PER_MINUTE`（`0` / 非法值回退默认并告警）。
fn cache_clear_rate_limit() -> u32 {
    let raw = std::env::var("CACHE_CLEAR_RATE_LIMIT_PER_MINUTE").ok();
    match raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => {
                log::warn!(
                    "CACHE_CLEAR_RATE_LIMIT_PER_MINUTE={text:?} is not a positive integer, falling back to {DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE}"
                );
                DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE
            },
            Ok(limit) => limit,
        },
    }
}

/// `/api/cache/*`（以及 `/api/app/trigger/update`）的限流层。
async fn cache_clear_limit_layer(
    ExtractIP(proxy_ip): ExtractIP,
    req: Request,
    next: Next,
) -> Response {
    ip_rate_limit_layer("cache_clear", cache_clear_rate_limit(), proxy_ip, req, next).await
}

/// 写域（内容编辑）的默认每 IP 上限（次/分钟）。
///
/// round-9 P2（C1-P2-02 的速率半）：这些端点的每次成功写都会把整份快照写进
/// `history` 并失效档案缓存，而请求体上限是 16 MiB——一个已登录的打点员
/// 用紧循环即可把 history 表撑到数十 GB。600 次/分钟远高于人工编辑节奏
///（实测高峰约每分钟数十次），只截得住脚本化循环。
const DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE: u32 = 600;

/// 读取 `WRITE_RATE_LIMIT_PER_MINUTE`（`0` / 非法值回退默认并告警）。
fn write_rate_limit() -> u32 {
    let raw = std::env::var("WRITE_RATE_LIMIT_PER_MINUTE").ok();
    match raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => {
                log::warn!(
                    "WRITE_RATE_LIMIT_PER_MINUTE={text:?} is not a positive integer, falling back to {DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE}"
                );
                DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE
            },
            Ok(limit) => limit,
        },
    }
}

/// 写域限流层。
///
/// 只对写方法（POST / PUT / PATCH / DELETE）计数（round-10 复检 N-05）：写域
/// 子路由里同时挂着读接口（`/marker/get/page`、`/item/get/list`、`/area/get/list`
/// 等，都是 POST 形态的读），把整棵子树都算进 `write` 桶会让正常浏览消耗编辑
/// 额度。限流的目的只是挡住脚本化写循环，读路径另有 `doc_read` 桶与自身的
/// 分页上限。
async fn write_limit_layer(ExtractIP(proxy_ip): ExtractIP, req: Request, next: Next) -> Response {
    let is_write = matches!(
        *req.method(),
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    );
    // 读态请求（含 GET 形态的分页读）直通：它们不写 history、不失效缓存。
    // 注意 POST 形态的读接口无法与写区分，故仍计入——这是有意的保守选择：
    // 假阴性的代价是「读也吃额度」，假阳性（漏掉真实写）才是要避免的。
    if is_write {
        return ip_rate_limit_layer("write", write_rate_limit(), proxy_ip, req, next).await;
    }
    next.run(req).await
}

/// 把一个写域子路由包上写限流层（`route_layer` 只作用于已匹配的路由）。
fn write_limited(router: Router<crate::routes::SharedDb>) -> Router<crate::routes::SharedDb> {
    router.route_layer(from_fn(write_limit_layer))
}

/// 以 `Router<SharedDb>` 返回（泛型贯穿说明见 [`crate::routes::router`]）：
/// 本层与各域子路由均不做 `with_state`，连接值由组合根统一注入。
pub async fn router() -> Result<Router<crate::routes::SharedDb>> {
    let ret = Router::new()
        .nest("/app", cache_clear_limited(app::router().await?))
        .nest("/area", write_limited(area::router().await?))
        .nest("/cache", cache_clear_limited(cache::router().await?))
        .nest("/history", history::router().await?)
        .nest("/icon", write_limited(icon::router().await?))
        .nest("/icon_doc", doc_read_limited(icon_doc::router().await?))
        .nest("/icon_type", write_limited(icon_type::router().await?))
        .nest("/item", write_limited(item::router().await?))
        .nest("/item_common", write_limited(item_common::router().await?))
        .nest("/item_doc", doc_read_limited(item_doc::router().await?))
        .nest("/item_type", write_limited(item_type::router().await?))
        .nest("/marker", write_limited(marker::router().await?))
        .nest("/marker_doc", doc_read_limited(marker_doc::router().await?))
        .nest("/marker_link", write_limited(marker_link::router().await?))
        .nest(
            "/marker_link_doc",
            doc_read_limited(marker_link_doc::router().await?),
        )
        .nest("/notice", write_limited(notice::router().await?))
        .nest("/res", res::router().await?)
        // .nest("/route", route::router().await?)
        .nest("/score", score::router().await?)
        .nest("/tag", write_limited(tag::router().await?))
        .nest("/tag_doc", doc_read_limited(tag_doc::router().await?))
        .nest("/tag_type", write_limited(tag_type::router().await?))
        .layer(from_extractor::<crate::middlewares::ExtractAuthInfo>());

    Ok(ret)
}
