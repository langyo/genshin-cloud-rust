# 线上试部署说明（后端）

## 一、镜像（GitHub Actions 自动构建）

- 仓库：`ghcr.io/kongying-tavern/genshin-cloud-rust`
- master push → 自动构建并推送 `latest` + `sha-<短哈希>`
- 打 tag（`git tag v1.2.3 && git push --tags`）→ 额外推送 `1.2.3` / `1.2` / `1` / `latest`
- PR 只构建不推送

## 二、部署（目标服务器）

```bash
# 1. 准备（首次）
git clone https://github.com/langyo/genshin-cloud-rust.git   # 或仅拷贝 deploy/ 目录
cd deploy
cp .env.example .env
# 编辑 .env：DB_* / MINIO_* / JWT_SECRET / HOST_PORT 必填
# 注意：deploy.sh 不跑数据库迁移；全新库请先按第五节建表并写入 OAuth 客户端行

# 2. 部署（默认 latest）
./deploy.sh

# 3. 回滚到指定构建
./deploy.sh sha-abc1234

# 4. 运维
docker compose ps
docker compose logs -f gcs-backend
docker compose restart gcs-backend
```

## 三、nginx 反代（可选，域名访问）

```nginx
server {
    listen 443 ssl;
    server_name map.example.com;
    # ... ssl 配置 ...

    location / {
        proxy_pass http://127.0.0.1:8101;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto $scheme;
        # WebSocket 升级（公告/点位实时推送）
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_read_timeout 60s;
    }
}
```

> 使用 nginx 反代时：`.env` 里 `HOST_PORT=127.0.0.1:8101`，并开启 `TRUST_PROXY_HEADERS=true`（否则 `access_policy` 的 IP 判定会拿到反代地址）。

## 四、健康检查

- 容器 healthcheck：`GET /.well-known/jwks.json` 返回 200 即健康
- 手动验证：

  ```bash
  curl -s http://127.0.0.1:8101/.well-known/jwks.json
  # /oauth/token 要求 OAuth 客户端凭据（Basic 头），否则一律 401
  curl -s -X POST http://127.0.0.1:8101/oauth/token \
    -u '<your-client-id>:<your-client-secret>' \
    -F grant_type=password -F username=<user> -F password=<pass>
  ```

## 五、OAuth 客户端行（全新库必做）

`/oauth/token` 的每一类 grant（登录、刷新、`client_credentials`）都先校验
**OAuth 客户端**凭据，对照 `oauth_client_details` 表（对齐 Java
`clients.withClientDetails(...)`）。与 Java 共用的线上库里这张表已存在、行由
Java 侧维护——此时什么都不用做。表缺失或没有可用客户端行时，**所有登录一律
401**：这是有意的 fail-closed，不是故障。

1. **建表**（仅全新库）：迁移 `m20261129_000001_oauth_client_details` 按 Java
   的 DDL 建 `oauth_client_details`（表已存在时为 no-op）。在有源码的机器上执行：

   ```bash
   cargo run -p _migration -- up        # 应用全部待执行迁移
   cargo run --bin init_db -- --check   # 可选：漂移检测（只读）
   ```

1. **写入客户端行**：`client_id` / `client_secret` 必须与前端构建时的
   `VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` 一致。密钥按 Spring
   委托式 `PasswordEncoder` 编码，生产建议 `{bcrypt}`：

   ```bash
   # 生成 bcrypt 哈希（$2a$ / $2b$ / $2y$ 均可）
   htpasswd -bnBC 10 "" '<your-client-secret>' | tr -d ':\n'
   ```

   ```sql
   -- 占位值均为示例；请替换成自己的 client_id 与上一步得到的哈希
   INSERT INTO genshin_map.oauth_client_details
     (version, create_time, update_time, del_flag,
      client_id, client_secret, scope, authorized_grant_types, auto_approve)
   VALUES
     (1, now(), now(), false,
      '<your-client-id>', '{bcrypt}<bcrypt-hash-of-your-client-secret>',
      'all', 'client_credentials,password,refresh_token', 'true');
   ```

   `authorized_grant_types` 须包含实际使用的 grant；不在列表里的 grant 返回 400
   `unauthorized_client`。`{noop}<明文>` 也受支持，仅限一次性环境。

1. **上线前自查**（与 Java 共用库时同样建议做）：本后端只认 `{noop}` 与
   `{bcrypt}` 两种前缀，其它前缀（如 `{sha256}`）或无前缀的行会被判为无效
   客户端。下面的查询只看前缀，不输出密钥：

   ```sql
   SELECT client_id,
          CASE WHEN client_secret LIKE '{%}%' THEN split_part(client_secret, '}', 1) || '}'
               ELSE '(no prefix)' END AS scheme,
          authorized_grant_types, del_flag
   FROM genshin_map.oauth_client_details;
   ```

   本地 / CI 环境可以用 `scripts/seed_oauth_client.py` 播种假客户端（`{noop}`
   编码，拒绝写非 loopback 的库）。

## 六、从 Java 后端切换过来时的一次性清理

评分统计（`score_stat`）的日界口径两端不同：Java 取 JVM 默认时区（容器未设
`TZ` 即 UTC），本后端固定按 +08:00。与 Java 共用过同一个库时，库里会残留 Java
写的 `score_stat` 行——本后端再生成时清不掉它们，宽区间查询会重复计数。切换后
做一次清理：

```sql
-- 只读盘点：Java 写的行（本后端写的行 span_start_time 恒为 UTC 16:00:00）
-- 非默认 DB_SCHEMA 时，把下面的 score_stat 换成你的 schema 名
SELECT * FROM score_stat
WHERE scope = 'PUNCTUATE' AND span = 'DAY' AND del_flag = false
  AND extract(hour FROM span_start_time) <> 16;
```

对盘点出的每一行，取它 `span_start_time` 的日期 `K`（Java 的 DAY 桶是
`K 00:00:00Z .. K 23:59:59Z`），按前端的两天窗口 `[K, K+1]` 调一次
`POST /api/score/generate`。该请求的清除窗口是
`[(K-1) 16:00Z, (K+1) 15:59:59Z]`，正好罩住这一行；该日期之后被软删，同一批
数据按 +08:00 重新写桶。不要用「盘点出的日期再加一天」去调——`[K+1, K+2]`
的窗口起点在 Java 行之后，清不掉它。详见文档站的 Java 同步路线图
（2026-12-09 第二波）。

## 七、当前线上归属

> 发布/生产状态属于维护者义务：每次正式部署或环境交接后在此登记；「未定」即状态未定，由维护者填写。

| 环境 | 域名 / 镜像 tag | 维护者 | 状态 |
| --- | --- | --- | --- |
| 线上生产 | 未定（由维护者填写） | 未定（由维护者填写） | 未定 |
| 预发布 / 测试 | 未定（由维护者填写） | 未定（由维护者填写） | 未定 |
