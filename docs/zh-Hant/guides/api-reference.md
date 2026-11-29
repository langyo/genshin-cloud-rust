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

## 鑑權

除少量公開端點外，所有路由經 `ExtractAuthInfo` 中間件提取 JWT 中的 `AuthInfo`，
業務函數據此做權限判定。鑑權細節見 `packages/utils/src/jwt.rs`。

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
