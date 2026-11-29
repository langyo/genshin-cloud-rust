# API 参考概览

> [← 返回索引](../README.md) · 路由源码见 `packages/router/src/routes/`

本页列出 `_router` 二进制（axum）暴露的全部 API 域，按用途分组。这些端点均为
Java 侧控制器的 Rust 移植：路径、请求/响应结构与 Java 参考实现保持一致，仅
实现语言与传输细节不同。每个域对应 `functions/src/functions/api/<domain>.rs`
的业务函数与 `router/src/routes/api/<domain>/` 下的路由文件。

## 地图内容域

| 域 | 路径前缀 | 说明 |
| --- | --- | --- |
| area | `/area` | 地区树（含父子关系、末端标记、权限屏蔽） |
| icon | `/icon` | 地图图标资源及其元数据 |
| icon_type | `/icon_type` | 图标分类 |
| tag | `/tag` | 图标标签（把 `icon` 归到 `tag_type` 下） |
| tag_type | `/tag_type` | 标签分类（树形） |
| item | `/item` | 地图条目（item），含 copy/join 等聚合操作 |
| item_type | `/item_type` | 条目分类，含 move_type 排序 |
| item_common | `/item_common` | 条目公共属性 |
| marker | `/marker` | 打点（marker）的增删改查、single、tweak |
| marker_link | `/marker_link` | 打点之间的关联关系 |
| notice | `/notice` | 公告管理 |
| history | `/history` | 历史版本列表 |
| cache | `/cache` | 按域的缓存刷新（area/item/marker/icon_tag/notice 等） |
| app | `/app` | 触发应用更新（清空 BinaryMD5 缓存，客户端下次轮询重新拉取） |

## 归档与文档导出

| 域 | 路径前缀 | 说明 |
| --- | --- | --- |
| item_doc | `/item_doc` | 条目分页导出（bin 二进制 / md5 校验） |
| marker_doc | `/marker_doc` | 打点分页导出（bin / md5）、差异比对快照与全量导出 `list_markers`（protobuf+gzip） |
| marker_link_doc | `/marker_link_doc` | 打点关联导出 |
| icon_doc | `/icon_doc` | 图标归档导出（单 blob） |
| tag_doc | `/tag_doc` | 图标标签归档导出（单 blob） |
| res | `/res` | 资源上传（MinIO，对象键 = 客户端 filePath）与去重探测 `get` |

> `*_doc` 系列对应 Java 侧 BinaryMD5 压缩归档导出能力。

## 评分

| 域 | 路径前缀 | 说明 |
| --- | --- | --- |
| score | `/score` | 评分数据与生成 |

## 系统域

挂在 `/system` 下（`router/src/routes/system/`）：

| 域 | 说明 |
| --- | --- |
| user | 用户管理 |
| role | 角色与权限 |
| device | 设备登记 |
| invitation | 邀请码 |
| action_log | 操作日志 |
| oauth | OAuth2 接入 |
| archive | 归档管理 |

## 可观测性

根级挂载（无鉴权，供探针与 Prometheus 抓取器使用）：

| 端点 | 说明 |
| --- | --- |
| `GET /health` | 存活/就绪探测：以 `SELECT 1` 探测 Postgres，配置 Redis 时以 `PING` 探测。DB 不可达 → 503 `{"status":"unavailable","db":false,...}`；Redis 不可达 → 200 `{"status":"degraded",...}`；未配置 Redis 视为不参与（`"redis":null`）。 |
| `GET /metrics` | Prometheus 文本（`text/plain; version=0.0.4`）：HTTP 请求计数 `http_requests_total{method,status}` 与延迟直方图 `http_request_duration_seconds{method}`。 |

HTTP 访问日志在 info 级输出 method、path、status 与耗时（target `genshin_cloud::access`）。

## 请求体约定与业务校验

area / marker / marker_link / device / invitation / score 域的 JSON 请求体按
Java（Jackson 2.12）语义解析，Java 后端接受的请求体这里同样接受：

- 字段缺省与显式 `null` 等价；未知字段忽略；
- 数字字符串按数值强制转换（`"5"` → 5，空串 / `"null"` → null，浮点截断取整）；
- 只有 Jackson 同样拒绝的形态（非数字字符串、布尔、对象 / 数组、越界整数、
  `DAY` 之外的时间颗粒度）才在反序列化阶段失败，请求被拒绝（同 Spring 的 400）。

Java 的业务校验在业务函数层执行，以 HTTP 200 +
`{error:true, errorStatus:500, message}` 返回 Java 原文案：
`父节点不能为空`、`指定的父节点无效`、`地区名称不能为空`、`地区代码不能为空`、
`地区不存在`（area）；`无效的关联节点ID`（端点缺省 / null / 非正数）、
`不能将点位关联到自身`、`关联数据不可为空`（marker_link）；
`该点位已更新，请重新提交`（点位更新缺 id 或版本过期）；`用户ID不能为空`
（device 列表）；`邀请码不能为空`、`用户名不能为空`、`错误的邀请码，请重试`
（invitation）；`无效的时间范围`、`无效的时间颗粒度`（score）。

各端点的行为说明：

- `POST /api/area/get/list`：`isTraverse=true` 自 `parentId`（缺省 `-1`）
  逐层遍历后代，每层都套用调用者的可见性过滤；`isTraverse=false` 只取
  `parentId`（缺省 `-1`）的直接子级。两者都按 `sortIndex` 降序，并带
  `users` 字典（创建人 + 更新人）。`isTraverse` 缺省保留旧版回答（全部可见
  地区），不复制 Java 的 500。
- `POST /api/area/get/{id}`：带同样的 `users` 字典。
- `POST /api/area/update`：请求体未携带的字段保持库中原值（Java
  `BeanUtils.copyNotNull`）；`version` 可选。
- `PUT /api/marker/single`：`markerCreatorId` 恒为调用者（Java 2026-08-13
  修复）。`POST /api/marker/single`：未携带的 `markerTitle` / `position` /
  `hiddenFlag` 保持原值；`itemList` 缺省或为 `null` 时不动现有关联，显式
  提交的列表（含 `[]`）才全量替换。
- `POST /api/marker/get/id`、`/get/list_byinfo`、`/get/list_byid` 与
  `DELETE /api/marker_link/delete`：ID 列表接受数字字符串，列表内的 null
  元素跳过。
- `POST /system/device/list`：`userId` 必填；`deviceId` / `ipv4` 为模糊匹配
  （`LIKE`）。`POST /system/device/update`：`id` 缺省或不存在返回
  `data:false`；`status` 可选。
- `POST /system/invitation/info`：`code` 与 `username` 均必填；邀请码不存在
  返回 `错误的邀请码，请重试`，邀请码属于其他用户名返回 `data:null`。
  `POST /system/invitation/update`：`roleId` 缺省落 VISITOR、`remark` 缺省
  落空串、`accessPolicy` 缺省落空列表；`DELETE /system/invitation/{id}`
  幂等（恒 `data:true`）。
- `POST /api/score/data` 与 `POST /api/score/generate`：查询范围对齐到 +08:00
  日历日（首日 00:00:00 至末日 23:59:59，Java `calculateSpan`）。

## 鉴权

除少量公开端点外，所有路由经 `ExtractAuthInfo` 中间件提取 JWT 中的 `AuthInfo`，
业务函数据此做权限判定。鉴权细节见 `packages/utils/src/jwt.rs`。

## HTTP 框架层约定

以下行为与具体业务域无关，由路由栈统一施加（`packages/router/src/framework.rs`
与 `packages/router/src/routes/mod.rs`），对齐 Java 侧 Spring Boot 2.3.12 +
Spring Security 5.3.9 的默认线上行为。

### 响应头

每个响应（任意状态码，含 404 / 405 / 超时）都带 Spring Security 的默认集：

| 头 | 值 |
| --- | --- |
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `X-XSS-Protection` | `1; mode=block` |
| `Referrer-Policy` | `no-referrer` |
| `Cache-Control` | `no-cache, no-store, max-age=0, must-revalidate` |
| `Pragma` | `no-cache` |
| `Expires` | `0` |

禁缓存三件套按整组判定：端点自己声明了 `Cache-Control` / `Pragma` / `Expires`
任一，三件都不再补写——`/oauth/token` 自带的 `Cache-Control: no-store` +
`Pragma: no-cache` 因此保持原样、不附带 `Expires`，与 Java 一致。

`Vary` 仅在请求携带 `Origin` 头时返回（值为 `origin`，含 CORS 预检）；同源
GET 与 API 客户端的请求不带 `Vary`，与 Java 一致。

### 未匹配路由

未注册的路径返回 **404**（早期版本为 501），响应体是 Spring Boot
`BasicErrorController` 形状的 JSON：

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","status":404,"error":"Not Found","message":"","path":"/api/__parity_not_exists__"}
```

本仓库有意不提供的 Java 域（`/api/route/**`、`/api/punctuate/**`、
`/api/punctuate_audit/**`、`/v3/api-docs`）同样以此 404 应答。

### 框架级请求拒绝

请求在进入处理函数之前就被框架拒绝时（JSON 无法反序列化、JSON 语法错误、
缺少 JSON content-type、路径存在但方法不匹配），响应体同样是上述 Spring
错误体：

| 情形 | 状态码 | `error` |
| --- | --- | --- |
| JSON 合法但字段类型不符 / 缺字段 | 400 | `Bad Request` |
| JSON 语法错误、路径 / 查询参数无法解析 | 400 | `Bad Request` |
| 缺少 `Content-Type: application/json` | 415 | `Unsupported Media Type` |
| 路径存在但方法不匹配 | 405（保留 `Allow` 头） | `Method Not Allowed` |

`message` 恒为空串（Java 侧自 Spring Boot 2.3 起默认不外泄异常文案）；原始的
axum 拒绝文案只写入服务端日志（WARN，target `genshin_cloud::framework`）。

业务层错误不走这条规则：`RouteError` 的 R 包装与 OAuth 错误体本身已是 JSON，
原样返回；鉴权的 401 / 403 与 408 超时也不改写。`/cdn` 代理不挂这层改写
——它的响应体属于上游，原样透传。
