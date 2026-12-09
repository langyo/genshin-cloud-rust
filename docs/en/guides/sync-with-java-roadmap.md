# Java Sync Roadmap

This roadmap tracks the port of features from the Java reference backend
([`genshin-map-cloud`](https://github.com/kongying-tavern/genshin-map-cloud))
into this Rust rewrite. The Rust and Java sides share the same PostgreSQL
schema (`genshin_map`), verified by the table-name parity tests in
`tests/rust/tests/`, so the two backends can run against the same database
during the migration.

## Java-side scope

The Java backend is roughly **~30 controllers** and **~20 entities** across
two domains, plus three pieces of non-trivial infrastructure:

- **Map content**: area, icon, `icon_type`, item, `item_type`, marker,

`marker_link`, tag, `tag_type`, route, notice, history, score.

- **Binary archive export** (`*_doc` endpoints): large datasets are serialized,

GZIP-compressed, and keyed by BinaryMD5 so the client can incrementally sync.
Java caches them in Caffeine; the Rust port uses a two-tier cache (in-process
`moka` plus a Redis second level).

- **Crowd-sourced punctuate workflow**: user marker submissions → staging

table → audit → promotion to live markers (three-state approval).

- **System**: user, role, device (login-anomaly detection), invitation,

`action_log`, archive.

- **Auth**: OAuth2 password-grant JWT with a JWKS endpoint, RSA keypair,

device/IP anomaly detection on token issuance.

## Porting priority

The order below front-loads the entities that unblock the most downstream
work. Each step lists the key entity/feature, an estimated complexity, and the
current status.

| # | Area | Key entity / feature | Complexity | Status |
| --- | --- | --- | --- | --- |
| 1 | **area + marker** (reference samples) | `Area`, `Marker`, `hiddenFlag`, `specialFlag`. Establishes the `SafeEntityTrait` pattern and the five-layer domain template every later port copies. | Medium | **Done** — used as the porting template |
| 2 | **icon / item / tag families** | `Icon`, `IconType`, `IconTypeLink`, `Item`, `ItemType`, `ItemTypeLink`, plus the `Tag` / `TagType` taxonomy. Includes the `selectPageItemByCondition` `specialFlag` filter and copy/join/move_type. | Low–Medium | **Done** (covered by the `api_db` integration tests) |
| 3 | **notice / history (route excluded)** | `Notice` (validity-sort rule), `History`. The Java `Route` domain is deliberately not ported: the `route` entity stays in `models/common/` for schema parity, but the `/api/route` endpoints are not provided. | Low–Medium | **Done** |
| 4 | **punctuate workflow + scoring** | `MarkerPunctuate` staging → `Marker` promotion (three-state audit, role-gated and transactional) and `ScoreStat` aggregation (field-weighted). | High | **Punctuate workflow deprecated** (the staging table stays for schema parity); **scoring done** |
| 5 | **system (user / role / device / invitation)** | `SysUser`, `SysUserArchive`, `SysUserDevice` (login-anomaly detection), `SysUserInvitation`, `SysActionLog`, role listing, archive rename/delete_slot. | Medium | **Done** — device registration + access-policy checks are wired |
| 6 | **BinaryMD5 archive export** | The GZIP-compressed, BinaryMD5-keyed producer for `item_doc` / `marker_doc` / `marker_link_doc` / `icon_doc` / `tag_doc`, with an in-process moka cache (3600s TTL) plus a Redis second level, and admin refresh endpoints. | High | **Done** |
| 7 | **OAuth2 / JWKS** | `/oauth/token` (password / QQ / refresh_token / client_credentials), `/.well-known/jwks.json`, access-policy checks, scope mapping. | High | **Done** — RS256 signing with RSA JWKS; **JWK rotation** via `JWT_RSA_VERIFY_KEYS` (historical public keys stay verifiable + published; see the rotation steps below). In HS256 mode the JWKS endpoint returns an empty key set (the HMAC secret is never disclosed) |

## Current state

- All seven batches are landed end-to-end (entity → DTO → business → route →
  test). Real-DB business assertions live across `api_db_test.rs`,
  `write_validation_test.rs`, `write_integrity_db_test.rs`,
  `redis_cache_db_test.rs`, `user_db_test.rs`, `oauth_client_db_test.rs`, and
  `system_contract_db_test.rs`
  (run in the CI `DB integration` job with `GCS_TEST_DB=1 GCS_TEST_REDIS=1`,
  failing closed on Postgres or Redis connection errors), plus `res_db_test.rs`
  (local compose stack with MinIO): area CRUD and transactional cascade delete,
  write-path partial updates / validation / optimistic locking, `item_doc` /
  `marker_doc` / `icon_doc` / `marker_link` graph / `score`, `item_common`
  delete, OAuth client / policy / device / QQ login, JWKS, and cache stability
  and refresh. (The punctuate audit is deprecated — its routes and models were
  removed; the `marker_punctuate` staging table remains part of the schema.)

- The `SafeEntityTrait` + `impl_safe_operation!` macros are stable; new

domains reuse the template.

## Known gaps (remaining differences vs Java)

- In HS256 mode JWKS serves an empty key set (the HMAC secret is never

published); JWK rotation is RS256-only (see batch 7, covered by
`tests/rust/tests/jwks_rotation_test.rs`).

- **Deliberately not ported** (the parity suite lists them as differences
  because the Java side answers): the `/api/route` endpoints (the entity stays
  for schema parity), `/api/punctuate` and `/api/punctuate_audit` (the
  workflow is deprecated; the staging table remains) and `/v3/api-docs`.

- **Java answers HTTP 500 on endpoints the suite exercises** (measured
  2026-12-02 against the running Java stack, Spring Boot default error body
  `{error,message,path,status,timestamp}`): `POST /api/area/get/list` with an
  empty body or null fields, `POST /api/marker/get/page` (mapper SQL missing an
  `and`), `POST /api/item/get/list_byid` with `[]`,
  `POST /system/invitation/list`, `POST /system/action_log/list`,
  `GET /api/res/get`, `GET /api/jwk/...` and `/api/marker/get/list_byid` with a
  negative id. These are Java defects; this repository answers the documented
  success / business-error shapes instead. The cases therefore stay listed as
  differences with a failing Java baseline, not as Rust regressions.

- Database schema drift against the production database still needs data

validation (`marker_linkage` nullable columns, `sys_user_archive`
structure binding, …).

- Docs are maintained in en / zh-Hans / zh-Hant only, kept in sync.

## 2026-10 parity wave (frozen Java + latest map_register_v3)

Endpoint-by-endpoint re-audit against Java `dev-single` (frozen 2026-09)
and `map_register_v3` `origin/dev` (2026-09-23, alova + static protobuf
decoders) closed these gaps:

- **`GET /api/marker_doc/list_markers`** — full-marker export (GZIP'd

`MarkerVoList` protobuf with a creator/updater users map that includes
soft-deleted users, per Java `selectUserWithDelete`). Consumed by the
4.19+ frontend via its static protobuf decoder.

- **`GET /api/res/get`** — real implementation of the dedup-upload probe

(`?filePath=` → MinIO stat → `{filePath, fileUrl}` or the empty-string VO).

- **`PUT /api/res/upload/image`** — the object key is now the client

`filePath` (Java contract: same path reused, duplicates rejected with
the Java error text), plus path-safety validation.

- **`DELETE /api/cache/icon`** — Java `CacheController` contract

(`List<Long>` body, empty list = purge all); the legacy `iconTag` /
`icon_tag` routes remain.

- **Icon VO realignment** — `name` → `tag` plus the full Java field set

(`creatorId/typeIdList/urlVariants/description/…`); search accepts
`tag` (with a `name` alias).

- **`POST /api/marker/get/list_byid`** accepts both body shapes (bare ID

array and the `{"markerIdList":[…]}` object).

- **Envelope fixes** — `users` maps now carry the full

`SysUserSmallVo` fields; item/icon lists attach `users`; every
paginated list emits `PageListVo.size`.

- **`POST|GET /oauth/token`** — GET method and

`application/x-www-form-urlencoded` bodies accepted (Java Spring
OAuth2 full compatibility); multipart login and query refresh unchanged.

- **`/system/invitation/info`** returns the `{code, username}` small VO

instead of leaking the raw entity.

- **`HistoryOperationType`** gains `IconTag = 5`; marker-create request

fields relaxed to serde defaults (Java null tolerance).

## 2026-10 second wave (leftover items landed)

- **History write path**: marker update/delete/tweak and item update/delete

now record history rows (pre-change camelCase DTO JSON with md5); the
Rust side previously never wrote history, leaving both the history list
and score generation without a data source.

- **Score generation aligned with the Java algorithm**: consecutive

history-pair diffs (fields per changed field, chars via Levenshtein
distance over `markerTitle`/content), synthesized boundary records
(created markers start from their first linked item; the final value is
the first post-span history or the marker's current state), credited to
the before-record's creator × Asia/Shanghai day bucket.

- **Image URL rewriting unified**: `ICON_PROXY_BASE` now also applies to

icon responses and res `fileUrl` (ddns.minemc.top has no CORS headers).

- **`item_type` update request** hiddenFlag relaxed to a serde default.
- **WS contract update**: the latest frontend confirmed the socket.io

migration (see the 2026-10-22 update in ws-frontend-contract); the
pre-migration local tree's `?token=` patch lives on the frontend repo's
`fix/ws-token-query` branch.

- **WS migration decision landed**: the backend serves a Socket.IO-compatible
  channel via `socketioxide`; see the ws-frontend-contract
  2026-10-23 decision for the auth rules.

- **WS context path aligned**: the Socket.IO channel now defaults to Java's
  context path `/ws` (`WS_SOCKETIO_PATH`; `/socket.io` before 2026-11-29) and
  shares `/ws` with the raw endpoint `GET /ws/{userId}` through per-request
  dispatch. Auth is not relaxed — Java's anonymous connections remain a
  deliberate deviation. See the 2026-11-29 section of ws-frontend-contract.

## 2026-11 write-path validation wave (frontend parity report)

A front-end parity report (2026-11-13, 130 scenarios against the deployed
Rust build) showed the write/business paths rejecting or mis-answering
requests the Java backend accepts. The gaps were closed against the frozen
Java `dev-single` reference (Jackson 2.12 request semantics):

- **Request bodies follow Jackson semantics** in the area, marker,
  `marker_link`, device, invitation and score domains: a missing field and
  an explicit `null` are equivalent, unknown fields are ignored, numeric
  strings are coerced (`"5"` → 5, empty string / `"null"` → null, floats
  are truncated). Only shapes Jackson also rejects still fail
  deserialization. The helpers live in `_utils::models::marker::jackson`.

- **Java business validations ported with their exact messages**
  (`DomainError::Business`, i.e. HTTP 200 + envelope): area `父节点不能为空`
  / `指定的父节点无效` / `地区名称不能为空` / `地区代码不能为空` /
  `地区不存在`; marker link `无效的关联节点ID` (missing, null or `<= 0`
  endpoints) / `不能将点位关联到自身` / `关联数据不可为空`; device
  `用户ID不能为空`; invitation `邀请码不能为空` / `用户名不能为空` /
  `错误的邀请码，请重试`; score `无效的时间范围` / `无效的时间颗粒度`.

- **`POST /api/area/get/list`** follows Java `listArea`: `isTraverse=true`
  walks the descendants of `parentId` (default `-1`) level by level with the
  caller's visibility filter applied at every level, `isTraverse=false`
  returns the direct children of `parentId` (default `-1`); both are sorted
  by `sortIndex` descending (stable). Orphaned areas (ghost parent) and the
  subtree of an invisible area are therefore no longer listed. A missing
  `isTraverse` keeps the legacy behaviour (all visible areas) instead of the
  Java NPE 500.

- **`users` map** on `POST /api/area/get/{id}` and `POST /api/area/get/list`
  (creator + updater ids, Java `UserAppenderService`).

- **`POST /api/area/update`** keeps the stored value of every field the body
  omits (Java `BeanUtils.copyNotNull`) instead of resetting it to the
  default; `version` is optional. Moving an area to another parent now
  recalculates the old parent's `isFinal` from the child count *before* the
  move (Java `recalculateAreaIsFinal(parentId, true)`), so an old parent
  whose only child moved away becomes a leaf again — it used to stay
  non-final forever.

- **`PUT /api/area/add`** copies the public items (`item_area_public`) into
  the new area (Java `createArea`); the copies are new item rows without
  type links, as in Java.

- **`PUT /api/marker/single`** stores `markerCreatorId = current user` (Java
  fix of 2026-08-13) instead of the request value; **`POST
  /api/marker/single`** keeps the stored ``markerTitle`` / `position` /
  `hiddenFlag` / `picture` / `pictureCreatorId` when the body omits them,
  leaves the item links untouched for
  an omitted or `null` `itemList` (Java `saveMarkers`; an explicit list,
  including `[]`, still replaces them), and a missing `id` answers
  `该点位已更新，请重新提交` instead of a 422. The history row, the marker
  row and the item links commit in one transaction (Java `@Transactional`),
  so an update rejected by the stale-version check leaves no history behind;
  the same holds for the tweak endpoint.

- **ID lists** (`areaIdList` / `itemIdList` / `typeIdList` / `markerIdList`,
  bare `list_byid` arrays, `marker_link/delete` ids) accept numeric strings
  and skip null elements.

- **`POST /system/device/list`** requires `userId`, `deviceId` / `ipv4` are
  fuzzy (`LIKE`) filters like Java; **`POST /system/device/update`** answers
  `data:false` for a missing or unknown id and treats `status` as optional.

- **`POST /system/invitation/info`** validates `code` then `username`, answers
  `data:null` when the code exists for another username; `/update` defaults
  `roleId` to VISITOR, `remark` to `""`, `accessPolicy` to `[]`;
  `DELETE /system/invitation/{id}` is idempotent (`data:true`).

- **`POST /api/score/data` and `/generate`** align the requested range to
  +08:00 calendar days (Java `calculateSpan`), so the first and last partial
  days are no longer dropped.

Deliberately not replicated (Java defects or crashes): Java NPE/500 on a
missing `isTraverse`, a missing marker `id`, a missing marker `itemList`, a
nonexistent area on update/delete; too-long area names answer 200 +
`请求失败` instead of a 500.

Deliberate deviation since 2026-12-02: `DELETE /api/icon/delete/{iconId}`
refuses to delete an icon that is still referenced. When the `icon_id` of
any live item / item type / area points at it, the call answers HTTP 200 +
`该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）` (non-zero kinds only,
in that fixed order) and writes nothing; the icon can be deleted once every
reference is soft-deleted. `icon_type_link` rows are the icon's own category
links and are soft-deleted with it; the legacy `tag` table is the icon's old
directory entry and does not count. Java's `deleteIcon` performs no
reference check (its cascade also deletes `icon_type_link` by the wrong
column), so items / item types / areas keep a dangling `iconId` and — the
icon document only containing live icons — the affected entries lose their
icon definition on the client. An earlier revision of this document listed
the guard as a deliberate deviation although it had never existed (verified
and corrected 2026-12-01, implemented after confirmation on 2026-12-02). It
is a deliberate difference on the parity scenario
`invariant.icon.dangling-ref` and the corresponding `cross-entity.test.ts`
case and needs a waiver on the frontend side.

~~Follow-up still open after this wave: area update ignores the client
`version`~~ — closed 2026-12-09: `POST /api/area/update` now enforces the
client `version` and answers `data:false` on a stale one (see the
2026-12-09 wave below).

### Further deliberate deviations confirmed by the 2026-12-02 full replay

A full replay of the parity suite the same day (151 cases producing 181
observation snapshots, 151/151 green on each backend) left the differences
below. They are **deliberate** Rust behaviour, not open defects, and need a
waiver on the frontend side (per the PLAN.md rule):

- **Access tokens live 15 days** (`EXPIRED_APPEND_DURATION`); Java's
  `JwtAccessToken` pins 30 minutes (`expires_in: 1800`). `expires_in` and the
  JWT `exp` therefore differ; the frontend must not depend on the 30-minute
  figure.
- **Refresh rotates and revokes the old access token**: with Redis reachable a
  refresh claims the old refresh key atomically (`GETDEL`), so the old refresh
  is dead and its paired old access token is revoked. Java keeps the old access
  token valid (on the parity scenario `auth.protected.valid-token`, Java 200 /
  Rust 401). The frontend has to replace the stored access token after a
  refresh.
- **No gateway session cookie**: Java's public entry is a Spring Cloud Gateway,
  which appends `Set-Cookie: KSP-Sign=…` / `KSP-Payload=uid=…&exp=…` to token
  responses (gateway login tickets used for session stickiness); Rust is the
  backend exposed directly with stateless JWTs and writes no such cookies (the
  `set-cookie` differences on the login / refresh / frontend-login cases). The
  frontend does not use these cookies.
- **`/.well-known/jwks.json` is reachable**: Java's api-core implements its own
  `JwkController` (direct on 13081 it answers 200) but the gateway on 13080 routes
  no such path, so the public entry answers 404; Rust serves the key set on the
  public entry. This is required for auditing and for life after the gateway.
- **`list_byid` accepts a bare array and an empty array**:
  `/api/marker/get/list_byid` in Java only binds a `MarkerSearchVo` object (a bare
  `[]` fails deserialisation → 400) and `/api/item/get/list_byid` only binds a
  `List<Long>` (an empty array reaches MyBatis `IN ()` → 500); Rust accepts both
  shapes and answers 200 + an empty list for an empty array. Both backends agree
  on non-empty arrays, so the frontend need not depend on either error code.
- **Fixed `WWW-Authenticate` wording**: an invalid token always answers
  `Bearer error="invalid_token", error_description="Invalid or expired token", …`
  and never echoes Java's decoder detail (`Missing dot delimiter(s)` etc.).

The same replay also confirmed the differences that are **not** to be fixed
(Java defects/crashes, see "Deliberately not replicated" above): 26 Java-500
crash scenarios and the two unported domains `/api/route/**` and
`/api/punctuate/**` (404 on Rust). The rest is run-scoped random ids / runId
prefixes and comparison noise.

### 2026-12-08 Two baseline defects found while re-checking the binary archives

A byte-level review of the `marker_doc` and `item_doc` archive domains turned up
two Java behaviours that are themselves unstable or stale. Rust does not copy
either of them:

- **`itemList` order is undefined on the Java side of `list_markers`.**
  `MarkerDaoImpl` has two producers: `refreshMarkerBinaryList` goes through
  `getMarkerVoGroups`, which explicitly calls
  `.sorted(comparingLong(itemId))`; `list_markers` and `list_byid` go through
  `listMarkerById`, which never sorts at all -- `generateMarkerItemInfo`
  accumulates into a `ConcurrentHashMap` via `parallelStream().compute(...)`,
  so the order depends on thread scheduling. Measured on the same data, Java
  returns `[2509, 119]` for marker 120 while the table stores `[119, 2509]` by
  `marker_item_link.id`. Rust emits a fixed ascending-by-link-id order so its
  own bytes stay reproducible; chasing an undefined order is neither possible
  nor desirable. The frontend `ArchiveSelector` reads
  `itemList[0].itemId` to pick the archive thumbnail area, and that value is
  already unstable on the Java side -- a baseline defect.
- **Java's `item_doc` / `marker_doc` archives silently drop the BETA group.**
  Java splits each `hidden_flag` group into pages through
  `CacheSplitterEnum.findSplitter(hiddenFlag)`, which matches splitters by
  **enum name**: `HiddenFlagEnum` has `NORMAL/INVISIBLE/BETA/EASTER_EGG` while
  `CacheSplitterEnum` only declares `NORMAL/INVISIBLE/TEST/EASTER_EGG`
  (`ItemCacheSplitter.splitTest` / `MarkerCacheSplitter.splitTest` correspond
  to flag 2 by position, never by name). `refreshItemBinaryList` /
  `refreshMarkerBinaryList` skip a group when `findSplitter` returns null, so
  the BETA pages are never written into Caffeine and never appear in the md5
  list — measured on identical data, Java `item_doc` serves 3,845 items while
  the live table holds 4,115 and the 270-item BETA group is missing.
  Rust keys its pages by flag id and exports the BETA page (visibility is
  filtered by the caller's role: only ADMIN and MAP_BETA see it, matching the
  audience Java's `RoleEnum.userDataLevel` design intends), so **page counts
  and item counts legitimately differ**. This is a Java-side defect left
  unfixed; archive comparisons still have to align both sides to the same data
  snapshot first. (An earlier revision of this document misattributed the gap
  to "Java caches being a process-start snapshot" — wrong: a stale Caffeine
  cache would also shrink the count, but the missing group is the
  splitter-name gap, verified in Java source 2026-12-09.)
- **Archive page MD5 must not be reused across implementations.** Field order
  now follows fastjson2's alphabetical output, but the byte streams still
  differ in three known ways:

  - **Null handling is different.** Java serializes every archive through
    `JSON.toJSONString(..., JsonUtils.defaultWriteFeatures)` whose feature set
    has no `WriteNulls`, so a null field's key is **omitted from the JSON
    entirely**; Rust's `serialize_compress_md5` (serde) emits the key with an
    explicit `null`. For a JS consumer the only visible difference is in
    destructuring defaults: `undefined` (Java) takes the default, `null`
    (Rust) does not. Rust currently keeps the explicit-null shape; it is a
    known difference, not parity.
  - Java's `ItemVo.createTime` / `updateTime` are `String` (with the occasional
    numeric legacy row).
  - The GZIP implementation and compression level differ as well.

  A Rust MD5 is only stable within Rust; clients must not share an archive
  cache key across backends.

> The 2026-12-08 fix collapsed `marker_doc` visibility onto the same
> `valid_marker_ids_query` the JSON endpoints use (adding the
> `marker_item_link` / `item` / `area` soft-delete filters and
> `area.hidden_flag`). After the fix `list_markers` returns exactly the Java
> marker set: 101,920 = 101,920, and the decoded payload is byte-identical in
> length at 24,139,153.

## 2026-11 response-envelope wave (Java → Rust dual-environment diff)

Input: the 2026-11-13 Java → Rust dual-environment comparison report. The

response envelope, the `users` dictionary and the list `data` shapes were

re-checked endpoint by endpoint against the Java source and closed (the

envelope contract is described in the [API reference](./api-reference.md#response-envelope)):

- **Success `message`**: a successful `CommonResponse` now carries the fixed

Java `Codes.SUCCESS` text 「成功」 instead of an empty string; error

envelopes keep their own business text.

- **`users` collection rule**: aligned with Java `UserAppenderService` — the

**creator ∪ last editor of the returned records** (most endpoints only took

the creator before, and the notice list took the whole filtered set), and the

lookup no longer filters soft-deleted users (Java `selectUserWithDelete`).

`POST /api/icon/get/single/{iconId}` and `POST /api/icon_type/get/list` now

attach `users` as well.

- **Default paging**: a body-less request is page 1 of 10 everywhere (Java

`PageSearchDto`). `POST /api/icon/get/list` used to return every icon while

still reporting `size: 10`, and `POST /api/history/get/list` defaulted to 20.

- **Implicit ordering**: queries that Java issues without ORDER BY (history,

icon, `icon_type`, notice) no longer get a Rust-invented sort, so a body-less

request returns the same rows as Java; `POST /api/item/get/list` gained the

Java `ORDER BY …, id ASC` tiebreaker and `POST /api/item/get/list_byid` sorts

by `sortIndex` descending. The notice list implements Java's multi-key

comparator sort (it used to sort by `sortIndex` descending regardless of the

requested `sort`) and fixes the filter semantics of `channels: []`,

`getValid: false` and blank `title`.

- **`typeIdList` filter**: `POST /api/item/get/list` answered an empty page

for `typeIdList: []` (the frontend's default request when no type is picked),

where Java still joins `item_type_link` and requires a live link. Now: absent →

no filter, `[]` → items owning at least one live type link, non-empty → the

type filter (zero matches stays an empty page); the icon list treats an empty

list as no filter, like Java. Contract in the

[API reference](./api-reference.md#the-typeidlist-list-filter).

- **Element field sets**: dropped the fields the Java VOs do not have —

`delFlag` (history, `icon_type`) and `iconTag` (item); `countSplit` is always

`{}` and the item list reports `count: 0` when nothing is linked; user list

and invitation list records carry the full Java `SysUserVo` /

`SysUserInvitationVo` field sets (`version` / `updaterId` / `updateTime`);
`POST /api/item_common/get/list` records are the Java

`ItemAreaPublicVo` (its `id` is the link-row id, not the item id).

- **Role list**: `GET /system/role/list` always emits `sort: null` (Java's

`CglibUtil.copy` skips `int → Integer` properties), and the beta tester's

`code` changed from `MAP_NEIGUI` to the Java `RoleEnum.MAP_BETA` (the

frontend's `RoleTypeEnum` looks its permission mask up by this string).

Not in this wave, tracked as follow-ups: the 200-row `size` cap of every
paginated domain truncates the frontend's 500-row full sync requests (Java has
no cap); the invitation list's `code` / `username` are fuzzy matches in Java;
the notice `transformer` (HTML → Unity rich text) is not implemented. (`users`
maps on `item_type` / `area` lists and fuzzy `username` search on the user list
have since been closed.)

## 2026-12-01 business-layer wire-parity wave

- **Invitation scalar coercion & consume order**: `InvitationInfoRequest`,
  `InvitationConsumeRequest`, `InvitationUpdateRequest`, and
  `InvitationListRequest` now coerce JSON numbers and booleans to strings via
  `jackson::optional_string` (matching Jackson 2.12). `POST /system/invitation/consume`
  validates `username` blank → `code` blank → `validateInviteCode` → `(code,
  username)` match in Java's exact order and wording.
- **Invitation code format**: codes are generated and validated the way Java
  `SysUserInvitationDaoImpl` does — `sign1-sign2-uuid`, with `sign1` = sha256
  of `"site." + uuid` and `sign2` = md5 of `uuid + ".yuanshen"`, each truncated
  — so an invitation issued by either backend passes the other's check against
  the shared table. `POST /system/invitation/update` ignores the request's
  `code` when it creates an invitation and issues a signed one, exactly as
  Java does with a fresh entity; the `code` only survives when it already
  belongs to the `(code, username)` row being edited (this repository used to
  store the caller's code verbatim, or a 12-hex code when it was blank).
  `POST /system/invitation/info` rejects a non-signed code with
  `错误的邀请码，请重试` (it used to accept any stored code) and answers
  `data:null` for a well-formed code with no `(code, username)` match instead
  of looking the code up separately. The user created by `consume` now
  inherits the invitation's `remark` and `accessPolicy` (`[]` when unset or
  JSON `null`), stores a blank `nickname` as `""` and falls back to VISITOR
  when the invitation has no role (Java `consumeInvitation`).
- **User registration (`/system/user/register/qq` & `/system/user/register`)**:
  missing/null `username` and `password` reach the handler and return Java's
  HTTP 200 business error messages. `register/qq` now runs the full Java chain:
  blank check → ASCII QQ format `[1-9]\d{4,10}` → duplicate check → GBK-decoded
  QQ portrait verification (`r.qzone.qq.com`) → insert with `username = qq`,
  fetched `nickname`, `q1.qlogo.cn` `logo`, and `MAP_USER` role (ignoring request
  `logo`/`remark`/`accessPolicy`). Note: Tencent's portrait endpoint currently
  returns a `need login` payload, so QQ registration fails at step 4 on both
  Java and Rust. Deliberate Rust-only hardening retained: per-IP rate limit
  (first check) and `ensure_password_policy` (≥ 8 chars, placed after Java's
  blank/format checks).
- **`POST /api/marker/get/list_byid`**: restricted via `valid_id_list` subquery
  to markers with at least one `marker_item_link` pointing to a live, visible
  `item` in a live, visible `area` (matching Java `MarkerMapper.xml`).
- **`POST /api/marker/get/page`**: applies the same `valid_id_list` filter
  (Java `selectPageFilterByHiddenFlag`), so the page no longer lists markers
  whose items are all invisible. Java itself answers HTTP 500 for this endpoint
  (measured in the 2026-11-13 report; its mapper concatenates
  `${ew.customSqlSegment}` and `marker.hidden_flag` without an `and`), so
  there is no working Java baseline to diff against — the filter follows the
  evident intent of that SQL and the endpoint keeps working.
- **`marker_linkage.link_action`**: free-form nullable `Option<String>` on the
  wire and in storage (matching Java); unknown values such as `"LINE"` round-trip
  without 400 or decode errors and are skipped by `build_linkage_graph`. Writes
  follow Java's `StrUtil.blankToDefault(linkAction, "")`: an omitted, null or
  whitespace-only action is stored as the empty string, never NULL (databases
  created by this repository's early `init_db` declare the column NOT NULL);
  reads still tolerate NULL rows.
- **`*BinaryPurged` debounce & cache events**: `ws_broadcast_debounced` is now a
  trailing-edge 30 s debounce (matching Java `DebounceExecutor`). Marker create
  no longer emits `MarkerLinkageBinaryPurged`; the `IconTagBinaryPurged` event
  (unknown to both Java and the frontend) is gone — `DELETE /api/cache/iconTag`
  (an alias of the `icon` cache) and this repository's legacy tag / `tag_type`
  write endpoints now emit `IconBinaryPurged` instead; the `/api/cache/*`
  purge broadcasts go through the same debounce (Java's `CacheController`
  reaches them through `CacheService` too).
- **OAuth token `message`**: both `password` and `refresh_token` grants now
  populate `message` with `"账户登录设备或IP存在波动，请注意账号安全"` when the
  device/IP access policy fails (and `""` otherwise), matching Java
  `AuthorizationServerConfiguration`.
- **`marker::do_delete` history atomicity**: the `Deleted` history row is now
  recorded inside the delete transaction.
- **Response VO field parity with Java**: removed the non-Java `iconTag` field
  from `AreaVO`, `ItemTypeVO`, and `MarkerItemLinkVo` (also dropping the
  extra `tag`-table scans); removed `delFlag` from `MarkerVO`; removed
  `creatorId` from `MarkerLinkVO` and added nullable `extra` (serialising
  `"extra": null` when absent). This also aligns `marker_doc` JSON archive
  pages, `marker_link_doc` list blobs, and `itemList` inside marker history
  snapshots with Java.
- **`POST /system/action_log/list`**: added `version`, `creatorId`, and
  `updaterId` to `SysActionLogVo` and attached the `users` map (matching Java
  `SysActionLogController`). `action` is now a free-form `String` (matching
  Java `SysActionLogSearchVo` / `SysActionLogVo`): the request filter keeps
  Jackson scalar coercion and ignores blank values, the response echoes the
  stored action name as-is (rows written by other systems into the shared
  database, such as `DSP_ISSUE`, no longer fail to decode), unknown action
  strings run an ordinary equality query and return a standard `PageListVo`
  instead of an ad-hoc `{note: ...}` object, and the login entry written by
  this repository is always `"LOGIN"`.
- **`POST /system/device/list`**: added `version`, `creatorId`, `updaterId`,
  and the 6-field `ipRegion` object (`ClientUtils.Region`) to
  `SysUserDeviceVo`; when `IP2REGION_XDB_PATH` is set, a pure-Rust ip2region v2
  reader resolves IPv4 addresses, falling back to Java's unknown region object
  (`{isUnknown: true, country: "未知", ...}`) otherwise.
- **`POST /system/user/info/userList` search filters**: `nickname` and
  `username` now use wildcard-escaped substring `LIKE '%...%'` (blank values
  ignored), and `roleIds: []` means no filter like `null` (matching Java
  `SysUserDao.searchPage`).
- **`GET /api/res/get` & `PUT /api/res/upload/image`**: both now return
  `ResourceUploadVo`; unresolved or missing paths return
  `{"filePath": "", "fileUrl": ""}` instead of `{}`.

## 2026-12-09 write-path, archive and scoring wave (fix wave one)

Contract fixes verified endpoint by endpoint against the Java source, plus the
deliberate deviations where Java's own behaviour is broken. Every entry states
the endpoint, what Java does (class + method), what Rust does, and why.

### Write paths (area / icon / icon_type / item_type / item / item_common)

- **Optimistic-lock policy** (`area/update`, `icon/update`, `item_type/update`,
  `icon_type/update`): when the request carries `version`, the update is
  conditional on that client version — a stale `area/update` / `icon/update`
  answers `data:false` and writes nothing (Java `AreaService.updateArea` /
  `IconService.updateIcon`, `updateById(...) == 1`). When `version` is
  **absent**, Rust conditions on the version currently stored in the database
  and increments it (Java's `OptimisticLockerInnerInterceptor` skips both the
  check and the increment while the entity's version is null — only
  `icon/update` can hit that fresh-entity case; the other endpoints read the
  row first and `copyNotNull` keeps the stored version, so they already
  condition on it). Reason: concurrent writes must not silently drop each
  other.
- **`item_type/update` / `icon_type/update` with a stale `version`**: Java
  `ItemTypeService.updateItemType` / `IconTypeService.updateIconType` ignore
  the `updateById` affected-row count — nothing is written yet the answer is
  `data:true`. Rust refuses the write and returns the business error
  「数据已更新，请刷新后重试」 (HTTP 200 + `errorStatus: 500`; not 403 — the
  frontend logs out on any 401/403).
- **`item_type/update` / `icon_type/update` without a submitted `parentId`**:
  Java's `!Objects.equals(entity.getParentId(), dto.getParentId())` treats
  "absent" as a change and wrongly marks the original parent a leaf
  (`recalculate*IsFinal(parentId, true)`); Rust only relinks the old and new
  parents' `isFinal` when an explicitly different `parentId` was submitted.
- **`item/update/{editSame}`** (Java `ItemService.updateItem`):
  - `typeIdList` absent or `null`: Java's `new HashSet<>(null)` throws NPE →
    500; Rust keeps the existing links untouched.
  - `editSame == 1` where the item itself already matches the same-name set:
    Java's `itemIds` is not deduplicated — the answer repeats `[id, id, …]`,
    history rows and `item_type_link` inserts are written twice; Rust dedups
    in first-appearance order.
  - an `id` that does not exist in the database: Java does not error
    (`selectList` misses → skip) but still includes the id in the answer; Rust
    behaves the same (the answer keeps the id) while only writing type links
    for items that really exist.
  - `defaultCount`: Java `updateItem`'s `.set(...)` list omits the field, so
    editing it never takes effect; Rust updates it when submitted.
  - Rust's `itemIds` is exactly `[own id] + not-deleted same-name items looked
    up by the request's new name`, and the route compares `editSame` strictly
    to `1` (Java is `editSame.equals(1)`, so `editSame = 2` edits only the
    item itself). The response is a `List<Long>` of `allItemIds` (same as Java
    and the frontend's `listItemById({ data: ids })`).
- **`icon/update` with a stale version**: Java rewrites `icon_type_link` first
  and only then discovers the version mismatch and returns `false` — and a
  `false` return does not roll the `@Transactional` back, so the category
  links stay rewritten; Rust compares the version first and, on a stale one,
  touches neither the icon row nor the links, answering `data:false`.
- **`area/update` / `icon/update` with a missing or unknown `id`**: Java's
  `selectOne` returns null and the code NPEs → 500; Rust returns the business
  errors 「地区不存在」 / `Icon not found`.
- **`DELETE /api/area/{id}` cascade**: Java's `deleteMarkerAndItemInArea`
  passes `areaIdList` to `deleteBatchIds` (deleting area ids as if they were
  item ids); Rust soft-deletes by item id, and the whole cascade (subtree
  areas, items, marker-item links, exclusive markers, parent `isFinal`
  recalculation) commits in a single transaction (Java `deleteArea` is
  `@Transactional`; Rust previously had no transaction).
- **`item_type/add`** always creates the node as a leaf (Java
  `addItemType.withIsFinal(true)`); **`item_type/move/-1`** promotes a child
  type to root (Java `moveItemType` does not require the target to exist).
- **Icon tag validation (alignment fix, not a deviation)**: `icon/add` does
  not trim the tag, blanks answer 「图标标签不能为空」, duplicate detection
  includes soft-deleted rows (Java `getIcon(tagName, true)`) and the message
  is 「图标标签 [x]已存在」 (no space); `icon/update` duplicate detection
  looks at other live icons only (`getIcon(tagName, false)`) and the message
  is 「图标标签 [x] 已存在」 (with a space); a missing `urlVariants` stores
  `{}` (Java `JsonUtils.merge(new HashMap<>(), …)`).
- **Partial-update semantics (Java parity, contract update)**: the business
  fields of `icon/update`, `icon_type/update`, `item_type/update` and
  `item/update` are all nullable — an omitted or `null` field keeps the
  stored value (Java `BeanUtils.copyNotNull` / MyBatis-Plus `NOT_NULL`
  strategy).
- **`item_common/delete/{itemId}`** answers whether a row was really deleted
  (`rows_affected == 1` on a live link row); a repeat delete or an unknown
  item answers `data:false` (same as Java
  `ItemCommonService.deleteCommonItem`'s `delete(...) == 1`).
- **`icon_type/add` without a `parentId`** (alignment fix): Java
  `IconTypeService.addIconType` refuses a null id and a null parent with
  「图标类型ID不允许与父ID相同，会造成自身父子」; Rust used to create a
  nameless root instead. An omitted and an explicit `null` `parentId` both
  answer that business error now.
- **`update_time` on business updates (bug fix)**: every `update_safety`
  write stamps `update_time` and only touches live rows (`del_flag = false`),
  matching MyBatis-Plus `updateFill` and its logic-delete filter.
  `Entity::update` never runs the `before_save` hook, so updates used to keep
  the creation time. A row soft-deleted between the caller's read and its
  write now surfaces as the optimistic-lock conflict
  「数据已更新，请刷新后重试」.

### Binary archives and scoring

- `item_doc` / `marker_doc` keep the BETA page: Java drops the group through the
  `CacheSplitterEnum` name gap (see the 2026-12-08 section above); Rust does
  not replicate the defect.
- **`marker_doc` pagination archives**: markers ascend by id; each marker's
  `itemList` ascends by itemId (Java `getMarkerVoGroups` sorts with
  `.sorted(comparingLong(itemId))`); markers without a live item link are not
  archived (Java filters `itemList`-empty markers out the same way);
  `list_markers` and the diff snapshot keep their existing order semantics.
- **`item_doc`**: `typeIdList` ascends by typeId; `count` only sums the buckets
  the group's flag can cover (Java `getItemVoGroups`).
- **`icon_doc`** emits the 11 fields of Java `IconVo` (`version`, `id`,
  `creatorId`, `createTime`, `updaterId`, `updateTime`, `tag`, `typeIdList`,
  `url`, `urlVariants`, `description`) and no longer emits the legacy `name`.
- **`marker_link` graphs** use deterministic, globally unique relation ids
  `c{seq}` (each group used to restart at `c0`, so relations of different
  actions in one group overwrote each other in `relRefs`); Java assigns a
  random UUID per relation (`AccumulatorCache.newId()` →
  `IdUtil.fastSimpleUUID()`), Rust switched to a deterministic counter so the
  same data always exports the same md5.
- **Deterministic archive order (bug fix)**: `icon_doc`, `tag_doc`,
  `marker_link_doc` (list and graph) and the linkage lookups behind
  `marker_doc` read their rows in primary-key order, and the `TRIGGER_ALL` /
  `TRIGGER_ANY` caches of `marker_link` merge in first-seen order. Without an
  explicit `ORDER BY` the row order is the physical layout, so the md5 of
  unchanged data could differ between two processes (Java has no `ORDER BY`
  either and inherits the same layout).
- **score audit columns (bug fix)**: `score_stat.creator_id` / `updater_id`
  hold the generating operator and `user_id` the contributor (Java
  `ScoreGeneratePunctuateHelper.getScoreData`). Rust wrote the contributor
  into all three, which violated `fk-score_stat-creator_id` whenever the
  contributor was not a user (id `0`).
- **score**: generated / queried only when `scope == "PUNCTUATE"`; any other
  scope makes generate answer `ok` without writing and data answer an empty
  array (same as Java `ScoreGenerateService` / `ScoreDataService`).
  `score/data` attaches a 6-field `SysUserSmallVo` per row
  (`username` / `nickname` / `qq` / `phone` / `logo` / `remark`), including
  soft-deleted users (Java `UserAppenderService` / `selectUserWithDelete`); a
  missing user yields all six fields `null`.
- **Archive md5 rules**: fields serialize in alphabetical key order and null
  keys are emitted explicitly (Java omits them — see the 2026-12-08 section
  above); an md5 is stable **only within one implementation** and must never
  be shared across implementations as a cache key.

### Running and testing

- **`DB_HOST` / `REDIS_HOST` now default to `127.0.0.1`** (previously
  `localhost`): on Windows `localhost` resolves to `::1` first and Docker
  Desktop published ports often listen on IPv4 only, so the connection hung
  until the timeout instead of falling back. MinIO's default address is
  unchanged (HTTP clients fall back between address families themselves).
- **Real-database test gating**:
  - with `GCS_TEST_DB` unset the DB tests skip; **once it is set, a Postgres
    connection failure fails the test** (no longer counted as passed);
  - the new `GCS_TEST_REDIS`: when set, a missing / unreachable / failed-PING
    Redis fails the test too; when unset the test degrades and prints a
    notice;
  - `res_db` needs MinIO; CI's `DB integration` job does not run it;
  - CI's `DB integration` job now sets `GCS_TEST_DB=1 GCS_TEST_REDIS=1` with
    explicit `DB_HOST` / `REDIS_HOST`, and runs only seven binaries:
    `user_db`, `api_db`, `redis_cache_db`, `write_integrity_db`,
    `write_validation`, `oauth_client_db`, `system_contract_db`;
  - running several workspaces locally in parallel: every runner needs an
    exclusive `DB_SCHEMA` (the tests drop and recreate the tables of the
    configured schema) **and an exclusive Redis instance** — the backend
    caches archive results in Redis database 1 (the index is hard-coded in
    `packages/database/src/lib.rs`, there is no env override), keys shaped
    `binmd5:result:{epoch}:…`; two schemas sharing one Redis read each other's
    archive pages, producing false failures or false passes;
  - running the DB tests on Windows equally requires a reachable IPv4
    loopback (the default host is already `127.0.0.1`; if you set it
    explicitly use `127.0.0.1`, not `localhost`).
- **Bind widths (contributor rule)**: sqlx caches prepared statements per
  connection by SQL text and never re-checks the parameter types on a cache
  hit. Two call sites behind the same SQL text must therefore bind the same
  integer width — a bare literal `-1` is `int4` while an `i64` id is `int8`,
  and the width that runs first on a connection makes every later call with
  the other width fail on it ("incorrect binary data format in bind
  parameter N") until the pool recycles the connection. The `icon_type` /
  `item_type` / `tag_type` root lists and their updates were exactly such a
  pair (intermittent 500s). Rule: an integer compared with a column carries
  the column's Rust type (`-1i64`, `0i32`). The `source_guard` test parses
  the workspace and rejects bare or mismatched literals; `write_integrity_db`
  pins the failure on one physical connection.

## 2026-12-09 authz and system-domain wave

- **Notice rich-text `transformer: "Unity"` is not implemented**: Java's
  `H2UnityTransformer` (a jsoup whitelist-sanitize + tag-mapping pipeline,
  20 files under `helper/transformer/`) converts HTML into Unity rich text;
  Rust returns content unchanged when the transformer is unknown **and** when
  it is Unity — "an unknown transformer leaves the content alone" matches
  Java's `HtmlTransformerEnum.find` miss, but on the `Unity` path the two
  backends' outputs differ (Java returns converted text, Rust returns the raw
  HTML). Still tracked as an open follow-up (see the follow-up list in the
  2026-11 envelope wave above).
- **Notice `add` without `title`** stores an empty string; Java inserts NULL
  and then NPEs when the list sorts by title
  (`String.CASE_INSENSITIVE_ORDER`).
- **`POST /system/archive/save/{slot}`** creates the slot when it does not
  exist (Java `saveArchive` NPEs on the null entity → 500).
- **`restore` on a missing slot** answers 「存档为空，无历史存档」 (Java's
  `restoreArchive` NPEs on that path → 500).
- **`update_safety_strict` answers the business error
  「数据已更新，请刷新后重试」 on optimistic-lock conflicts** where Java
  answers `data:false` (area / icon update with a submitted stale version) or
  `data:true` while writing nothing (`item_type` / `icon_type`). The wave-one
  write-path entries above keep Java parity where Java itself returns
  `data:false` (area / icon with a client version); the business error covers
  the remaining conflict paths (no client version submitted, and all of
  `item_type` / `icon_type`).
- **Notice validity fields fall back to `now` when unparseable** (Jackson in
  Java answers 400); pre-existing behaviour, registered for the record.
- **Gateway config drift and notice write access**: the in-repo Java
  `bootstrap.yml` has no `/api/notice/**` → MAP_MANAGER entry, but the live
  Nacos config does; Rust follows the **live configuration** and lets map
  managers add / update / delete notices (`ExtractManager`). The live
  configuration is authoritative.
- **Visitor threshold (`ExtractMapUser`)**: `/system/role/list`,
  `/system/user/info/**`, `/system/user/update`,
  `/system/user/update_password`, `/system/archive/**`, `/api/history/get/**`
  now answer VISITOR (role 5) and anonymous client-credentials tokens with an
  empty-body 403 (matching the Java gateway `SecurityFilter` sort
  comparison); the function-level `require_non_anonymous` stays as defense in
  depth. **Frontend impact**: the frontend logs out on any 401/403, so a
  signed-in role-5 user hitting these paths is logged out — identical to
  Java.
- **`POST /system/user/info/userList` is tightened to MAP_MANAGER**: the Java
  gateway opens it to any signed-in user (returning every user's phone / QQ /
  remark); Rust restricts it — a safer deliberate tightening, registered
  here.
- **`GET /system/user/info/{id}`**: reading another user with a role below
  MAP_MANAGER answers the business error
  「权限不足，无法查看其他用户信息」 (HTTP 200 + `errorStatus: 500`, not 403,
  no logout; Java `SysUserController.getUserInfo`); a missing user answers
  「用户不存在」 (Java `SysUserDao.getUserNotNull` text); authorized callers
  get the full 12-field `SysUserVo` (including `version` / `updaterId` /
  `updateTime` / `qq` / `phone` / `accessPolicy`) — the route layer no longer
  masks fields.
- **`POST /system/user/update` on another user's profile** answers the
  business error 「权限不足，无法更新其他用户信息」 (no longer a real 403);
  **`POST /system/user/update_password` for another user** answers
  「无法更改其他用户的密码！」 with **no admin bypass** (Java has none either;
  admins change passwords through `update_password_by_admin`).
- **User write messages aligned with Java** (`SysUserDao.getUserNotNull`,
  `SysUserService.updatePassword`): updating, re-passwording or resetting a
  missing user answers 「用户不存在」 (previously "User not found"); a wrong
  old password answers 「密码错误」 as a business error (previously a real
  400); `update_password` applies the "other user" rule before the password
  policy, the order of `SysUserController.updatePassword`.
- **Notice write semantics** (aligned with `NoticeService`): `add` / `update`
  reject an absent / null / empty `channel` with 「公告频道不能为空」
  (business error, not 400); `update` is a partial update (omitted or `null`
  `title` / `content` / `sortIndex` keep their stored value, whereas
  `validTimeStart` / `validTimeEnd` are always written explicitly so omitted
  or `null` clears them — the only two columns Java `.set`s); `update` stamps
  `updaterId` with the caller (Java `Notice.updaterId` carries
  `fill = INSERT_UPDATE`); deleting or updating a missing notice answers
  `data:false` instead of an error (Java `1 == mapper result`); the list's
  `transformer` is a free string, unknown values are ignored; the list's
  `createTime` is always `null` (Java's `NoticeDto` has no such field).
  A submitted `version` is honoured like Java's
  `OptimisticLockerInnerInterceptor`: one that differs from the stored
  version answers `data:false` without writing (the frontend posts the whole
  `NoticeVo` back); an omitted version means no comparison.
- **`POST /api/history/get/list` time filters parse as milliseconds**:
  `createTimeStart` / `createTimeEnd` are `java.sql.Timestamp` fields in Java
  (`HistorySearchDto`), and Jackson's `_parseDate` accepts exactly three
  shapes: an integer (epoch milliseconds, within int64), an all-digit string
  (epoch milliseconds) and a date-time string (ISO-8601, date-only too). A
  JSON float, a string with a fraction or an exponent and a number beyond
  int64 fail at deserialization (400), as in Java. Rust previously parsed
  seconds (a millisecond range silently returned an empty page). A value
  inside int64 but beyond the representable range fails as an internal
  error (Java hits the SQL datetime overflow → 500 「请求失败」).
- **Archive slot messages aligned** (Java `SysUserArchiveService`):
  `last/{slot}` and `history/{slot}` on a missing slot both answer
  「存档不存在」 (previously `last` answered `data:null` and `history`
  answered 「槽位不存在」); `PUT /system/archive/{slot}/{name}` on an occupied
  slot answers 「槽位下标冲突，请重新选择下标」 (Java
  `createSlotAndSaveArchive`; Rust previously overwrote the history);
  `rename` / `delete` keep 「槽位不存在」.
- **`POST /system/action_log/list` echoes `extraData` as an arbitrary JSON
  object**: Java's `SysActionLog.extraData` is a `Map<String, Object>`;
  shared databases contain gateway-written `DSP_ISSUE` rows
  (`{"sign","exp","traceTag"}`), and Rust's strongly-typed decoding used to
  fail every page containing one.
- **`POST /system/user/info/userList` gains the `updateTime+` /
  `updateTime-` sort keys** (the SortConfig of Java
  `SysUserDao.searchPage` registers id / nickname / createTime / updateTime;
  Rust used to answer 400).

## Follow-ups

- Remaining gap items live in the iteration backlog (root `PLAN.md`) and

land through the master-based PR flow.
