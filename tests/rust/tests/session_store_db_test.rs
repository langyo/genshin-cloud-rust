//! DB-backed integration test for the PostgreSQL session store (`SESSION_STORE=pg`).
//!
//! Gated on `GCS_TEST_DB` like the other `*_db` tests: the CI `DB integration`
//! job provisions Postgres; when the variable is unset the test skips cleanly.
//!
//! What it verifies — the `TokenStore` contract against a live PostgreSQL, which
//! the in-memory reference implementation cannot prove:
//!   1. the migration DDL (`m20261224_000001_session_store_tables`) creates the
//!      three tables Kirino's stores read and write — the test builds them from
//!      the same text, so the DDL cannot drift from the code;
//!   2. access sessions round-trip through `rbac_sessions` (no overwrite, other
//!      subject reads `None`, single delete);
//!   3. refresh sessions are single-use credentials: exactly one claim wins;
//!   4. `revoke_all` ends the subject's access rows and advances the version
//!      anchor, so a refresh parked before the revoke is rejected afterwards —
//!      the stolen-refresh-token-after-password-change case — while another
//!      subject's sessions and a refresh issued after the revoke stay valid.

use std::{sync::Arc, time::Duration};

use tokio::sync::OnceCell;
use uuid::Uuid;

use _database::{DatabaseConnectionMap, token_store::TokenStore};

/// 自持连接映射：不写 `DB_CONN` 全局单例；`GCS_TEST_DB` 已设置时连库失败直接
/// panic（fail-closed）。
static MAP: OnceCell<Arc<DatabaseConnectionMap>> = OnceCell::const_new();

async fn map() -> Option<&'static DatabaseConnectionMap> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    let arc = MAP
        .get_or_init(|| async {
            Arc::new(
                _database::connect_db_map()
                    .await
                    .expect("GCS_TEST_DB is set, but connect_db_map failed"),
            )
        })
        .await;
    Some(arc)
}

/// 用迁移的 DDL 原文重建三张表（先删后建，锚点版本从 0 起）。
async fn recreate_session_tables(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    use sea_orm::ConnectionTrait;

    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await?;
    for table in [
        "rbac_sessions",
        "kirino_subject_versions",
        "oauth_refresh_tokens",
    ] {
        db.execute_unprepared(&format!(
            r#"DROP TABLE IF EXISTS "{schema}"."{table}" CASCADE"#
        ))
        .await?;
    }
    for statement in _migration::session_store_tables_ddl(&schema)
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
    {
        db.execute_unprepared(statement).await?;
    }
    Ok(())
}

fn ttl() -> Duration {
    Duration::from_secs(600)
}

fn vo(subject: i64) -> serde_json::Value {
    serde_json::json!({"id": subject, "username": "pg-store"})
}

#[tokio::test]
async fn pg_token_store_round_trips_the_contract() {
    let Some(map) = map().await else {
        return;
    };
    recreate_session_tables(&map.pg_conn)
        .await
        .expect("session tables from the migration DDL");

    // `ensure_schema` 对已存在的表是 no-op：迁移与预热两条路径互不冲突。
    let store = _database::token_store::PgTokenStore::new(&map.pg_conn)
        .await
        .expect("pg session store");
    assert_eq!(store.kind(), "pg");
    assert!(
        store.required(),
        "PG is a hard dependency: always fail-closed"
    );
    store.ping().await.expect("ping");

    let (subject, other) = (4200, 4201);
    let access = Uuid::now_v7();
    let refresh = Uuid::now_v7();

    // access 会话：不覆盖、按 subject 隔离、单条删除。
    assert!(
        store
            .put_access(subject, access, &vo(subject), ttl())
            .await
            .unwrap()
    );
    assert!(
        !store
            .put_access(subject, access, &serde_json::json!({}), ttl())
            .await
            .unwrap(),
        "the same jti must not be overwritten"
    );
    assert_eq!(
        store.get_access(subject, access).await.unwrap(),
        Some(vo(subject))
    );
    assert_eq!(
        store.get_access(other, access).await.unwrap(),
        None,
        "a jti belongs to one subject"
    );

    // refresh 会话：单次凭证，恰好一次认领成功。
    assert!(
        store
            .put_refresh(subject, refresh, access, ttl())
            .await
            .unwrap()
    );
    assert!(
        !store
            .put_refresh(subject, refresh, access, ttl())
            .await
            .unwrap(),
        "a parked refresh must not be replaced while alive"
    );
    assert_eq!(
        store.claim_refresh(subject, refresh).await.unwrap(),
        Some(access)
    );
    assert_eq!(
        store.claim_refresh(subject, refresh).await.unwrap(),
        None,
        "replaying a rotated refresh loses"
    );

    store.delete_access(subject, access).await.unwrap();
    assert_eq!(store.get_access(subject, access).await.unwrap(), None);

    // 撤销全部：access 行删掉、版本锚点推进 → 撤销前停放的 refresh 认领为 None
    // （改密后被偷的 refresh token 换不出新 token 对）；别人的会话不受影响。
    let access2 = Uuid::now_v7();
    let refresh2 = Uuid::now_v7();
    let keep_access = Uuid::now_v7();
    let keep_refresh = Uuid::now_v7();
    store
        .put_access(subject, access2, &vo(subject), ttl())
        .await
        .unwrap();
    store
        .put_refresh(subject, refresh2, access2, ttl())
        .await
        .unwrap();
    store
        .put_access(other, keep_access, &vo(other), ttl())
        .await
        .unwrap();
    store
        .put_refresh(other, keep_refresh, keep_access, ttl())
        .await
        .unwrap();

    store.revoke_all(subject).await.unwrap();
    assert_eq!(store.get_access(subject, access2).await.unwrap(), None);
    assert_eq!(
        store.claim_refresh(subject, refresh2).await.unwrap(),
        None,
        "a refresh parked before revoke_all is stale"
    );
    assert_eq!(
        store.get_access(other, keep_access).await.unwrap(),
        Some(vo(other))
    );
    assert_eq!(
        store.claim_refresh(other, keep_refresh).await.unwrap(),
        Some(keep_access),
        "revoke_all of one subject leaves another subject's refresh valid"
    );

    // 撤销之后新签发的会话按当前版本写入，照常可用。
    let access3 = Uuid::now_v7();
    let refresh3 = Uuid::now_v7();
    store
        .put_access(subject, access3, &vo(subject), ttl())
        .await
        .unwrap();
    store
        .put_refresh(subject, refresh3, access3, ttl())
        .await
        .unwrap();
    assert_eq!(
        store.get_access(subject, access3).await.unwrap(),
        Some(vo(subject))
    );
    assert_eq!(
        store.claim_refresh(subject, refresh3).await.unwrap(),
        Some(access3)
    );
}
