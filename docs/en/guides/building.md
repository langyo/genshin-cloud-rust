# Building

How to get the backend compiling and running locally, plus the environment
variables, the local docker-compose stack, and how CI mirrors the same steps.

## Prerequisites

| Tool | Why | Notes |
| --- | --- | --- |
| Rust (stable) | Compiles the workspace. | Pinned by `rust-toolchain.toml` (stable + `rustfmt` + `clippy`). Edition 2024, MSRV 1.94 (`rust-version` in the root `Cargo.toml`; `sqlx` 0.9 needs 1.94). |
| [`just`](https://github.com/casey/just) | Task runner; the recommended entry point. | `justfile` imports `celestia-devtools.just`. |
| Docker + `docker-compose` | Local Postgres, Redis, MinIO. | Use `dev.compose.yml`. |
| `celestia-devtools` (Python) | Commit-msg hook + markdown formatting. | From [celestia-island/celestia-devtools](https://github.com/celestia-island/celestia-devtools). Install once with `pip install git+https://github.com/celestia-island/celestia-devtools.git` (or clone + `pip install -e .`). The repo vendors a trimmed copy as `celestia-devtools.just`; refresh with `celestia-devtools init --force`. |

The TLS stack is `rustls` with the **ring** provider only — no `aws-lc-rs` /
`aws-lc-sys` C build is required, so the workspace compiles cleanly on MSVC
without a C toolchain.

## Common commands

```bash
just init          # initialize the dev environment (cargo fetch + devtools)
just hooks         # install the celestia-devtools commit-msg hook
just build         # build the workspace (release; add --dev for debug)
just build --clean # clean + release build
just dev           # real-time debug run
just check         # cargo check --workspace --all-targets
just fmt           # cargo fmt + markdown formatting
just fmt-check     # cargo fmt --check (runs in CI)
just clippy        # cargo clippy --workspace --all-targets
just test          # cargo test --workspace --all-targets --no-fail-fast
just ci            # fmt-check + clippy + check + test (the local CI mirror)
```

`just` uses verb-first dispatch (`just <verb> [target]`), so `just build`,
`just test`, `just dev` all do what you would expect.

## The `.env` file

Create a `.env` in the repo root before running the server. All variables are
read by `_database::connect_db_map()`; the values below match the bundled
`dev.compose.yml` stack.

```env
# PostgreSQL
DB_HOST=127.0.0.1
DB_PORT=5432
DB_USERNAME=genshin_map
DB_PASSWORD=genshin_map
DB_DATABASE=genshin_map

# Redis
REDIS_HOST=127.0.0.1
REDIS_PORT=6379
# REDIS_USERNAME=          # optional
# REDIS_PASSWORD=          # optional

# MinIO (S3-compatible)
MINIO_BASE_URL=http://localhost:9000
MINIO_ACCESS_KEY=genshin_cloud
MINIO_SECRET_KEY=genshin_cloud

# Server
# PORT=80                  # optional; defaults to 80
```

`JWT_SECRET` is required — the process refuses to start without it
(generate with `openssl rand -base64 48`). `DB_HOST` and `REDIS_HOST` fall
back to the loopback address `127.0.0.1` shown above rather than to
`localhost`: on Windows `localhost` resolves to `::1` first, and a Docker
Desktop port published on IPv4 only makes that connection hang until the
connect timeout instead of falling back. MinIO access/secret keys are
required when the object-storage path is exercised. See `.env.example` and
the root `README.md` for the complete variable reference.

## OAuth client row (prerequisite for logging in locally)

Every grant on `/oauth/token` requires **OAuth client** credentials (the Java
Spring OAuth2 contract) and verifies them against the `oauth_client_details`
table. The table is created by migration `m20261129_000001_oauth_client_details`
(`cargo run --bin init_db`), but the migration never seeds a client: on a fresh
database nobody can log in until a client row exists.

Put one client pair in `.env`, using the same values as the frontend's
`VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` (obviously fake values are
fine for local use):

```env
OAUTH_CLIENT_ID=<fake-client-id>
OAUTH_CLIENT_SECRET=<fake-client-secret>
```

With these set, `just dev` seeds the matching row right after the migrations
(`scripts/init_db.py`; idempotent, never done in `--check` mode). To do it by
hand:

```bash
OAUTH_CLIENT_ID=<fake-client-id> OAUTH_CLIENT_SECRET=<fake-client-secret> \
  python scripts/seed_oauth_client.py
```

The script only writes to loopback databases and stores the secret `{noop}`-
encoded — local and CI only. Production client rows are documented in
`deploy/README.md`.

## Local docker-compose stack

`dev.compose.yml` brings up the three stateful services the backend needs.
This is **not** a production configuration.

```bash
docker-compose -f dev.compose.yml up -d
```

| Service | Container | Port | Credentials |
| --- | --- | --- | --- |
| PostgreSQL | `test-postgres` | `5432` | `genshin_map` / `genshin_map` / `genshin_map` (user/pass/db) |
| Redis | `test-redis` | `6379` | no auth |
| MinIO | `test-minio` | `9000` (S3), `9001` (console) | `genshin_cloud` / `genshin_cloud` |

On startup the backend auto-creates the `images` and `bz2doc` MinIO buckets
with a public `s3:GetObject` policy if they do not yet exist.

## CI

GitHub Actions mirrors the local `just ci` flow and adds repo hygiene under
`.github/workflows/`:

| Workflow | What it does |
| --- | --- |
| `rust.yml` | On push/PR to `master`: `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets` (with `-D warnings`), `cargo build --workspace --release`, plus an MSRV check against the `rust-version` declared in the root `Cargo.toml`. Uses `dtolnay/rust-toolchain` + `sccache`. |
| `test.yml` | Multi-OS matrix (`ubuntu-latest`, `windows-latest`): unit tests (`--lib`) + integration tests (`--tests`), a Postgres-backed DB-integration job, and a `trufflehog` secrets scan. |
| `commit-msg.yml` | Lints the PR title and every commit subject in the PR/push range against the gitmoji convention with `celestia-devtools commit-msg-lint`. |
| `deny.yml` | `cargo-deny` advisories/licenses/sources check on push/PR plus a weekly scheduled sweep for newly disclosed advisories. |
| `hygiene.yml` | `actionlint` for workflow syntax and `shellcheck` for the shell scripts. |
| `coverage.yml` | `cargo-llvm-cov` coverage report (job summary + lcov artifact); informational, no threshold gate. |
| `docker.yml` | Builds and pushes the production image to GHCR on `master`/tags. |
| `docs.yml` | On changes under `docs/**`: builds the multilingual site with `lagrange` and deploys to GitHub Pages. |

Note: CI runs clippy with `-D warnings` across the whole workspace; the
hand-maintained revision-history file was retired in favor of merged PRs as
the change history (see `AGENTS.md`).
