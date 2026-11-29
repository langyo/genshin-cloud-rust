# 构建指南

> [← 返回索引](../README.md) · 架构请见 [架构概览](./architecture.md)

## 前置条件

- **Rust 工具链**：由仓库根 `rust-toolchain.toml` 锁定为 `stable`，并自带

`rustfmt`、`clippy` 组件。首次进入仓库时 `rustup` 会自动安装。

- **[`just`](https://github.com/casey/just)**：所有构建/测试/钩子命令的统一入口。
- **Docker**（仅本地调试需要）：用于一键拉起 Postgres、Redis、MinIO。
- **`celestia-devtools`**：提交规范与缓存守护工具，来自

[celestia-island/celestia-devtools](https://github.com/celestia-island/celestia-devtools)，
安装：`pip install git+https://github.com/celestia-island/celestia-devtools.git`
（也可 clone 后 `pip install -e .`）。仓库根的 `celestia-devtools.just` 是
vendored 裁剪版，用 `celestia-devtools init --force` 刷新。

## 常用命令

```bash
just init          # celestia-devtools init + cargo fetch（联网一次，之后离线）
just hooks         # 安装 commit-msg 钩子（强制 gitmoji）
just build         # 构建 router（release；release 配置 LTO + opt-level=z）
just build --dev   # 调试构建
just build --clean # 先 cargo clean 再构建
just check         # cargo check --workspace --all-targets
just run           # 运行 _router 二进制
just dev           # 实时调试运行（拉起 Rust 后端 + Vue 前端）
just test          # 全工作区测试（--no-fail-fast）
just ci            # fmt-check + clippy + check + test（CI 等价）
just fmt           # cargo fmt + Markdown 格式化
```

## `.env` 文件

在仓库根目录创建 `.env`，至少配置数据库连接。完整可用项：

```env
DB_HOST=127.0.0.1
DB_PORT=5432
DB_USERNAME=genshin_map
DB_PASSWORD=genshin_map
DB_DATABASE=genshin_map
JWT_SECRET=<openssl rand -base64 48>
```

> `JWT_SECRET` 为必填项（进程启动时校验，缺失即拒绝启动）；其余 DB 项在
> 本地 docker-compose 环境下有合理默认值。完整变量清单与默认值见根
> `README.md` 的「环境变量」章节与 `.env.example`。

## OAuth 客户端行（本地登录的前置）

`/oauth/token` 的每一类 grant 都要求 **OAuth 客户端**凭据（Java Spring OAuth2
契约），对照 `oauth_client_details` 表校验。表由迁移
`m20261129_000001_oauth_client_details` 建（`cargo run --bin init_db`），但迁移
**不播种**客户端行——全新库上没有任何客户端，登录一律 401。

在 `.env` 里设置一对客户端凭据，取值与前端 `.env` 的
`VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` 相同（本地用明显的假值
即可）：

```env
OAUTH_CLIENT_ID=<fake-client-id>
OAUTH_CLIENT_SECRET=<fake-client-secret>
```

配置后 `just dev` 的初始化步骤（`scripts/init_db.py`）会在迁移之后自动写入
匹配的行（幂等；`--check` 模式不写）。也可以手动执行：

```bash
OAUTH_CLIENT_ID=<fake-client-id> OAUTH_CLIENT_SECRET=<fake-client-secret> \
  python scripts/seed_oauth_client.py
```

该脚本只往 loopback 库写、以 `{noop}` 编码存储，仅供本地 / CI；生产客户端行
的写法见 `deploy/README.md`。

## 本地依赖（docker-compose）

仓库根目录的 `dev.compose.yml`（**仅用于本地，非生产**）一键启动三个服务：

| 服务 | 端口 | 凭据 |
| --- | --- | --- |
| Postgres | 5432 | 用户/密码/库名均为 `genshin_map` |
| Redis | 6379 | 无密码 |
| MinIO | 9000（S3）/ 9001（控制台） | `genshin_cloud` / `genshin_cloud` |

启动：`docker compose -f dev.compose.yml up -d`。

## CI（GitHub Actions）

`.github/workflows/` 下有八个工作流：

- **`rust.yml`**：`cargo fmt --check` / `check` / `clippy -D warnings` /

`build --release`，外加按根 `Cargo.toml` 声明的 `rust-version = "1.94"` 做 MSRV 检查（下限来自 sqlx 0.9）。

- **`test.yml`**：`cargo test` 全工作区测试（ubuntu/windows 矩阵）、Postgres

DB 集成测试、`trufflehog` 密钥扫描。

- **`commit-msg.yml`**：PR 标题与每个提交主题的 gitmoji 规范 lint。
- **`deny.yml`**：cargo-deny 依赖安全/许可证/来源检查，另每周定时扫新公告。
- **`hygiene.yml`**：actionlint（workflow 语法）+ shellcheck（shell 脚本）。
- **`coverage.yml`**：cargo-llvm-cov 覆盖率报告（仅供参考，不做阈值门禁）。
- **`docker.yml`**：构建并推送 GHCR 生产镜像。
- **`docs.yml`**：用 lagrange 构建多语言文档并部署到 GitHub Pages。

本地 `just ci` 即为 CI 的等价命令，提交前跑一遍可避免流水线红灯。
