# API Reference

This is an overview of the HTTP surface the router exposes, grouped by
purpose. Every domain below is a direct Rust port of the corresponding Java
controller in `genshin-map-cloud`; the request/response shapes match so
the existing front-end works against either backend. For exact route paths
and payload fields, read the relevant module under
`packages/router/src/routes/`.

All `/api/*` routes run behind the `ExtractAuthInfo` middleware, which parses
the `Authorization: Bearer <jwt>` header into an `AuthInfo` threaded through
every business function. The `/system/*` routes additionally require an
authenticated session (except the public invitation and QQ-registration
endpoints), with the administrative verbs gated one level further by
`ExtractAdmin`. The default body limit is 16 MiB. Server-pushed events
(announcements, cache purges) are broadcast over the `/ws/{userId}`
WebSocket endpoint.

## Map content — the map data the front-end renders

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Area | `/api/area` | Region tree (continents → countries → sub-areas). CRUD plus parent/child traversal. |
| Icon | `/api/icon` | Marker icon assets and their metadata; uploaded images live in MinIO. |
| Icon type | `/api/icon_type` | Classification taxonomy for icons (groups, categories). |
| Item | `/api/item` | In-game items attachable to markers; includes copy and join operations. |
| Item type | `/api/item_type` | Classification taxonomy for items. |
| Item common | `/api/item_common` | Shared/cross-region item definitions reused across areas. |
| Marker | `/api/marker` | The core entity — a single point of interest on the map. |
| Marker link | `/api/marker_link` | Linkages between markers (e.g. "this cave entrance connects to that exit"). |
| Tag | `/api/tag` | Free-form labels applied to markers for grouping. |
| Tag type | `/api/tag_type` | Classification taxonomy for tags. |

## Compressed archive exports — BinaryMD5 bundles

The `*_doc` domains serve GZIP-compressed archives the client downloads to
bootstrap offline. The archives are GZIP-compressed JSON blobs keyed by the
MD5 of the compressed bytes, generated from PostgreSQL on a cache miss and
then held in an in-process moka cache with a Redis second level shared
across replicas.

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Icon doc | `/api/icon_doc` | Single-blob GZIP-compressed icon-archive download (`all_bin`). |
| Item doc | `/api/item_doc` | Paginated GZIP-compressed item-archive download (`list_page_bin`). |
| Marker doc | `/api/marker_doc` | Paginated GZIP-compressed marker-archive download, the protobuf diff snapshot, and the full `list_markers` export (protobuf+gzip). |
| Marker link doc | `/api/marker_link_doc` | Single-blob marker-link archives: flat list and adjacency graph (`all_list_bin` / `all_graph_bin`). |
| Tag doc | `/api/tag_doc` | Single-blob GZIP-compressed tag-archive download (`all_bin`). |

## Cache invalidation — admin refresh endpoints

The `cache` domain exposes admin-only `DELETE` endpoints (mirroring the Java
`CacheService.clean*` surface) that flush server-side caches so clients
refetch fresh data on their next poll. Each sub-route mirrors a content
domain; today the item / marker / marker-link handlers flush the BinaryMD5
caches (and broadcast a WebSocket purge event), while the remaining
sub-routes are no-ops pending their cache layers. `POST /app/trigger/update`
flushes every BinaryMD5 cache in one shot.

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Cache | `/api/cache/{area,common_item,icon_tag,item,marker,marker_link,notice}` | Admin cache-refresh (DELETE) endpoints per content type. |

## Community workflow — scoring

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Score | `/api/score` | Per-user contribution scoring (score_stat aggregate). |
| Notice | `/api/notice` | In-app announcements and broadcast messages. |
| History | `/api/history` | Audit history of edits to content entities. |
| Resources | `/api/res` | Resource upload (MinIO, object key = client filePath) and the dedup-existence probe `get`. |

## System — accounts, devices, invitations, OAuth

Mounted under `/system/*`, these are the administration and account surface.

| Domain | Prefix | Purpose |
| --- | --- | --- |
| User | `/system/user` | Registration (incl. QQ), info, update, password change, kick-out, list. |
| Role | `/system/role` | Role listing for RBAC checks. |
| Device | `/system/device` | Trusted-device management. |
| Invitation | `/system/invitation` | Invitation-code generation, consumption, listing. |
| Archive | `/system/archive` | Per-user save-slot archives (get/put/save/rename/restore/delete). |
| Action log | `/system/action_log` | Audit log of administrative actions. |
| OAuth | `/oauth/token` | OAuth2 token issuance (JWT + JWKS, RS256 or HS256; grants: password, QQ, refresh_token, client_credentials). |

## Observability

Root-mounted, unauthenticated endpoints for probes and Prometheus scrapers:

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Liveness/readiness probe: `SELECT 1` against Postgres and `PING` against Redis when configured. Unreachable DB → 503 `{"status":"unavailable","db":false,...}`; unreachable Redis → 200 `{"status":"degraded",...}`; unconfigured Redis is reported as `"redis":null` (not participating). |
| `GET /metrics` | Prometheus text (`text/plain; version=0.0.4`): request counter `http_requests_total{method,status}` and latency histogram `http_request_duration_seconds{method}`. |

HTTP access logs are emitted at info level with method, path, status and duration (target `genshin_cloud::access`).

## HTTP framework conventions

The behaviour below is independent of any business domain: the route stack
applies it to every route (`packages/router/src/framework.rs` and
`packages/router/src/routes/mod.rs`), mirroring the wire behaviour the Java
side gets from its Spring Boot 2.3.12 + Spring Security 5.3.9 defaults.

### Response headers

Every response (any status, including 404 / 405 / timeouts) carries the
Spring Security default set:

| Header | Value |
| --- | --- |
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `X-XSS-Protection` | `1; mode=block` |
| `Referrer-Policy` | `no-referrer` |
| `Cache-Control` | `no-cache, no-store, max-age=0, must-revalidate` |
| `Pragma` | `no-cache` |
| `Expires` | `0` |

The three no-cache headers are decided as a group: once an endpoint declares
any of `Cache-Control` / `Pragma` / `Expires` itself, none of them is added.
`/oauth/token` therefore keeps its own `Cache-Control: no-store` +
`Pragma: no-cache` without an `Expires`, exactly like Java.

`Vary` is only sent when the request carries an `Origin` header (value
`origin`, CORS preflights included); same-origin GETs and API clients get no
`Vary`, like Java.

### Unmatched routes

An unregistered path answers **404** (earlier versions answered 501) with a
Spring Boot `BasicErrorController`-shaped JSON body:

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","status":404,"error":"Not Found","message":"","path":"/api/__parity_not_exists__"}
```

The Java domains this repository deliberately does not provide
(`/api/route/**`, `/api/punctuate/**`, `/api/punctuate_audit/**`,
`/v3/api-docs`) answer with the same 404.

### Framework-level request rejections

When the framework rejects a request before a handler runs (JSON that does
not deserialize, broken JSON, a missing JSON content-type, a known path with
the wrong method), the body is the same Spring error body:

| Case | Status | `error` |
| --- | --- | --- |
| Valid JSON with a wrong field type / missing field | 400 | `Bad Request` |
| Broken JSON, unparsable path / query parameters | 400 | `Bad Request` |
| Missing `Content-Type: application/json` | 415 | `Unsupported Media Type` |
| Known path, wrong method | 405 (`Allow` header kept) | `Method Not Allowed` |

`message` is always empty (Spring Boot has hidden exception messages by
default since 2.3); the original axum rejection text only goes to the server
log (WARN, target `genshin_cloud::framework`).

Business errors do not take this path: the `RouteError` R wrapper and the
OAuth error bodies are JSON already and are returned as is, and 401 / 403
authentication failures and 408 timeouts are left untouched. The `/cdn`
proxy is mounted outside the rewrite — its bodies belong to the upstream
and pass through unchanged.

## Request bodies and business validation

The area, marker, marker-link, device, invitation and score domains parse
their JSON bodies with the Java (Jackson 2.12) request semantics, so every
body the Java backend accepts is accepted here too:

- a missing field and an explicit `null` are equivalent; unknown fields are
  ignored;
- numeric strings are coerced (`"5"` → 5, empty string / `"null"` → null,
  floats are truncated);
- only shapes Jackson also rejects (non-numeric strings, booleans, objects or
  arrays for scalars, out-of-range integers, a span other than `DAY`) fail
  deserialization, and the request is rejected like Spring does.

Java's business validations run in the business layer and answer HTTP 200 +
`{error:true, errorStatus:500, message}` with the Java text:
`父节点不能为空`, `指定的父节点无效`, `地区名称不能为空`, `地区代码不能为空`,
`地区不存在` (area); `无效的关联节点ID` (missing, null or non-positive
endpoints), `不能将点位关联到自身`, `关联数据不可为空` (marker link);
`该点位已更新，请重新提交` (marker update without an id, or a stale
version); `用户ID不能为空` (device list); `邀请码不能为空`, `用户名不能为空`,
`错误的邀请码，请重试` (invitation); `无效的时间范围`, `无效的时间颗粒度`
(score).

Behaviour notes per endpoint:

- `POST /api/area/get/list`: `isTraverse=true` walks the descendants of
  `parentId` (default `-1`) with the caller's visibility filter applied at
  every level; `isTraverse=false` returns the direct children of `parentId`
  (default `-1`). Both are sorted by `sortIndex` descending, and carry a
  `users` map (creator + updater). A missing `isTraverse` keeps the legacy
  answer (all visible areas) instead of the Java 500.
- `POST /api/area/get/{id}` carries the same `users` map.
- `POST /api/area/update`: fields the body omits keep their stored value
  (Java `BeanUtils.copyNotNull`); `version` is optional.
- `PUT /api/marker/single`: `markerCreatorId` is always the caller (Java fix
  of 2026-08-13). `POST /api/marker/single`: an omitted `markerTitle` /
  `position` / `hiddenFlag` keeps the stored value; an omitted or `null`
  `itemList` leaves the item links untouched, while an explicit list
  (including `[]`) replaces them.
- `POST /api/marker/get/id`, `/get/list_byinfo`, `/get/list_byid` and
  `DELETE /api/marker_link/delete`: id lists accept numeric strings and skip
  null elements.
- `POST /system/device/list`: `userId` is required; `deviceId` / `ipv4` are
  fuzzy (`LIKE`) filters. `POST /system/device/update`: a missing or unknown
  `id` answers `data:false`; `status` is optional.
- `POST /system/invitation/info`: `code` and `username` are both required; an
  unknown code answers `错误的邀请码，请重试`, a code that belongs to another
  username answers `data:null`. `POST /system/invitation/update` defaults
  `roleId` to VISITOR, `remark` to `""` and `accessPolicy` to `[]`;
  `DELETE /system/invitation/{id}` is idempotent (`data:true`).
- `POST /api/score/data` and `POST /api/score/generate`: the requested range
  is aligned to +08:00 calendar days (start of the first day through
  23:59:59 of the last one, Java `calculateSpan`).

## Notes on parity

This router is the Rust port of the Java controllers, not a clean-room
redesign. When a route exists on the Java side but not yet here, it is
tracked in the [Java Sync Roadmap](./sync-with-java-roadmap.md). New routes
must follow the five-layer pattern documented in the
[Domain Sync Template](./domain-sync-template.md) so the entity, DTO, business
logic, route, and smoke-test layers all land together.
