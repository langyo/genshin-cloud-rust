# API 參考概覽

> [← 返回索引](../README.md) · 路由源碼見 `packages/router/src/routes/`

本頁列出 `_router` 二進制（axum）暴露的全部 API 域，按用途分組。這些端點均爲
Java 側控制器的 Rust 移植：路徑、請求/響應結構與 Java 參考實現保持一致，僅
實現語言與傳輸細節不同。每個域對應 `functions/src/functions/api/<domain>.rs`
的業務函數與 `router/src/routes/api/<domain>/` 下的路由文件。

## 地圖內容域

| 域 | 路徑前綴 | 說明 |
| --- | --- | --- |
| area | `/area` | 地區樹（含父子關係、末端標記、權限屏蔽） |
| icon | `/icon` | 地圖圖標資源及其元數據 |
| icon_type | `/icon_type` | 圖標分類 |
| tag | `/tag` | 圖標標籤（把 `icon` 歸到 `tag_type` 下） |
| tag_type | `/tag_type` | 標籤分類（樹形） |
| item | `/item` | 地圖條目（item），含 copy/join 等聚合操作 |
| item_type | `/item_type` | 條目分類，含 move_type 排序 |
| item_common | `/item_common` | 條目公共屬性 |
| marker | `/marker` | 打點（marker）的增刪改查、single、tweak |
| marker_link | `/marker_link` | 打點之間的關聯關係 |
| notice | `/notice` | 公告管理 |
| history | `/history` | 歷史版本列表 |
| cache | `/cache` | 按域的緩存刷新（area/item/marker/icon_tag/notice 等） |
| app | `/app` | 觸發應用更新（清空 BinaryMD5 緩存，客戶端下次輪詢重新拉取） |

## 歸檔與文檔導出

| 域 | 路徑前綴 | 說明 |
| --- | --- | --- |
| item_doc | `/item_doc` | 條目分頁導出（bin 二進制 / md5 校驗） |
| marker_doc | `/marker_doc` | 打點分頁導出（bin / md5）、差異比對快照與全量導出 `list_markers`（protobuf+gzip） |
| marker_link_doc | `/marker_link_doc` | 打點關聯導出 |
| icon_doc | `/icon_doc` | 圖標歸檔導出（單 blob） |
| tag_doc | `/tag_doc` | 圖標標籤歸檔導出（單 blob） |
| res | `/res` | 資源上傳（MinIO，物件鍵 = 客戶端 filePath）與去重探測 `get` |

> `*_doc` 系列對應 Java 側 BinaryMD5 壓縮歸檔導出能力。

## 評分

| 域 | 路徑前綴 | 說明 |
| --- | --- | --- |
| score | `/score` | 評分數據與生成 |

## 系統域

掛在 `/system` 下（`router/src/routes/system/`）：

| 域 | 說明 |
| --- | --- |
| user | 用戶管理 |
| role | 角色與權限 |
| device | 設備登記 |
| invitation | 邀請碼 |
| action_log | 操作日誌 |
| oauth | OAuth2 接入 |
| archive | 歸檔管理 |

## 可觀測性

根級掛載（無鑑權，供探針與 Prometheus 抓取器使用）：

| 端點 | 說明 |
| --- | --- |
| `GET /health` | 存活／就緒探測：以 `SELECT 1` 探測 Postgres，設定 Redis 時以 `PING` 探測。DB 不可達 → 503 `{"status":"unavailable","db":false,...}`；Redis 不可達 → 200 `{"status":"degraded",...}`；未設定 Redis 視為不參與（`"redis":null`）。 |
| `GET /metrics` | Prometheus 文字（`text/plain; version=0.0.4`）：HTTP 請求計數 `http_requests_total{method,status}` 與延遲直方圖 `http_request_duration_seconds{method}`。 |

HTTP 訪問日誌在 info 級輸出 method、path、status 與耗時（target `genshin_cloud::access`）。

## 請求體約定與業務校驗

area / marker / `marker_link` / device / invitation / score 域的 JSON 請求體按
Java（Jackson 2.12）語義解析，Java 後端接受的請求體這裡同樣接受：

- 欄位缺省與顯式 `null` 等價；未知欄位忽略；
- 數字字串按數值強制轉換（`"5"` → 5，空串 / `"null"` → null，浮點截斷取整）；
- 只有 Jackson 同樣拒絕的形態（非數字字串、布林、物件 / 陣列、越界整數、
  `DAY` 之外的時間顆粒度）才在反序列化階段失敗，請求被拒絕（同 Spring 的 400）。

Java 的業務校驗在業務函數層執行，以 HTTP 200 +
`{error:true, errorStatus:500, message}` 返回 Java 原文案（保留簡體字）：
`父节点不能为空`、`指定的父节点无效`、`地区名称不能为空`、`地区代码不能为空`、
`地区不存在`（area）；`无效的关联节点ID`（端點缺省 / null / 非正數）、
`不能将点位关联到自身`、`关联数据不可为空`（`marker_link`）；
`该点位已更新，请重新提交`（點位更新缺 id 或版本過期）；`用户ID不能为空`
（device 列表）；`邀请码不能为空`、`用户名不能为空`、`错误的邀请码，请重试`
（invitation）；`无效的时间范围`、`无效的时间颗粒度`（score）。

各端點的行為說明：

- `POST /api/area/get/list`：`isTraverse=true` 自 `parentId`（缺省 `-1`）
  逐層遍歷後代，每層都套用調用者的可見性過濾；`isTraverse=false` 只取
  `parentId`（缺省 `-1`）的直接子級。兩者都按 `sortIndex` 降序，並帶
  `users` 字典（建立人 + 更新人）。`isTraverse` 缺省保留舊版回答（全部可見
  地區），不複製 Java 的 500。
- `POST /api/area/get/{id}`：帶同樣的 `users` 字典。
- `POST /api/area/update`：請求體未攜帶的欄位保持庫中原值（Java
  `BeanUtils.copyNotNull`）；`version` 可選。
- `PUT /api/area/add`：把公共物品（`item_area_public`）複製進新地區
  （Java `createArea`）。
- `PUT /api/marker/single`：`markerCreatorId` 恆為調用者（Java 2026-08-13
  修復）。`POST /api/marker/single`：未攜帶的 `markerTitle` / `position` /
  `hiddenFlag` / `picture` / `pictureCreatorId` 保持原值；`itemList` 缺省或為
  `null` 時不動現有關聯，顯式提交的列表（含 `[]`）才全量替換。history 行、
  點位行與物品關聯在同一事務內提交。
- `POST /api/marker/get/id`、`/get/list_byinfo`、`/get/list_byid` 與
  `DELETE /api/marker_link/delete`：ID 列表接受數字字串，列表內的 null
  元素跳過。
- `POST /system/device/list`：`userId` 必填；`deviceId` / `ipv4` 為模糊匹配
  （`LIKE`）。`POST /system/device/update`：`id` 缺省或不存在返回
  `data:false`；`status` 可選。
- `POST /system/invitation/info`：`code` 與 `username` 均必填；邀請碼不存在
  返回 `错误的邀请码，请重试`，邀請碼屬於其他使用者名返回 `data:null`。
  `POST /system/invitation/update`：`roleId` 缺省落 VISITOR、`remark` 缺省
  落空串、`accessPolicy` 缺省落空列表；`DELETE /system/invitation/{id}`
  冪等（恆 `data:true`）。
- `POST /api/score/data` 與 `POST /api/score/generate`：查詢範圍對齊到 +08:00
  日曆日（首日 00:00:00 至末日 23:59:59，Java `calculateSpan`）。

## HTTP 框架層約定

以下行為與具體業務域無關，由路由棧統一施加（`packages/router/src/framework.rs`
與 `packages/router/src/routes/mod.rs`），對齊 Java 側 Spring Boot 2.3.12 +
Spring Security 5.3.9 的默認線上行為。

### 響應頭

每個響應（任意狀態碼，含 404 / 405 / 超時）都帶 Spring Security 的默認集：

| 頭 | 值 |
| --- | --- |
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `X-XSS-Protection` | `1; mode=block` |
| `Referrer-Policy` | `no-referrer` |
| `Cache-Control` | `no-cache, no-store, max-age=0, must-revalidate` |
| `Pragma` | `no-cache` |
| `Expires` | `0` |

禁緩存三件套按整組判定：端點自己聲明了 `Cache-Control` / `Pragma` / `Expires`
任一，三件都不再補寫——`/oauth/token` 自帶的 `Cache-Control: no-store` +
`Pragma: no-cache` 因此保持原樣、不附帶 `Expires`，與 Java 一致。

`Vary` 僅在請求攜帶 `Origin` 頭時返回（值為 `origin`，含 CORS 預檢）；同源
GET 與 API 客戶端的請求不帶 `Vary`，與 Java 一致。

### 未匹配路由

未註冊的路徑返回 **404**（早期版本為 501），響應體是 Spring Boot
`BasicErrorController` 形狀的 JSON：

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","status":404,"error":"Not Found","message":"","path":"/api/__parity_not_exists__"}
```

本倉庫有意不提供的 Java 域（`/api/route/**`、`/api/punctuate/**`、
`/api/punctuate_audit/**`、`/v3/api-docs`）同樣以此 404 應答。

### 框架級請求拒絕

請求在進入處理函數之前就被框架拒絕時（JSON 無法反序列化、JSON 語法錯誤、
缺少 JSON content-type、路徑存在但方法不匹配），響應體同樣是上述 Spring
錯誤體：

| 情形 | 狀態碼 | `error` |
| --- | --- | --- |
| JSON 合法但字段類型不符 / 缺字段 | 400 | `Bad Request` |
| JSON 語法錯誤、路徑 / 查詢參數無法解析 | 400 | `Bad Request` |
| 缺少 `Content-Type: application/json` | 415 | `Unsupported Media Type` |
| 路徑存在但方法不匹配 | 405（保留 `Allow` 頭） | `Method Not Allowed` |

`message` 恆為空串（Java 側自 Spring Boot 2.3 起默認不外洩異常文案）；原始的
axum 拒絕文案只寫入服務端日誌（WARN，target `genshin_cloud::framework`）。

業務層錯誤不走這條規則：`RouteError` 的 R 包裝與 OAuth 錯誤體本身已是 JSON，
原樣返回；鑑權的 401 / 403 與 408 超時也不改寫。`/cdn` 代理不掛這層改寫
——它的響應體屬於上游，原樣透傳。

## 響應信封

除 OAuth、`*_doc` 二進制與可觀測性端點外，所有接口都返回 Java `R<T>` 的
同構信封（`CommonResponse`，`packages/utils/src/models/wrapper.rs`）：

```json
{"error": false, "errorStatus": 200, "errorData": null, "message": "成功", "data": null, "users": {}, "time": "2026-11-13T09:14:37"}
```

- 成功：`message` 恆為「成功」，`errorStatus` 為 200。

- 失敗：HTTP 200 + `error: true`（業務異常 `errorStatus` 500、參數校驗
  501），`message` 為業務文案；鑑權失敗走真實的 401 / 403 狀態碼。

- `users`：`{"<用戶 id>": SysUserSmallVo}`，值固定為 `username` /
  `nickname` / `qq` / `phone` / `logo` / `remark` 六個字符串欄位（可為
  null，沒有 `id`）。只有下表中的端點填充它，取數範圍是當前返回記錄的
  **建立者 ∪ 最後編輯者**，且**含軟刪用戶**（Java `selectUserWithDelete`）。

- 列表端點的 `data` 為 Java `PageListVo`：`{"record": [], "total": 0,
  "size": 10}`。未傳分頁參數即第 1 頁 10 條，`size` 是每頁條數（上限
  200）；公告列表例外，`size` 是當前頁的記錄數。

| 填充 `users` 的端點 | 取數記錄 |
| --- | --- |
| `POST /api/history/get/list` | 當前頁歷史記錄 |
| `POST /api/icon/get/list`、`POST /api/icon/get/single/{iconId}` | 當前頁 / 單個圖標 |
| `POST /api/icon_type/get/list` | 當前頁圖標分類 |
| `POST /api/item/get/list`、`POST /api/item/get/list_byid` | 當前頁 / 命中的物品 |
| `POST /api/notice/get/list` | 當前頁公告 |
| `POST /system/invitation/list` | 當前頁邀請 |
| `POST /api/marker/get/list_byinfo`、`/list_byid`、`/page` | 返回的點位 |

上表之外的端點目前 `users` 恆為 `{}`：`item_common` 與用戶列表在 Java 側
同樣不填充；其餘（如 `item_type`、area 系）屬於已知差距，見
[Java 同步路線圖](./sync-with-java-roadmap.md)。

## 列表過濾的 `typeIdList`

`POST /api/item/get/list` 與 `POST /api/icon/get/list` 的 `typeIdList` 語義同
Java（`ItemMapper.selectPageItem` / `IconMapper.selectPageIcon`）：

| 請求 | 物品列表 | 圖標列表 |
| --- | --- | --- |
| 欄位缺省 | 不過濾 | 不過濾 |
| `[]` | 仍與 `item_type_link` 聯表且要求關聯未刪除：只返回**至少有一條有效類型關聯**的物品 | 不過濾 |
| `[t, …]` | 至少命中一個類型的記錄；命中集為空返回空頁 | 同左 |

## 鑑權

除少量公開端點外，所有路由經 `ExtractAuthInfo` 中間件提取 JWT 中的 `AuthInfo`，
業務函數據此做權限判定。鑑權細節見 `packages/utils/src/jwt.rs`。

公開端點（對齊 Java 網關 `pass-filter`）：`/oauth/token`、`/.well-known/jwks.json`、
`/system/invitation/info`、`/system/invitation/consume`、`/system/user/register/qq`、
`/health`、`/metrics`。

### 受保護端點的拒絕口徑（對齊 Java 網關）

| 請求 | 狀態碼 | 響應體 | `WWW-Authenticate` |
| --- | --- | --- | --- |
| 無 `Authorization` 頭訪問 `/api/**` | 401 | 空 | `Bearer` |
| 無 `Authorization` 頭訪問其餘受保護路徑（`/system/**` 等） | 403 | 空 | 無 |
| `Authorization` 頭存在但令牌無效 / 過期 / 已撤銷 | 401 | 空 | `Bearer error="invalid_token", error_description="Invalid or expired token", error_uri="https://tools.ietf.org/html/rfc6750#section-3.1"` |
| 令牌有效但角色低於端點門檻 | 403 | 空 | 無 |

這些都是**空體、無 `Content-Type`** 的響應（Java `response.setComplete()` 形態），
與業務層的 `DomainError::BadRequest` / `Forbidden`（400 / 403 + R 包裝）不同。
前兩行分別來自 Java 的資源伺服器入口點（`/api/**` 的 `.authenticated()`，在網關
過濾器之前執行）與網關 `TokenConvertFilter`；無效令牌的文案固定，不回顯內部
解碼細節。

> 與 Java 的有意差異：Java 網關對受保護路徑上的 `Basic` 頭直接放行
> （`TokenConvertFilter` 的 `token.contains("Basic")`）；本倉庫一律要求有效 Bearer。

### `/oauth/token` 的客戶端鑑權

每一類 grant（`password` / `refresh_token` / `client_credentials`）都先校驗
**OAuth 客戶端**憑據，對照 `oauth_client_details` 表（Java
`clients.withClientDetails(...)`）。憑據可經兩種通道攜帶，優先級同 Java：

1. 請求參數 `client_id` / `client_secret`（query、`application/x-www-form-urlencoded`
   或 multipart 表單；Java `allowFormAuthenticationForClients()`）；
1. `Authorization: Basic base64(client_id:client_secret)`（管理前端的登入與刷新
   都用它）。

密鑰按 Spring 委託式 `PasswordEncoder` 校驗：支持 `{noop}` 與 `{bcrypt}`
（`$2a$` / `$2b$` / `$2y$`）；無前綴或其它前綴一律判為無效客戶端。
`authorized_grant_types` 不含所請求的 grant、或根本未配置時，一律返回 400
`unauthorized_client`。查詢失敗（表缺失、連接故障）一律拒絕簽發（fail-closed）。

| 情形 | 狀態碼 | 響應體 |
| --- | --- | --- |
| 未攜帶客戶端憑據 | 401 | Spring Boot 預設錯誤體 `{"timestamp","status":401,"error":"Unauthorized","message":"","path":"/oauth/token"}`，另帶 `WWW-Authenticate: Basic realm="oauth2/client"` |
| Basic 通道：客戶端不存在 / 密鑰錯誤 | 401 | 同上（不暴露 client_id 是否存在） |
| 請求參數通道：客戶端不存在 / 密鑰錯誤 | 401 | `{"error":"invalid_client","error_description":"Bad client credentials"}` |
| 缺少 `grant_type`（含把表單字段放進 JSON 體的情況） | 400 | `{"error":"invalid_request","error_description":"Missing grant type"}` |
| 不支持的 grant | 400 | `{"error":"unsupported_grant_type", …}` |
| 客戶端未獲授權使用該 grant | 400 | `{"error":"unauthorized_client","error_description":"Unauthorized grant type: <grant>"}` |

令牌端點的成功響應帶 `Cache-Control: no-store`、`Pragma: no-cache` 與
`Content-Type: application/json;charset=UTF-8`，不帶 `Expires`；錯誤響應是
OAuth2 錯誤體（同樣 no-store）。JSON 體**不**被當作參數源（與 Java 的
`request.getParameter` 一致）：前端的刷新把參數放在 query 裡，不受影響。

客戶端行的部署方式見 `deploy/README.md`；本地 / CI 用
`scripts/seed_oauth_client.py` 播種假憑據。登入與刷新響應裡的 `userRoles` 是
Java `RoleEnum` 的 code（`ADMIN` / `MAP_MANAGER` / `MAP_BETA` / `MAP_PUNCTUATE` /
`MAP_USER` / `VISITOR`），前端按它查權限掩碼。
