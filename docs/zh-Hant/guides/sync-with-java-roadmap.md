# Java 同步路線圖

> [← 返回索引](../README.md) · 單域移植步驟見 [域同步模板](./domain-sync-template.md)

Rust 後端的目標是與 Java 參考實現 `genshin-map-cloud` 功能對齊。Java 側的
大致範圍：約 30 個控制器、約 20 個實體，覆蓋地圖內容域（area/icon/item/marker
及其 type/tag 變體、notice/route/history）與系統域（user/role/device/invitation/
`action_log`），以及 OAuth2/JWKS 鑑權、BinaryMD5 壓縮歸檔導出、打點（punctuate）
審批流、評分（score）生成等能力。

移植按七個優先級批次推進，每批儘量做到可獨立合併、可獨立冒煙測試。

## 移植優先級

| 批次 | 域 / 特性 | 關鍵實體與能力 | 複雜度 | 狀態 |
| --- | --- | --- | --- | --- |
| 1 | **area + marker** | `area`、`marker` 實體；CRUD + 軟刪除 + 樂觀鎖；`SafeEntityTrait` 宏定型 | 中 | **已完成** — 作爲參考樣板 |
| 2 | **icon / item / tag 系列** | `icon`、`icon_type`、`item`、`item_type`、`item_common`、`tag`、`tag_type`；含 copy/join/move_type、`specialFlag` 過濾 | 中高 — 實體多、關聯複雜 | **已完成**（`item_doc` 等由 api_db 測試覆蓋） |
| 3 | **notice / history（route 除外）** | `notice`（validity 排序規則）、`history`。Java 的 `route` 域**有意不移植**：`route` 公共模型留在 `models/common/` 以保持 schema 對齊，但 `/api/route` 端點不提供 | 低中 — 結構相對獨立 | **已完成** |
| 4 | **打點審批流 + 評分** | `punctuate`、`punctuate_audit`（pass/reject/delete，含角色校驗與事務化晉升）、`score`（data/generate，字段級加權） | 高 — 狀態機 + 生成邏輯 | **打點審批流已棄用**（暫存表 `marker_punctuate` 隨 schema 保留）；`score` 已完成 |
| 5 | **系統域** | `user`、`role`、`device`、`invitation`、`action_log`、`archive`（rename/delete_slot 已補齊） | 中 — 鑑權與權限耦合 | **已完成** — 登錄設備登記 + access_policy 校驗已接線 |
| 6 | **BinaryMD5 歸檔導出** | `item_doc`、`marker_doc`、`marker_link_doc` 的 bin/md5 端點；GZIP 壓縮 + 雙層緩存（moka 進程內 + Redis 二級，TTL 3600s） | 高 — 二進制協議還原 | **已完成** |
| 7 | **OAuth2 / JWKS** | `oauth` 路由（password / QQ / client_credentials）、`/.well-known/jwks.json`、access_policy 檢查、scope 映射 | 高 — 安全敏感 | **已完成** — RS256 簽名與 RSA JWKS；**JWK 輪換**經 `JWT_RSA_VERIFY_KEYS` 實現（歷史公鑰保持可驗證並隨 JWKS 發佈；由 `tests/rust/tests/jwks_rotation_test.rs` 覆蓋）；HS256 模式下 JWKS 返回空 key set（不泄露 HMAC 密鑰） |

## 當前狀態

- 全部七個批次主體已落地，五層貫通（實體 → DTO → 業務 → 路由 → 測試）。
  真庫業務斷言分佈在 `api_db_test.rs`、`write_validation_test.rs`、
  `write_integrity_db_test.rs`、`redis_cache_db_test.rs`、`user_db_test.rs` 與
  `oauth_client_db_test.rs` 與 `system_contract_db_test.rs`（CI `DB integration`
  job 攜帶
  `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 執行，連不上 Postgres / Redis 時直接失敗
  fail-closed），另加本地全棧含 MinIO 執行的 `res_db_test.rs`：覆蓋 area
  增刪查與事務化級聯刪除、寫路徑局部更新 / 校驗 / 樂觀鎖、`item_doc` /
  `marker_doc` / `icon_doc` / `marker_link` 連線圖 / `score`、`item_common`
  刪除、OAuth 客戶端 / 策略 / 裝置 / QQ 登入、JWKS、快取穩定與刷新。
  （打點審批流已棄用，`punctuate`/`punctuate_audit` 路由與模型已移除。）

- `SafeEntityTrait` + `impl_safe_operation!` 宏穩定，新域套用模板即可。

## 已知差距（與 Java 的剩餘差異）

- HS256 模式下 JWKS 為空 key set（簽名密鑰不對外公佈）；JWK 輪換僅 RS256 模式提供（見批次 7，覆蓋於 `tests/rust/tests/jwks_rotation_test.rs`）。
- **有意不移植**（對齊套件會把它們列為差異，因為 Java 側有應答）：
  `/api/route` 端點（實體保留以維持 schema 對齊）、`/api/punctuate` 與
  `/api/punctuate_audit`（審批流已棄用，暫存表保留）、`/v3/api-docs`。
- **Java 在套件覆蓋的部分端點上直接返回 HTTP 500**（2026-12-02 在執行中的
  Java 棧實測，響應體是 Spring Boot 預設錯誤體
  `{error,message,path,status,timestamp}`）：空體或全 null 欄位的
  `POST /api/area/get/list`、`POST /api/marker/get/page`（Mapper SQL 缺一個
  `and`）、`POST /api/item/get/list_byid` 傳 `[]`、`POST /system/invitation/list`、
  `POST /system/action_log/list`、`GET /api/res/get`、`/api/jwk/...` 以及負數
  id 的 `/api/marker/get/list_byid`。這些是 Java 自身的缺陷，本倉庫按文件化的
  成功 / 業務錯誤形態應答；因此這些用例仍列在差異裡，但基線是失敗的 Java 側，
  不是 Rust 回歸。
- 資料庫 schema 與真實庫的偏差待資料驗證（`marker_linkage` 空值列、

`sys_user_archive` 結構綁定等）。

- 文件翻譯：`docs/` 僅保留 en / zh-Hans / zh-Hant 三種語言並同步維護。

## 2026-10 對齊波次（Java 凍結倉 + map_register_v3 最新前端）

對照 Java `dev-single`（2026-09 凍結）與 `map_register_v3` `origin/dev`
（2026-09-23，alova + 靜態 protobuf 解碼器）逐端點復審後補齊的差異（詳見
zh-Hans 版逐條記錄）：

- `GET /api/marker_doc/list_markers`：全量點位導出（GZIP 的

`MarkerVoList` protobuf + creator/updater 使用者小表）。

- `GET /api/res/get` 與 `PUT /api/res/upload/image`：去重上傳契約

（物件鍵 = 客戶端 filePath，重複上傳顯式報錯）。

- `DELETE /api/cache/icon`：補齊 Java `CacheController` 契約；

`iconTag` 舊通道保留。

- icon 域 VO `name` → `tag` 並補齊全欄位。
- `POST /api/marker/get/list_byid` 接受雙形態請求體。
- 信封補齊：`users` 全欄位、item/icon 列表接入、分頁補 `size`。
- oauth token 補 GET 方法與 urlencoded body 通道。
- 邀請碼查詢返回精簡 VO；`HistoryOperationType` 補 IconTag=5；

marker 新增請求欄位放寬為 serde 缺省。

## 2026-10 第二波（遺留項落實）

- **history 寫路徑補齊**：marker 更新/刪除/tweak 與 item 更新/刪除現在

落 history 行（記錄**變更前**狀態的 camelCase DTO JSON，含 md5）。

- **score 生成對齊 Java 演算法**：相鄰歷史對差分（fields 按欄位計次、

chars 按 `markerTitle`/content 的 Levenshtein 距離）、首尾比對條目合成、
記帳歸屬「前一條建立者 × Asia/Shanghai 日桶」。

- **圖片直鏈統一改寫**：`ICON_PROXY_BASE` 現對 icon 響應、res 的

`fileUrl` 與 `tag_doc` 一併生效。

- **`item_type` 更新請求** hiddenFlag 放寬為 serde 缺省。
- **WS 契約更新**：確認最新前端已遷 socket.io；遷移前本地樹的

`?token=` 補丁在前端倉 `fix/ws-token-query` 分支。

- **WS 遷移決策落地**：後端經 `socketioxide` 提供 Socket.IO 兼容通道，
  契約與鑑權規則見 ws-frontend-contract 決策。

- **WS 上下文路徑對齊**：Socket.IO 通道預設改掛 Java 的上下文路徑 `/ws`
  （`WS_SOCKETIO_PATH` 預設值，2026-11-29 前為 `/socket.io`），與裸端點
  `GET /ws/{userId}` 按請求分流；鑑權不放寬，Java 匿名可連仍是有意偏離。
  見 ws-frontend-contract 2026-11-29 節。

## 2026-11 寫入路徑校驗對齊（前端一致性報告）

前端一致性報告（2026-11-13，針對線上 Rust 構建的 130 個場景）指出寫入 /
業務路徑會把 Java 後端接受的請求拒絕或答錯。本輪對照凍結的 Java
`dev-single`（Jackson 2.12 請求語義）逐項補齊：

- **請求體按 Jackson 語義解析**（area / marker / `marker_link` / device /
  invitation / score 域）：欄位缺省與顯式 `null` 等價，未知欄位忽略，數字
  字串按數值強制轉換（`"5"` → 5，空串 / `"null"` → null，浮點截斷取整）。
  只有 Jackson 同樣拒絕的形態才在反序列化階段失敗。助手函數位於
  `_utils::models::marker::jackson`。

- **Java 業務校驗與原文案一併移植**（`DomainError::Business`，即 HTTP 200 +
  信封；介面返回的文案與 Java 逐字一致，以下保留 Java 原文的簡體字）：
  area 的 `父节点不能为空` / `指定的父节点无效` / `地区名称不能为空` /
  `地区代码不能为空` / `地区不存在`；`marker_link` 的 `无效的关联节点ID`
  （端點缺省 / null / ≤ 0）/ `不能将点位关联到自身` / `关联数据不可为空`；
  device 的 `用户ID不能为空`；invitation 的 `邀请码不能为空` / `用户名不能为空` /
  `错误的邀请码，请重试`；score 的 `无效的时间范围` / `无效的时间颗粒度`。

- **`POST /api/area/get/list`** 對齊 Java `listArea`：`isTraverse=true` 自
  `parentId`（缺省 `-1`）逐層遍歷後代，每層都套用調用者的可見性過濾；
  `isTraverse=false` 只取 `parentId`（缺省 `-1`）的直接子級；兩者都按
  `sortIndex` 降序（穩定排序）。掛在不存在父級上的孤兒地區、不可見地區的
  整棵子樹因此不再出現在列表裡。`isTraverse` 缺省保留舊行為（返回全部可見
  地區），不複製 Java 的 NPE 500。

- **`users` 字典**：`POST /api/area/get/{id}` 與 `POST /api/area/get/list`
  帶建立人 + 更新人（Java `UserAppenderService`）。

- **`POST /api/area/update`**：請求體未攜帶的欄位保持庫中原值（Java
  `BeanUtils.copyNotNull`），不再被預設值 0 覆蓋；`version` 可選。把地區挪到
  另一個父級時，舊父級的 `isFinal` 改按**挪動之前**的子級數量重算（Java
  `recalculateAreaIsFinal(parentId, true)`）：唯一子級被挪走的舊父級會重新
  變成末端——此前它會永遠停留在非末端。

- **`PUT /api/area/add`**：把公共物品（`item_area_public`）複製進新地區
  （Java `createArea`）；與 Java 一致，複製品是不帶類型關聯的新物品行。

- **`PUT /api/marker/single`**：`markerCreatorId` 恆寫當前登入使用者（Java
  2026-08-13 修復），請求值被忽略。**`POST /api/marker/single`**：未攜帶的
  `markerTitle` / `position` / `hiddenFlag` / `picture` / `pictureCreatorId`
  保持原值；`itemList` 缺省 / null
  不動現有關聯（Java `saveMarkers`，顯式列表含 `[]` 才全量替換）；`id` 缺省
  返回 `该点位已更新，请重新提交`，不再是 422。history 行、點位行與物品關聯
  在同一事務內提交（Java `@Transactional`），被樂觀鎖拒絕的更新不會留下
  history；tweak 端點同理。

- **ID 列表**（`areaIdList` / `itemIdList` / `typeIdList` / `markerIdList`、
  `list_byid` 的裸陣列、`marker_link/delete` 的 ids）接受數字字串，列表內的
  null 元素跳過。

- **`POST /system/device/list`**：`userId` 必填；`deviceId` / `ipv4` 與 Java
  一致為模糊匹配（`LIKE`）。**`POST /system/device/update`**：`id` 缺省或
  設備不存在返回 `data:false`；`status` 可選。

- **`POST /system/invitation/info`**：先校驗 `code` 再校驗 `username`；邀請碼
  存在但屬於其他使用者名時返回 `data:null`。`/update` 的 `roleId` 缺省落
  VISITOR、`remark` 缺省落空串、`accessPolicy` 缺省落空列表；
  `DELETE /system/invitation/{id}` 冪等（恆 `data:true`）。

- **`POST /api/score/data` 與 `/generate`**：查詢範圍對齊到 +08:00 日曆日
  （Java `calculateSpan`），首尾兩個不完整日不再被丟棄。

有意不複製（Java 的缺陷或崩潰）：`isTraverse` 缺省、點位 `id` 缺省、點位
`itemList` 缺省、地區不存在時的更新 / 刪除——Java 均為 NPE 500；地區名過長時
返回 200 + `请求失败` 而非 500。

2026-12-02 起有意偏離：`DELETE /api/icon/delete/{iconId}` 拒絕刪除仍被引用的
圖示——未刪除的物品 / 物品分類 / 地區裡任一 `icon_id` 指向它時，返回 HTTP 200 +
`该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）`（按此固定順序只列非零
的類別），不做任何寫入；引用全部軟刪後才允許刪除。`icon_type_link` 是圖示自身
的分類歸屬，隨圖示一起軟刪；遺留 `tag` 表是圖示的舊目錄項，不參與判定。Java 的
`deleteIcon` 不校驗引用（其級聯還誤按 `icon_type_link.id` 刪除），刪除後物品 /
分類 / 地區留下懸空 `iconId`，而圖示文件只含未刪除的圖示，受影響條目在客戶端
拿不到圖示定義。此前本文檔把它寫成「有意偏離」，實際從未有過該守衛（2026-12-01
核實並更正，2026-12-02 經確認補實現）。這是對齊套件 `invariant.icon.dangling-ref`
與 `cross-entity.test.ts` 對應用例上的有意差異，需在前端側登記豁免。

~~本輪之後仍未閉合的跟進項：地區更新不校驗客戶端 `version`~~ ——2026-12-09
閉合：`POST /api/area/update` 現按客戶端 `version` 條件更新，過期返回
`data:false`（見下方 2026-12-09 波次）。

### 2026-12-02 全量重放確認的其餘刻意偏差

同日以對齊套件全量重放（151 條用例採集 181 個觀測快照，雙端各自 151/151 通過）
復核後，以下差異是**有意保留**的 Rust 行為，不是待修缺陷；前端側需按 PLAN.md
的口徑登記豁免：

- **access token 有效期 15 天**（`EXPIRED_APPEND_DURATION`）：Java
  `JwtAccessToken` 固定 30 分鐘（`expires_in: 1800`）。`expires_in` 與 JWT `exp`
  因此與 Java 不同；前端不得依賴 30 分鐘這一具體數值。
- **refresh 輪換吊銷舊 access token**：Redis 可達時刷新以 `GETDEL` 原子輪換，
  舊 refresh 立即作廢、配對的舊 access 同時吊銷。Java 刷新後舊 access 仍有效
  （對齊場景 `auth.protected.valid-token` 上 Java 200 / Rust 401）。前端必須在
  刷新成功後替換本地 access token。
- **響應不帶網關會話 cookie**：Java 的公開入口是 Spring Cloud Gateway，令牌響應
  會被網關追加 `Set-Cookie: KSP-Sign=…` / `KSP-Payload=uid=…&exp=…`（網關側
  登錄票據，用於後續請求的會話粘滯）；Rust 是直接暴露的後端、無狀態 JWT，不寫
  這類 cookie（登錄 / 刷新 / 前端登錄用例上的 `set-cookie` 差異）。前端不使用
  這兩個 cookie。
- **`/.well-known/jwks.json` 可直接取到**：Java api-core 自身實現了
  `JwkController`（直連 13081 返回 200），但網關 13080 未路由該路徑，公開入口
  因此 404；Rust 在公開入口直接返回 key set。這是審計與網關退出後的必備端點。
- **`list_byid` 接受裸數組與空數組**：`/api/marker/get/list_byid` 的 Java 簽名只收
  `MarkerSearchVo` 對象（裸 `[]` 反序列化失敗 → 400），`/api/item/get/list_byid`
  的 Java 簽名只收 `List<Long>`（空數組進 MyBatis `IN ()` → 500）；Rust 兩種形態
  都接受，空數組返回 200 + 空列表。兩個後端對非空數組的語義一致，前端無需依賴
  這兩個錯誤碼。
- **`WWW-Authenticate` 文案固定**：無效令牌的挑戰固定為
  `Bearer error="invalid_token", error_description="Invalid or expired token", …`，
  不回顯 Java 的解碼異常細節（`Missing dot delimiter(s)` 等）。

同一輪重放裡，以下差異**不修**（Java 自身缺陷/崩潰，見上文「有意不複製」）：
26 個 Java 500 崩潰場景、`/api/route/**` 與 `/api/punctuate/**` 兩個未移植域
（Rust 404）。其餘差異為運行期隨機 id / runId 前綴與比對噪聲。

### 2026-12-08 二進位檔案複核補充的兩條基線缺陷

同日對 `marker_doc` / `item_doc` 兩個檔案域做逐位元組複核時，確認 Java 側有兩處
**自身不確定 / 自身陳舊**的行為，Rust 不複刻：

- **`list_markers` 的 `itemList` 順序在 Java 側不確定**。`MarkerDaoImpl`
  有兩個 itemList 生產路徑：`refreshMarkerBinaryList` 經 `getMarkerVoGroups`
  顯式 `.sorted(comparingLong(itemId))`；而 `list_markers` / `list_byid` 經
  `listMarkerById` **完全不排序**，`generateMarkerItemInfo` 用
  `parallelStream().compute(...)` 往 `ConcurrentHashMap` 累積，順序隨執行緒
  排程變化。實測同一份資料 Java 對 marker 120 回傳 `[2509, 119]`，而庫內按
  `marker_item_link.id` 是 `[119, 2509]`（反序）。Rust 固定按關聯列主鍵升序
  輸出，保證自身位元組可重現；不能也不應去對齊一個未定義順序。前端
  `ArchiveSelector` 取 `itemList[0].itemId` 推斷存檔縮圖地區，該取值在
  Java 側本就不穩定，屬於基線缺陷。
- **Java 的 `item_doc` / `marker_doc` 檔案靜默丟棄 BETA 分組**。Java 把每個
  `hidden_flag` 分組切頁的入口是 `CacheSplitterEnum.findSplitter(hiddenFlag)`，
  按**列舉名**匹配分片器：`HiddenFlagEnum` 的取值是
  `NORMAL/INVISIBLE/BETA/EASTER_EGG`，而 `CacheSplitterEnum` 只宣告了
  `NORMAL/INVISIBLE/TEST/EASTER_EGG`（`ItemCacheSplitter.splitTest` /
  `MarkerCacheSplitter.splitTest` 只在位置上對應 flag 2，名稱對不上）。
  `refreshItemBinaryList` / `refreshMarkerBinaryList` 在 `findSplitter` 返回
  null 時跳過該組，BETA 分頁因此永遠寫不進 Caffeine、也不出現在 md5 清單裏
  ——同一份資料實測 Java `item_doc` 只有 3,845 筆，而庫內活資料 4,115 筆，
  缺的正是 270 筆的 BETA 組。Rust 按 flag id 鍵控分頁並匯出 BETA 分頁
  （按呼叫者角色的可見性過濾下發：僅 ADMIN 與 MAP_BETA 可見，對應 Java
  `RoleEnum.userDataLevel` 的同一受眾設計），因此**分頁數與筆數合理地
  不同**。這是 Java 側未修復的缺陷；比對檔案內容時仍須先對齊兩側的資料
  快照時點。（本文件早先把這一差距誤歸因爲「Java 快取是行程啓動時的快照」
  ——不成立：Caffeine 陳舊同樣會讓筆數變少，但缺的分組來自分片器名稱缺口，
  2026-12-09 已在 Java 原始碼中核實。）
- **檔案分頁 MD5 不可跨實作重用**。即使欄位順序已按 fastjson2 的字母序輸出，
  兩端位元組流仍有三處已知差異：

  - **null 處理不同**。Java 的檔案統一經
    `JSON.toJSONString(..., JsonUtils.defaultWriteFeatures)` 序列化，該特性集
    沒有 `WriteNulls`，null 欄位的鍵**整個從 JSON 裏省略**；Rust 的
    `serialize_compress_md5`（serde）則顯式輸出鍵和 `null`。對 JS 消費方來說
    唯一的區別在解構預設值上：`undefined`（Java）會取預設值，`null`（Rust）
    不會。Rust 目前保留顯式 null 形態——這是已知差異，不是一致。
  - Java `ItemVo.createTime` / `updateTime` 是 `String`（歷史列偶有數字）。
  - GZIP 實作與壓縮等級也不同。

  Rust 的 MD5 只保證同一實作內穩定；前端快取鍵不得跨後端重用一個檔案 MD5。

> 2026-12-08 的修復把 `marker_doc` 的可見性口徑收斂到與 JSON 端點同一份
> `valid_marker_ids_query`（補 `marker_item_link` / `item` / `area` 三表軟刪
> 與 `area.hidden_flag`），修復後 `list_markers` 的點位集合與 Java 完全一致
> （101,920 = 101,920，解碼後位元組數同為 24,139,153）。

## 2026-11 信封對齊波次（Java → Rust 雙環境比對）

以 2026-11-13 的 Java → Rust 雙環境比對報告為輸入，對照 Java 源碼逐端點

復核響應信封、`users` 字典與列表 `data` 形態後補齊的差異（信封契約詳見

[API 參考概覽](./api-reference.md#響應信封)）：

- **成功 `message`**：`CommonResponse` 成功信封的 `message` 由空串改為

Java `Codes.SUCCESS` 的固定文案「成功」；錯誤信封沿用各自的業務文案。

- **`users` 取數口徑**：統一為 Java `UserAppenderService` —— 當前返回

記錄的**建立者 ∪ 最後編輯者**（此前多數端點只取建立者，公告列表取的是

過濾後的全集），且不再過濾軟刪用戶（Java `selectUserWithDelete`）。

新接入 `POST /api/icon/get/single/{iconId}` 與 `POST /api/icon_type/get/list`。

- **列表預設分頁**：無參請求統一為第 1 頁 10 條（Java `PageSearchDto`）。

此前 `POST /api/icon/get/list` 在分頁參數缺省時返回全量圖標卻標

`size: 10`，`POST /api/history/get/list` 預設取 20 條。

- **隱式排序**：Java 沒有 ORDER BY 的查詢（history、icon、`icon_type`、

公告）不再附加 Rust 自擬的排序，無參請求取到的行集與 Java 一致；
`POST /api/item/get/list` 補上 Java 的 `ORDER BY …, id ASC` 穩定鍵，
`POST /api/item/get/list_byid` 按 `sortIndex` 倒序。公告列表實現 Java 的

多鍵比較器排序（此前恆按 `sortIndex` 倒序並忽略請求的 `sort`），並修正

`channels: []`、`getValid: false`、空白 `title` 的過濾語義。

- **`typeIdList` 過濾**：`POST /api/item/get/list` 在 `typeIdList: []`（前端

未選類型時的預設請求）時返回空頁；Java 此時仍與 `item_type_link` 聯表並

要求關聯未刪除。現為：缺省不過濾、`[]` 取至少有一條有效類型關聯的物品、

非空按類型過濾（命中集為空仍是空頁）；圖標列表的空列表同 Java 視為

不過濾。契約見 [API 參考概覽](./api-reference.md#列表過濾的-typeidlist)。

- **元素欄位集**：去掉 Java VO 沒有的 `delFlag`（history、`icon_type`）與

`iconTag`（item）；`countSplit` 恆為 `{}`，物品列表的 `count` 無關聯時

為 0；用戶列表與邀請列表記錄補齊 Java `SysUserVo` / `SysUserInvitationVo`

的全欄位（`version` / `updaterId` / `updateTime`）；
`POST /api/item_common/get/list` 的記錄改為 Java

`ItemAreaPublicVo`（`id` 是關聯行 ID，不再是物品 ID）。

- **角色列表**：`GET /system/role/list` 的 `sort` 恆為 `null`（Java

`CglibUtil.copy` 不拷貝 `int → Integer` 的屬性），測試打點員的 `code` 由

`MAP_NEIGUI` 改為 Java `RoleEnum.MAP_BETA`（前端 `RoleTypeEnum` 按此

查權限掩碼表）。

本波次未處理、留待跟進：各分頁域 200 條的 `size` 上限會截斷前端按 500 條/頁
發起的全量同步（Java 無上限）；邀請列表的 `code` / `username` 在 Java 側是模糊
匹配；公告的 `transformer`（HTML → Unity 富文本）尚未實現。（`item_type` /
`area` 列表的 `users` 字典與用戶列表的 `username` 模糊搜尋已補齊。）

## 2026-12-01 業務層線協議對齊波次

- **邀請碼標量強轉與消費校驗順序**：`Invitation*Request` 字串欄位經
  `jackson::optional_string` 相容 JSON 數字與布林強轉（對齊 Jackson 2.12）；
  `POST /system/invitation/consume` 改為先校驗 `username` 空白、再校驗 `code`
  空白、再做 `validateInviteCode` 格式校驗、最後按 `(code, username)` 命中邀請
  記錄，文案與順序與 Java 一致。
- **邀請碼格式**：產生與校驗對齊 Java `SysUserInvitationDaoImpl`——
  `sign1-sign2-uuid`，`sign1` 為 `"site." + uuid` 的 sha256、`sign2` 為
  `uuid + ".yuanshen"` 的 md5，各自截短；兩個後端共用一張邀請表，任一側簽發的
  碼都能通過另一側的校驗。`POST /system/invitation/update` 建立邀請時不採納
  請求裡的 `code`、一律簽發新碼，與 Java 以新實體落庫的行為一致；`code` 只有
  剛好屬於被編輯的 `(code, username)` 行時才保留（本倉庫原先原樣存入呼叫方
  給的 code，留空時簽發 12 位 hex 碼）。`POST /system/invitation/info`
  對非簽名格式的碼返回 `错误的邀请码，请重试`（原先只要庫裡有就接受），格式正確
  但 `(code, username)` 未命中時返回 `data:null`（原先另行查庫判斷碼是否存在）。
  `consume` 建出的使用者改為沿用邀請上的 `remark` 與 `accessPolicy`（未設定或
  JSON `null` 存 `[]`）、空白 `nickname` 存空字串、邀請無角色時回落 VISITOR
  （對齊 Java `consumeInvitation`）。
- **用戶註冊（`/system/user/register/qq` 與 `/system/user/register`）**：缺省或
  `null` 的 `username` / `password` 進入業務層按 Java 文案返回 HTTP 200 錯誤；
  `register/qq` 補齊 Java 校驗鏈（空白校驗 → 純 ASCII `[1-9]\d{4,10}` 格式 →
  查重 → GBK 解碼的騰訊 QQ 頭像介面核驗 → 以 `username = qq`、拉取的 `nickname`、
  `q1.qlogo.cn` 頭像與 `MAP_USER` 角色落庫，忽略請求中的 `logo`/`remark`/
  `accessPolicy`）。註：騰訊頭像介面目前返回 `need login`，因此 Java 與 Rust
  兩側的 QQ 註冊當前均會在第 4 步被拒。刻意保留的 Rust 安全加固：每 IP 限流
  （最先執行）與 `ensure_password_policy`（≥ 8 字元，置於 Java 空白/格式校驗之後）。
- **`POST /api/marker/get/list_byid`**：補齊 Java `MarkerMapper.xml` 的
  `valid_id_list` 聯表過濾，僅返回至少關聯一條未刪且可見 `item` 與未刪且可見
  `area` 的點位。
- **`POST /api/marker/get/page`**：補上同一份 `valid_id_list` 過濾（Java
  `selectPageFilterByHiddenFlag`），物品全部不可見的點位不再出現在分頁裡。
  Java 該介面本身返回 HTTP 500（2026-11-13 報告實測；其 Mapper 把
  `${ew.customSqlSegment}` 與 `marker.hidden_flag` 直接拼接、缺 `and`），
  沒有可用的 Java 基線可比——過濾條件按該 SQL 的語義實現，分頁介面保持可用。
- **`marker_linkage.link_action`**：協議與儲存改為可空自由字串（`Option<String>`），
  未知值（如 `"LINE"`）無損讀寫且不再 400；寫入對齊 Java
  `StrUtil.blankToDefault(linkAction, "")`——缺省、null 與純空白一律存空字串
  （不寫 NULL：本倉庫早期 `init_db` 建出的該欄是 NOT NULL），讀側仍容忍 NULL；
  構圖邏輯按 Java 跳過未知/空白/空值。
- **`*BinaryPurged` 尾沿防抖與快取事件**：`ws_broadcast_debounced` 改為 30s
  尾沿防抖（對齊 Java `DebounceExecutor`）；新增點位不再廣播
  `MarkerLinkageBinaryPurged`；不再廣播 Java 與前端都沒有的
  `IconTagBinaryPurged`——`DELETE /api/cache/iconTag`（`icon` 快取的別名）
  與本倉庫遺留的 tag / `tag_type` 寫介面統一改廣播 `IconBinaryPurged`；
  `/api/cache/*` 的清除廣播同樣經去抖（Java `CacheController` 也是經
  `CacheService` 的去抖通道發出）。
- **OAuth token `message`**：`password` 與 `refresh_token` 授權在裝置/IP 策略
  未命中時返回 `"账户登录设备或IP存在波动，请注意账号安全"`，否則返回 `""`
  （對齊 Java `AuthorizationServerConfiguration`）。
- **`marker::do_delete` 歷史事務化**：刪除前快照與 `Deleted` 歷史列移入刪除事務內寫入。
- **回應 VO 欄位集逐一對齊 Java**：`AreaVO`、`ItemTypeVO`、`MarkerItemLinkVo`
  移除 Java VO 不存在的 `iconTag`（同步省去多餘的 `tag` 表全表掃描）；`MarkerVO`
  移除 `delFlag`；`MarkerLinkVO` 移除 `creatorId` 並補回可空 `extra`（無值時顯式
  輸出 `"extra": null`）。`marker_doc` JSON 歸檔頁、`marker_link_doc` 列表歸檔包
  以及點位歷史快照中的 `itemList` 同步消除多餘欄位並與 Java 對齊。
- **`POST /system/action_log/list`**：`SysActionLogVo` 補齊 `version` / `creatorId`
  / `updaterId` 並按 Java `SysActionLogController` 填充 `users` 字典；`action`
  改為自由字串（對齊 Java `SysActionLogSearchVo` / `SysActionLogVo`：請求
  參數支援標量強轉、空白值不過濾，回應原樣回傳庫內動作名，共享庫裡其它系統
  寫入的 `DSP_ISSUE` 等行不再解碼失敗），未知動作按等值查詢返回標準
  `PageListVo` 而非自造 `{note: ...}`；本倉庫的登入日誌寫入值固定為 `"LOGIN"`。
- **`POST /system/device/list`**：`SysUserDeviceVo` 補齊 `version` / `creatorId`
  / `updaterId` 與 6 鍵 `ipRegion`（對齊 Java `ClientUtils.Region`；設定可選
  環境變數 `IP2REGION_XDB_PATH` 時以純 Rust 查詢 ip2region v2 xdb，未設定或未命中
  時回退 Java 未知地區物件 `{isUnknown: true, country: "未知", ...}`）。
- **`POST /system/user/info/userList` 搜尋過濾**：`nickname` 與 `username` 統一改為
  轉義萬用字元的子字串 `LIKE '%...%'`（空白值不過濾），`roleIds: []` 與 `null` 均視為
  不過濾（對齊 Java `SysUserDao.searchPage`）。
- **`GET /api/res/get` 與 `PUT /api/res/upload/image`**：統一返回 `ResourceUploadVo`；
  未命中或未提供有效路徑時返回 `{"filePath": "", "fileUrl": ""}`（不再返回 `{}`）。

## 2026-12-09 寫路徑、檔案與積分對齊波次（第一波修復）

對照 Java 原始碼逐端點核實的契約修復，以及 Java 自身行為有誤時的刻意偏差。
每條寫清端點、Java 怎麼做（類別名 + 方法）、Rust 怎麼做、爲什麼。

### 寫路徑（area / icon / icon_type / item_type / item / item_common）

- **樂觀鎖策略**（`area/update`、`icon/update`、`item_type/update`、
  `icon_type/update`）：請求攜帶 `version` 時按客戶端版本做條件更新——
  `area/update` / `icon/update` 版本不符返回 `data:false` 且不寫庫（Java
  `AreaService.updateArea` / `IconService.updateIcon` 的
  `updateById(...) == 1`）。**未攜帶** `version` 時 Rust 沿用庫內當前版本
  做條件更新並自增（Java 的 `OptimisticLockerInnerInterceptor` 在實體
  version 爲 null 時不校驗也不遞增——只有 `icon/update` 會遇到新實體；其餘
  端點先查庫再 `copyNotNull`，實際本來就按庫內版本條件更新）。理由：並發
  寫入不能靜默互相丟更新。
- **`item_type/update` / `icon_type/update` 攜帶過期 `version`**：Java
  `ItemTypeService.updateItemType` / `IconTypeService.updateIconType` 忽略
  `updateById` 影響列數——不寫庫卻返回 `data:true`；Rust 拒寫並返回業務
  錯誤「数据已更新，请刷新后重试」（HTTP 200 + `errorStatus: 500`；不用
  403——前端對任何 401/403 都會登出）。
- **`item_type/update` / `icon_type/update` 未提交 `parentId`**：Java 的
  `!Objects.equals(entity.getParentId(), dto.getParentId())` 把「缺省」
  誤判爲變化，會把原父級錯誤地標成末端（`recalculate*IsFinal(parentId,
  true)`）；Rust 只在顯式提交了不同的 `parentId` 時才聯動新舊父級的
  `isFinal`。
- **`item/update/{editSame}`**（Java `ItemService.updateItem`）：
  - `typeIdList` 缺省或爲 `null`：Java `new HashSet<>(null)` 拋 NPE → 500；
    Rust 保持現有關聯不動。
  - `editSame == 1` 且自身物品已與同名集合重合：Java 的 `itemIds` 不去重——
    返回 `[id, id, …]`、重複寫 history、重複插 `item_type_link`；Rust 按
    出現順序去重。
  - 提交了庫裏不存在的 `id`：Java 不報錯（`selectList` 查不到就跳過）但
    返回值仍含該 id；Rust 同樣不報錯、返回值保留該 id，但類型關聯只對
    真實存在的物品寫。
  - `defaultCount`：Java `updateItem` 的 `.set(...)` 列表漏了這個欄位，
    編輯永不生效；Rust 提交了就更新。
  - Rust 的 `itemIds` 恰爲 `[自身 id] + 按請求裏新 name 查到的未刪除同名
    物品`，路由對 `editSame` 做嚴格 `== 1` 判定（Java 是
    `editSame.equals(1)`，`editSame = 2` 只改自身）。返回 `List<Long>` 的
    `allItemIds`（與 Java 及前端 `listItemById({ data: ids })` 一致）。
- **`icon/update` 版本過期**：Java 先改 `icon_type_link` 再發現版本不符
  返回 `false`——而返回 `false` 不觸發 `@Transactional` 回滾，分類關聯
  已被改掉；Rust 先比對版本，過期即不改圖標列與分類關聯，返回
  `data:false`。
- **`area/update` / `icon/update` 的 `id` 缺省或不存在**：Java `selectOne`
  返回 null 後 NPE → 500；Rust 返回業務錯誤「地区不存在」/ `Icon not
  found`。
- **`DELETE /api/area/{id}` 級聯刪除**：Java 的 `deleteMarkerAndItemInArea`
  誤把 `areaIdList` 傳給 `deleteBatchIds`（把地區 id 當物品 id 刪）；Rust
  按物品 id 軟刪，並且整條級聯（子樹地區、物品、點位關聯、獨佔點位、父級
  `isFinal` 重算）在同一事務裏提交（Java `deleteArea` 有 `@Transactional`；
  Rust 此前沒有事務）。
- **`item_type/add`** 新建節點恆爲末端（Java `addItemType.withIsFinal(true)`）；
  **`item_type/move/-1`** 可把子分類提升爲根分類（Java `moveItemType` 不要求
  目標存在）。
- **icon 標籤校驗（對齊修復，非偏差）**：`icon/add` 標籤不做 trim、空白報
  「图标标签不能为空」、查重包含已軟刪列（Java `getIcon(tagName, true)`）、
  文案「图标标签 [x]已存在」（無空格）；`icon/update` 查重只看未刪除的
  其它圖標（`getIcon(tagName, false)`）、文案「图标标签 [x] 已存在」（有
  空格）；`urlVariants` 缺省落 `{}`（Java
  `JsonUtils.merge(new HashMap<>(), …)`）。
- **局部更新語義（對齊 Java，契約更新）**：`icon/update`、
  `icon_type/update`、`item_type/update`、`item/update` 的業務欄位全部
  可空——缺省或 `null` 表示保持庫中原值（Java `BeanUtils.copyNotNull` /
  MyBatis-Plus `NOT_NULL` 策略）。
- **`item_common/delete/{itemId}`** 返回是否真的刪掉了一列（未刪除的關聯列
  `rows_affected == 1`）；重複刪除或不存在返回 `data:false`（與 Java
  `ItemCommonService.deleteCommonItem` 的 `delete(...) == 1` 一致）。
- **`icon_type/add` 缺省 `parentId`**（對齊修復）：Java
  `IconTypeService.addIconType` 對 null 的 id 與 null 的父級報
  「图标类型ID不允许与父ID相同，会造成自身父子」；Rust 原先靜默建出一個無名
  根分類。現在缺省與顯式 `null` 都返回該業務錯誤。
- **業務更新的 `update_time`**（缺陷修復）：每次 `update_safety` 寫入都會
  刷新 `update_time`，且只作用於未軟刪的列（`del_flag = false`），與
  MyBatis-Plus 的 `updateFill` 與邏輯刪除過濾一致。`Entity::update` 不會
  調用 `before_save` 鉤子，此前更新後 `update_time` 一直是建立時間；讀取之後
  被並發軟刪的列現在按樂觀鎖衝突「数据已更新，请刷新后重试」返回。

### 二進位檔案與積分

- `item_doc` / `marker_doc` 保留 BETA 分頁：Java 因 `CacheSplitterEnum` 的名稱
  缺口丟掉該分組（見上文 2026-12-08 節）；Rust 不復刻該缺陷。
- **`marker_doc` 分頁檔案**：點位按 id 升序；每個點位的 `itemList` 按 itemId
  升序（Java `getMarkerVoGroups` 顯式 `.sorted(comparingLong(itemId))`）；
  沒有有效物品關聯的點位不進檔案（Java 同樣過濾 `itemList` 爲空的點位）；
  `list_markers` 與差異快照的順序語義不變。
- **`item_doc`**：`typeIdList` 按 typeId 升序；`count` 只累加可被本組 flag
  覆蓋的桶（Java `getItemVoGroups`）。
- **`icon_doc`** 輸出 Java `IconVo` 的 11 個欄位（`version` / `id` /
  `creatorId` / `createTime` / `updaterId` / `updateTime` / `tag` /
  `typeIdList` / `url` / `urlVariants` / `description`），不再輸出遺留的
  `name`。
- **`marker_link` 連線圖**的關係 id 用確定且全域唯一的 `c{seq}`（原先每組從
  `c0` 重新編號，同組不同 action 的關聯在 `relRefs` 裏互相覆蓋）；Java 每條
  用隨機 UUID（`AccumulatorCache.newId()` → `IdUtil.fastSimpleUUID()`），
  Rust 改用確定性計數器，保證同一份資料多次匯出的 md5 穩定。
- **檔案列序確定**（缺陷修復）：`icon_doc`、`tag_doc`、`marker_link_doc`
  （列表與連線圖）以及 `marker_doc` 背後的連線查詢都按主鍵升序讀取，
  `marker_link` 的 `TRIGGER_ALL` / `TRIGGER_ANY` 快取按首次出現順序合併。
  不帶 `ORDER BY` 時列序取決於實體佈局，同一份資料的 md5 可能在兩個行程
  之間不同（Java 同樣沒有 `ORDER BY`，繼承同樣的實體順序）。
- **積分稽核欄位**（缺陷修復）：`score_stat.creator_id` / `updater_id` 記
  產生者（操作者），`user_id` 記貢獻者（Java
  `ScoreGeneratePunctuateHelper.getScoreData`）。Rust 原先把貢獻者寫進這
  三欄，貢獻者不是用戶（id 爲 `0`）時違反 `fk-score_stat-creator_id`。
- **score**：僅 `scope == "PUNCTUATE"` 時生成 / 查詢；其它 scope 生成不寫庫
  返回 `ok`、查詢返回空陣列（與 Java `ScoreGenerateService` /
  `ScoreDataService` 一致）。`score/data` 每列附帶 6 欄位的
  `SysUserSmallVo`（`username` / `nickname` / `qq` / `phone` / `logo` /
  `remark`），包含已軟刪用戶（Java `UserAppenderService` /
  `selectUserWithDelete` 口徑）；用戶不存在時 6 欄位全爲 `null`。
- **檔案 md5 的口徑**：欄位按 key 字母序序列化、null 鍵顯式輸出（Java
  省略 null 鍵——見上文 2026-12-08 節）；md5 **只在同一實作內穩定**，
  不能跨實作當快取鍵。

### 執行與測試

- **`DB_HOST` / `REDIS_HOST` 預設值從 `localhost` 改爲 `127.0.0.1`**：
  Windows 上 `localhost` 先解析成 `::1`，Docker Desktop 發布的埠常常只
  監聽 IPv4，連線會掛到逾時而不是回退。MinIO 的預設位址不變（HTTP 客戶端
  自行在位址族之間回退）。
- **真庫測試門控**：
  - `GCS_TEST_DB` 未設定時真庫測試跳過；**設定後連不上 Postgres 直接
    失敗**（不再靜默算通過）；
  - 新增 `GCS_TEST_REDIS`：設定後 Redis 缺失 / 不可達 / PING 失敗同樣直接
    失敗；未設定時降級並列印提示；
  - `res_db` 需要 MinIO；CI 的 `DB integration` job 不跑它；
  - CI 的 `DB integration` job 現在帶 `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 並
    顯式設定 `DB_HOST` / `REDIS_HOST`，只跑 `user_db`、`api_db`、
    `redis_cache_db`、`write_integrity_db`、`write_validation`、
    `oauth_client_db`、`system_contract_db` 七個二進位目標；
  - 本地並行跑多個工作區時，每個 runner 必須用獨佔的 `DB_SCHEMA`（這些
    測試會刪並重建所設定 schema 裏的表）**和獨佔的 Redis 實例**：後端把
    檔案結果快取在 Redis 的 1 號庫（庫號在 `packages/database/src/lib.rs`
    裏寫死，沒有環境變數可改），鍵形如 `binmd5:result:{epoch}:…`；不同
    schema 共用一個 Redis 會互相讀到對方的檔案分頁，造成假失敗或假通過；
  - Windows 上跑真庫測試同樣要能連上 IPv4 回環位址（預設主機已是
    `127.0.0.1`；若顯式設定請用 `127.0.0.1` 而不是 `localhost`）。
- **繫結寬度（貢獻者規則）**：sqlx 按連線、按 SQL 文字快取預編譯語句，
  命中後不再核對參數型別。因此同一句 SQL 的不同呼叫點必須繫結相同寬度：
  裸字面量 `-1` 是 `int4`，`i64` 的 id 是 `int8`，在某條連線上先執行的那種
  寬度會讓之後另一種寬度的呼叫一直失敗（"incorrect binary data format in
  bind parameter N"），直到連線池回收該連線。`icon_type` / `item_type` /
  `tag_type` 的根分類列表與它們的修改正好是這樣一對（表現爲間歇性 500）。
  規則：與欄位比較的整數必須帶該欄位的 Rust 型別（`-1i64`、`0i32`）。
  `source_guard` 測試解析整個工作區並拒絕裸字面量或寬度不符的字面量；
  `write_integrity_db` 在單條實體連線上釘住該故障。

## 2026-12-09 鑑權與系統域對齊波次

- **公告富文字轉換器 `transformer: "Unity"` 未實裝**：Java 的
  `H2UnityTransformer`（jsoup 白名單清洗 + 標籤映射的完整管線，
  `helper/transformer/` 下 20 個檔案）會把 HTML 轉成 Unity 富文字；Rust 在
  轉換器未知**以及** `Unity` 時都原樣返回內容——「未知轉換器內容不變」與
  Java `HtmlTransformerEnum.find` 未命中的行爲一致，但 `Unity` 這條路徑
  兩端輸出不同（Java 返回轉換後文字，Rust 返回原始 HTML）。仍列爲待跟進
  （見上文 2026-11 信封波次的留待跟進清單）。
- **公告 `add` 缺 `title`** 寫空字串；Java 插入 NULL，隨後列表按 title 排序
  （`String.CASE_INSENSITIVE_ORDER`）時 NPE。
- **`POST /system/archive/save/{slot}`** 對不存在的槽位會建立（Java
  `saveArchive` 對 null 實體 NPE → 500）。
- **`restore` 對缺失槽位**報「存档为空，无历史存档」（Java
  `restoreArchive` 該路徑 NPE → 500）。
- **`update_safety_strict` 樂觀鎖衝突返回業務錯誤「数据已更新，请刷新后
  重试」**——Java 側對應行爲是 `data:false`（area / icon update 攜帶過期
  客戶端版本時）或不寫庫卻返回 `data:true`（`item_type` / `icon_type`）。第一波
  寫路徑條目裏 Java 本身返回 `data:false` 的場景（area / icon 攜帶客戶端
  version）保持 Java 口徑；其餘衝突路徑（未攜帶 version、`item_type` /
  `icon_type` 的全部過期）走該業務錯誤。
- **公告有效期欄位解析失敗時回落爲 `now`**（Java Jackson 給 400）；既有
  行爲，登記備查。
- **閘道配置漂移與公告寫權限**：倉庫裏的 Java `bootstrap.yml` 沒有
  `/api/notice/**` → MAP_MANAGER 的條目，線上 Nacos 配置有；Rust 按**線上
  配置**把公告增刪改放行給 MAP_MANAGER（`ExtractManager`）。以線上配置爲
  準。
- **訪客門檻（`ExtractMapUser`）**：`/system/role/list`、
  `/system/user/info/**`、`/system/user/update`、
  `/system/user/update_password`、`/system/archive/**`、
  `/api/history/get/**` 現在對 VISITOR（角色 5）與匿名（`client_credentials`）
  權杖返回空體 403（對齊 Java 閘道 `SecurityFilter` 的 sort 比較）；函式層
  的 `require_non_anonymous` 保留作縱深防禦。**前端影響**：前端對任何
  401/403 都會登出——角色 5 的登入用戶存取這些路徑會被登出，Java 行爲
  相同。
- **`POST /system/user/info/userList` 收緊到 MAP_MANAGER**：Java 閘道對任何
  登入用戶開放（返回全體用戶的手機 / QQ / 備註）；Rust 收緊——更安全的
  有意收緊，在此補登記。
- **`GET /system/user/info/{id}`**：非本人且角色低於 MAP_MANAGER → 業務
  錯誤「权限不足，无法查看其他用户信息」（HTTP 200 + `errorStatus: 500`，
  不是 403、不觸發登出；對齊 Java `SysUserController.getUserInfo`）；用戶
  不存在 → 「用户不存在」（Java `SysUserDao.getUserNotNull` 文案）；通過
  校驗後返回完整 12 欄位 `SysUserVo`（含 `version` / `updaterId` /
  `updateTime` / `qq` / `phone` / `accessPolicy`），控制器層不再做欄位
  脫敏。
- **`POST /system/user/update` 改他人資料** → 業務錯誤「权限不足，无法更新
  其他用户信息」（不再是真實 403）；**`POST /system/user/update_password`
  改他人密碼** → 「无法更改其他用户的密码！」且**沒有 Admin 例外**（Java
  同樣沒有例外；管理員改密走 `update_password_by_admin`）。
- **用戶寫路徑文案對齊 Java**（`SysUserDao.getUserNotNull`、
  `SysUserService.updatePassword`）：更新、改密、管理員重設時目標用戶不存在
  都報「用户不存在」（此前是 "User not found"）；舊密碼錯誤按業務錯誤報
  「密码错误」（此前是真實 400）；`update_password` 先判「他人」規則再做
  密碼強度檢查，與 `SysUserController.updatePassword` 的判定順序一致。
- **公告寫語義**（對齊 `NoticeService`）：`add` / `update` 的 `channel`
  缺省 / null / 空列表都報「公告频道不能为空」（業務錯誤，不是 400）；
  `update` 是部分更新（缺省或 `null` 的 `title` / `content` / `sortIndex`
  保持原值，而 `validTimeStart` / `validTimeEnd` 始終顯式寫入、缺省或傳
  `null` 均清空——Java 唯二顯式 `.set` 的欄）；`update` 寫 `updaterId`
  爲當前操作者（Java `Notice.updaterId` 帶 `fill = INSERT_UPDATE`）；刪除或
  更新不存在的公告返回 `data:false` 而不是報錯（Java `1 == mapper 結果`）；
  列表 `transformer` 是自由字串，未知取值忽略；列表裏公告 `createTime`
  恆爲 `null`（Java 的 `NoticeDto` 沒有這個欄位）。請求裏的 `version` 按
  Java `OptimisticLockerInnerInterceptor` 的語義參與：與庫中版本不同返回
  `data:false` 且不寫庫（前端回傳整個 `NoticeVo`）；不帶 `version` 不比較。
- **`POST /api/history/get/list` 時間過濾按毫秒解析**：
  `createTimeStart` / `createTimeEnd` 在 Java 是 `java.sql.Timestamp` 欄位
  （`HistorySearchDto`），Jackson 的 `_parseDate` 只接受三種形態：整數
  （毫秒，須在 int64 內）、全數字字串（毫秒）與日期時間字串（ISO-8601，
  含純日期）；JSON 浮點數、帶小數點或指數的數字字串、超出 int64 的數字在
  反序列化期失敗（400），與 Java 一致。此前 Rust 按秒解析（傳毫秒區間靜默
  得到空頁）。在 int64 內但超出可表示範圍的值走內部錯誤（Java 同樣是 SQL
  datetime 溢位 → 500「请求失败」）。
- **存檔文案對齊**（Java `SysUserArchiveService`）：`last/{slot}` 與
  `history/{slot}` 槽位不存在都報「存档不存在」（此前 `last` 返回
  `data:null`、`history` 報「槽位不存在」）；`PUT /system/archive/{slot}/
  {name}` 槽位已存在報「槽位下标冲突，请重新选择下标」（Java
  `createSlotAndSaveArchive`；此前 Rust 是覆蓋寫歷史）；`rename` / `delete`
  的「槽位不存在」不變。
- **`POST /system/action_log/list` 的 `extraData` 任意 JSON 回顯**：Java 的
  `SysActionLog.extraData` 是 `Map<String, Object>`；共用庫裏有 Java 閘道
  寫入的 `DSP_ISSUE` 列（`{"sign","exp","traceTag"}`），此前 Rust 按強類型
  解碼會讓含該記錄的整頁列表報錯。
- **`POST /system/user/info/userList` 排序鍵新增 `updateTime+` /
  `updateTime-`**（Java `SysUserDao.searchPage` 的 SortConfig 註冊了 id /
  nickname / createTime / updateTime 四組；此前 Rust 反序列化 400）。

## 跟進事項

- 上述差距項排入迭代 backlog（見根目錄 `PLAN.md`），

隨 master-based PR 流程逐項合入。
