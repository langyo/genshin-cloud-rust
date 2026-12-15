//! 迁移链的可重复性测试（round-8 P3-10）。
//!
//! 迁移链此前没有任何自动化覆盖：集成测试各自建表、跳过 `Migrator`，`--check`
//! 也只在线上手工跑一次。本测试在**独立的临时 schema** 里把整条链按真实顺序
//! 跑三遍：
//!
//! 1. `up` 全量——baseline 建 24 张表 + 全部索引，后续迁移追加列缺省值、
//!    唯一索引、varchar 长度；随后用 `init_db --check` 的**同一套**判定
//!    （`_router::bin_init_db::check`）断言链的结果没有漂移；
//! 2. `up` 再跑一次——必须是 no-op（状态表记录已应用），这正是生产上每次
//!    重启的行为；
//! 3. `down` 全量——每条迁移都必须能撤销；baseline 逆序删表后 schema 里不应
//!    再剩下任何表。
//!
//! 门控与其它真库测试一致：`GCS_TEST_DB` 未设置时跳过；设置后连不上直接
//! panic（fail-closed）。临时 schema 形如 `migchain_<pid>_<nanos>`，测试结束
//! `DROP SCHEMA ... CASCADE`——绝不触碰默认 schema。
//!
//! 注意：`check` 里的缺省值 / varchar 长度核对按 `default_schema()`（即
//! `DB_SCHEMA`）定位 schema，因此第一步会把它指向临时 schema，结束时复原。

use anyhow::{Context, Result, bail};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};

use _migration::{Migrator, MigratorTrait};

/// 未设置 `GCS_TEST_DB` 时返回 None（跳过）；设置后任何连接失败都是 panic。
async fn maybe_connect() -> Option<DatabaseConnection> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!(
            "skipped: set GCS_TEST_DB=1 with Postgres running \
             (tests/docker/docker-compose.e2e.yml) to run the migration-chain test"
        );
        return None;
    }
    Some(
        Database::connect(chain_url())
            .await
            .expect("GCS_TEST_DB is set, but connecting to Postgres failed"),
    )
}

/// 与服务端同口径的 DSN（`DB_*` 环境变量，默认值见 `_database`）。
fn chain_url() -> String {
    let host = std::env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = std::env::var("DB_PORT").unwrap_or_else(|_| "5432".into());
    let user = std::env::var("DB_USERNAME").unwrap_or_else(|_| "genshin_map".into());
    let password = std::env::var("DB_PASSWORD").unwrap_or_default();
    let database = std::env::var("DB_DATABASE").unwrap_or_else(|_| "genshin_map".into());
    format!("postgres://{user}:{password}@{host}:{port}/{database}")
}

/// `DB_SCHEMA` 是进程级变量（迁移只从它读 schema）：整个测试独占一把锁，
/// 结束时复原原值。
static SCHEMA_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn temp_schema() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("migchain_{}_{}", std::process::id(), nanos)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn table_count(db: &DatabaseConnection, schema: &str) -> Result<usize> {
    let stmt = Statement::from_sql_and_values(
        sea_orm::DbBackend::Postgres,
        "SELECT count(*)::bigint AS n FROM information_schema.tables \
         WHERE table_schema = $1 AND table_type = 'BASE TABLE'",
        [schema.into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| anyhow::anyhow!("count query returned no row"))?;
    let n: i64 = row.try_get("", "n")?;
    Ok(n as usize)
}

async fn applied_migrations(db: &DatabaseConnection) -> Result<usize> {
    let row = db
        .query_one_raw(Statement::from_string(
            sea_orm::DbBackend::Postgres,
            "SELECT count(*)::bigint AS n FROM seaql_migrations",
        ))
        .await
        .context("count seaql_migrations")?
        .ok_or_else(|| anyhow::anyhow!("seaql_migrations is missing"))?;
    let n: i64 = row.try_get("", "n")?;
    Ok(n as usize)
}

async fn run_chain(db: &DatabaseConnection, schema: &str) -> Result<()> {
    // ① 全量 up + 与 `init_db --check` 同口径的漂移判定。
    Migrator::up(db, None).await.context("first up")?;
    let chain_len = Migrator::migrations().len();
    let applied = applied_migrations(db).await?;
    if applied != chain_len {
        bail!("after up: {applied} migrations recorded, expected {chain_len}");
    }
    let tables = table_count(db, schema).await?;
    // 24 张实体表 + seaql_migrations + Java 建的 oauth_client_details。
    if tables != 26 {
        bail!("after up: {tables} tables in {schema}, expected 26");
    }
    if _router::bin_init_db::check(db, schema)
        .await
        .context("drift check on the freshly migrated schema")?
    {
        bail!("the freshly migrated schema reports drift against the entity definitions");
    }

    // ② 再跑一次 up：必须是 no-op（生产每次重启都会经过这里）。
    Migrator::up(db, None).await.context("idempotent up")?;
    let after = applied_migrations(db).await?;
    if after != chain_len {
        bail!("re-running up applied more migrations: {after} != {chain_len}");
    }
    let tables_again = table_count(db, schema).await?;
    if tables_again != tables {
        bail!("re-running up changed the table count: {tables_again} != {tables}");
    }

    // ③ 全量 down：每条迁移都必须可撤销，逆序删表不得撞上外键。
    Migrator::down(db, None).await.context("down all")?;
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            sea_orm::DbBackend::Postgres,
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY table_name",
            [schema.into()],
        ))
        .await?;
    let mut left: Vec<String> = Vec::new();
    for row in rows {
        let name: String = row.try_get("", "table_name").unwrap_or_default();
        if name != "seaql_migrations" {
            left.push(name);
        }
    }
    if !left.is_empty() {
        bail!("down left tables behind: {left:?}");
    }
    Ok(())
}

/// 整条迁移链：up 全量 → up 幂等 → down 全量，全程在独立临时 schema 内。
#[tokio::test]
async fn migration_chain_is_repeatable_and_reversible() {
    let Some(db) = maybe_connect().await else {
        return;
    };
    let _guard = SCHEMA_LOCK.lock().await;
    let previous_schema = std::env::var("DB_SCHEMA").ok();
    let schema = temp_schema();

    // SAFETY: 独占 SCHEMA_LOCK，本测试是唯一读写 DB_SCHEMA 的地方。
    unsafe { std::env::set_var("DB_SCHEMA", &schema) };
    let create = format!("CREATE SCHEMA IF NOT EXISTS {}", quote_ident(&schema));
    let prepared = db.execute_unprepared(&create).await.is_ok();
    let outcome = if prepared {
        run_chain(&db, &schema).await
    } else {
        Err(anyhow::anyhow!("failed to create temp schema {schema}"))
    };
    // 清理与复原在链之外执行：即便中途失败也要把库恢复原状。
    let drop_schema = format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(&schema));
    if let Err(error) = db.execute_unprepared(&drop_schema).await {
        eprintln!("warning: could not drop temp schema {schema}: {error}");
    }
    // SAFETY: 仍然独占 SCHEMA_LOCK。
    unsafe {
        match previous_schema {
            Some(value) => std::env::set_var("DB_SCHEMA", value),
            None => std::env::remove_var("DB_SCHEMA"),
        }
    }
    if let Err(error) = outcome {
        panic!("migration chain failed: {error:#}");
    }
}
