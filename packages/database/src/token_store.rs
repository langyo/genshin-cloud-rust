//! 鉴权会话的服务端状态：[`TokenStore`] 端口与三个实现。
//!
//! 后端的 JWT 本身无状态；「登出 / 踢出 / 改密 / 刷新轮换立即生效」靠的是每个
//! access / refresh jti 在服务端有一行状态，**每次鉴权都要求它存在——行不存在
//! 即判定为已吊销**。这里把那组状态操作抽成端口，由 `SESSION_STORE` 选实现：
//!
//! - `redis`（历史实现，PR-A 期间的默认值）：键 `jwt:access:{uid}:{jti}` /
//!   `jwt:refresh:{uid}:{jti}`，`REDIS_REQUIRED` 决定连不上时 fail-closed 还是降级；
//! - `pg`：Kirino 的 PostgreSQL 会话 / 单次凭证存储（`rbac-db-session` + `store-db`），
//!   复用 sea-orm 的 sqlx 连接池，表由本仓库迁移建在业务 schema。PG 本就是必需
//!   组件，所以恒 fail-closed；重启 / 发版不丢会话，多副本天然一致；
//! - `memory`：单进程参考实现（测试 / 本地开发），重启即全员下线。
//!
//! 语义契约（三个实现必须一致，调用方据此写 fail-closed 判定）：
//!
//! - `Ok(None)` **只**表示「确定不存在 / 已吊销」；
//! - `Err` 表示「无法判定存在性」（存储不可达、命令失败），调用方按
//!   [`TokenStore::required`] 决定拒绝还是降级查库；实现绝不能把存储故障折叠成
//!   `Ok(None)`——那会把活会话当成已吊销。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use uuid::Uuid;

/// 共享的令牌存储句柄（`DatabaseConnectionMap::token_store`）。
pub type SharedTokenStore = Arc<dyn TokenStore>;

/// access / refresh jti 的服务端状态。
#[async_trait]
pub trait TokenStore: Send + Sync + std::fmt::Debug {
    /// 存储无法判定存在性时，调用方是否必须拒绝（fail-closed）。
    fn required(&self) -> bool;

    /// 实现名（日志 / 健康探针）。
    fn kind(&self) -> &'static str;

    /// 健康探针：能到达存储并完成一次最廉价的往返。
    async fn ping(&self) -> Result<()>;

    /// 写入 access 会话：`jti` → 缓存的用户 VO，`ttl` 后过期。
    /// 返回 `false` = 同一 jti 已存在（未覆盖）。
    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool>;

    /// 写入 refresh 会话：`jti` → 配对的 access jti，`ttl` 后过期。
    /// 返回 `false` = 同一 jti 已存在（未覆盖）。
    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool>;

    /// 读取 access 会话缓存的 VO；`Ok(None)` = 已吊销 / 不存在。
    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>>;

    /// 原子认领 refresh 会话：恰好一个并发调用者拿到配对的 access jti；
    /// `Ok(None)` = 不存在或已被用过（重放 / 已轮换 / 已吊销）。
    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>>;

    /// 删除单个 access 会话（登出当前令牌）。
    async fn delete_access(&self, subject_id: i64, jti: Uuid) -> Result<()>;

    /// 吊销该用户的全部会话（登出全部 / 踢人 / 降权 / 改密 / 删号）。
    async fn revoke_all(&self, subject_id: i64) -> Result<()>;
}

// ── Redis ──────────────────────────────────────────────────────────────────

fn access_key(subject_id: i64, jti: Uuid) -> String {
    format!("jwt:access:{subject_id}:{jti}")
}

fn refresh_key(subject_id: i64, jti: Uuid) -> String {
    format!("jwt:refresh:{subject_id}:{jti}")
}

/// 历史实现：键值对存 Redis。`pool` 为 `None` 即「未配置」——所有操作返回
/// `Err`（无法判定），由调用方按 [`Self::required`] 决定拒绝还是降级，与
/// 重构前 `redis_conn: None` 的行为逐字一致。
pub struct RedisTokenStore {
    pool: Option<crate::RedisPool>,
}

impl std::fmt::Debug for RedisTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisTokenStore")
            .field("configured", &self.pool.is_some())
            .finish()
    }
}

impl RedisTokenStore {
    pub fn new(pool: Option<crate::RedisPool>) -> Self {
        Self { pool }
    }

    async fn connection(&self) -> Result<redis::aio::ConnectionManager> {
        self.pool
            .as_ref()
            .context("Redis is not configured")?
            .connection()
            .await
            .context("Redis connection failed")
    }

    /// `SET key value EX ttl NX`：`Some(OK)` = 写入，`None` = 已存在。
    async fn set_nx(&self, key: String, value: String, ttl: Duration) -> Result<bool> {
        let mut conn = self.connection().await?;
        let written: Option<String> = redis::cmd("SET")
            .arg(key)
            .arg(value)
            .arg("EX")
            .arg(ttl.as_secs().max(1))
            .arg("NX")
            .query_async(&mut conn)
            .await
            .context("SET NX failed")?;
        Ok(written.is_some())
    }
}

#[async_trait]
impl TokenStore for RedisTokenStore {
    /// 每次调用现读 `REDIS_REQUIRED`：与重构前各调用点逐次 `env_flag` 的语义
    /// 一致（测试会在运行期切换该变量），不在构造时固化。
    fn required(&self) -> bool {
        _utils::env_flags::env_flag("REDIS_REQUIRED")
    }

    fn kind(&self) -> &'static str {
        "redis"
    }

    async fn ping(&self) -> Result<()> {
        let mut conn = self.connection().await?;
        let _: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .context("PING failed")?;
        Ok(())
    }

    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool> {
        self.set_nx(access_key(subject_id, jti), payload.to_string(), ttl)
            .await
    }

    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool> {
        self.set_nx(refresh_key(subject_id, jti), access_jti.to_string(), ttl)
            .await
    }

    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>> {
        use redis::AsyncTypedCommands;
        let mut conn = self.connection().await?;
        let item: Option<String> = conn
            .get(access_key(subject_id, jti))
            .await
            .context("GET access session failed")?;
        item.map(|raw| serde_json::from_str(&raw).context("corrupted access session payload"))
            .transpose()
    }

    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>> {
        use redis::AsyncTypedCommands;
        let mut conn = self.connection().await?;
        // 原子 GETDEL：返回 None 说明 key 已不存在（已被轮换 / 吊销 / 登出）。
        let paired: Option<String> = conn
            .get_del(refresh_key(subject_id, jti))
            .await
            .context("GETDEL refresh session failed")?;
        paired
            .map(|raw| {
                raw.parse::<Uuid>()
                    .context("corrupted refresh session payload")
            })
            .transpose()
    }

    async fn delete_access(&self, subject_id: i64, jti: Uuid) -> Result<()> {
        let mut conn = self.connection().await?;
        let _: i64 = redis::cmd("DEL")
            .arg(access_key(subject_id, jti))
            .query_async(&mut conn)
            .await
            .context("DEL access session failed")?;
        Ok(())
    }

    async fn revoke_all(&self, subject_id: i64) -> Result<()> {
        let mut conn = self.connection().await?;
        // SCAN + pipeline 而非 KEYS：KEYS 会阻塞 Redis 主线程。两个前缀都要
        // 清——access 失败不能连带跳过 refresh；命令级失败与「连不上」同样
        // 对待（上抛，由调用方按 required 决定）。
        let mut failure: Option<String> = None;
        for prefix in [
            format!("jwt:access:{subject_id}:*"),
            format!("jwt:refresh:{subject_id}:*"),
        ] {
            let keys = match scan_keys(&mut conn, &prefix).await {
                Ok(keys) => keys,
                Err(error) => {
                    failure = Some(format!("SCAN {prefix} failed: {error}"));
                    continue;
                },
            };
            if keys.is_empty() {
                continue;
            }
            let mut pipe = redis::pipe();
            for key in &keys {
                pipe.cmd("DEL").arg(key);
            }
            if let Err(error) = pipe.query_async::<()>(&mut conn).await {
                failure = Some(format!("DEL failed: {error}"));
            }
        }
        match failure {
            Some(reason) => Err(anyhow!(reason)),
            None => Ok(()),
        }
    }
}

/// 用 SCAN 游标分批收集匹配 pattern 的 key（不阻塞 Redis 主线程）。
async fn scan_keys(conn: &mut redis::aio::ConnectionManager, pattern: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let mut cursor: u64 = 0;
    loop {
        let (next, batch): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(500)
            .query_async(conn)
            .await?;
        keys.extend(batch);
        cursor = next;
        if cursor == 0 {
            break;
        }
    }
    Ok(keys)
}

// ── PostgreSQL（Kirino）────────────────────────────────────────────────────

/// refresh 会话的表名：`DbConsumableStore` 一个凭证家族一张表，不与 Kirino
/// 自带的 `kirino_consumables` 混用。
pub const REFRESH_TOKENS_TABLE: &str = "oauth_refresh_tokens";

/// refresh 会话停放的载荷：配对的 access jti + 签发时 subject 的会话版本。
/// 版本用于「撤销全部」后拒绝旧 refresh：`end_sessions_and_bump_version` 把
/// subject 版本加一，此后任何带着更旧版本号的 refresh 认领一律视为已吊销——
/// 否则被偷的 refresh token 能在改密后换出一对新 token。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RefreshPayload {
    access_jti: Uuid,
    version: u64,
}

/// Kirino 的 PostgreSQL 实现。access 会话是 `rbac_sessions` 的一行
/// （`id = jti`、`subject_id = uid`、`context` 放缓存的 VO），refresh 会话是
/// [`REFRESH_TOKENS_TABLE`] 里的一条单次凭证（原子认领 = 一次
/// `DELETE … RETURNING`）。三张表由本仓库迁移建在业务 schema；这里的
/// `ensure_schema` 是幂等预热（咨询锁，多副本同时启动安全），给迁移还没
/// 跑到的部署兜底。
pub struct PgTokenStore {
    sessions: kirino::database::db_session::DbSessionStore,
    refresh: kirino::database::db_consumable::DbConsumableStore<RefreshPayload>,
}

impl std::fmt::Debug for PgTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgTokenStore")
            .field("sessions", &self.sessions)
            .field("refresh", &self.refresh)
            .finish()
    }
}

impl PgTokenStore {
    /// 复用业务连接池（sea-orm 的 sqlx `PgPool`），不另开池。
    pub async fn new(pg_conn: &sea_orm::DatabaseConnection) -> Result<Self> {
        use kirino::database::{db_consumable::DbConsumableStore, db_session::DbSessionStore};

        let executor =
            lacrymira_pg::PgExecutor::new(pg_conn.get_postgres_connection_pool().clone());
        let sessions = DbSessionStore::new(executor.clone());
        let refresh = DbConsumableStore::with_table(executor.clone(), REFRESH_TOKENS_TABLE)
            .context("refresh token table name rejected")?;
        sessions
            .ensure_schema()
            .await
            .context("kirino session schema warm-up failed (run the migrations first)")?;
        refresh
            .ensure_schema()
            .await
            .context("kirino refresh-token schema warm-up failed (run the migrations first)")?;
        Ok(Self { sessions, refresh })
    }

    /// subject 当前的会话版本（`kirino_subject_versions` 锚点；从未撤销过 = 0）。
    async fn current_version(&self, subject_id: i64) -> Result<u64> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        Ok(self
            .sessions
            .load_session_metadata(&subject_id.to_string())
            .await
            .context("read session version anchor failed")?
            .map(|row| row.version)
            .unwrap_or(0))
    }
}

#[async_trait]
impl TokenStore for PgTokenStore {
    fn required(&self) -> bool {
        // PG 是必需组件：存储不可达 = 无法鉴权，没有降级空间。
        true
    }

    fn kind(&self) -> &'static str {
        "pg"
    }

    async fn ping(&self) -> Result<()> {
        self.current_version(0).await.map(|_| ())
    }

    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool> {
        use kirino::rbac::store::persistence::{PersistentSessionStore, SessionRow};

        if self
            .sessions
            .load_session(jti)
            .await
            .context("probe existing session failed")?
            .is_some()
        {
            return Ok(false);
        }
        let now = chrono::Utc::now();
        let row = SessionRow {
            id: jti,
            subject_id: subject_id.to_string(),
            active_roles: Vec::new(),
            context: Some(serde_json::json!({ "kind": "access", "vo": payload })),
            version: self.current_version(subject_id).await?,
            expires_at: now + chrono::Duration::from_std(ttl).context("ttl out of range")?,
            created_at: now,
        };
        self.sessions
            .save_session(&row)
            .await
            .context("save access session failed")?;
        Ok(true)
    }

    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool> {
        use kirino::auth::store::ConsumableStore;

        let now = chrono::Utc::now();
        let fingerprint = kirino::auth::store::fingerprint(&jti.to_string());
        let payload = RefreshPayload {
            access_jti,
            version: self.current_version(subject_id).await?,
        };
        let expires_at = now + chrono::Duration::from_std(ttl).context("ttl out of range")?;
        match self
            .refresh
            .put(&fingerprint, payload, expires_at, now)
            .await
        {
            Ok(()) => Ok(true),
            // 同一 jti 仍存活：Kirino 按契约拒绝（Validation），对应「未覆盖」。
            Err(error)
                if matches!(
                    error.downcast_ref::<kirino::error::KirinoError>(),
                    Some(kirino::error::KirinoError::Validation(_))
                ) =>
            {
                Ok(false)
            },
            Err(error) => Err(error).context("park refresh session failed"),
        }
    }

    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        let Some(row) = self
            .sessions
            .load_session(jti)
            .await
            .context("load access session failed")?
        else {
            return Ok(None);
        };
        // jti 属于别的用户 / 已过期 / 不是 access 行：一律按已吊销处理，
        // 不给调用方区分（避免探测口径）。
        if row.subject_id != subject_id.to_string() || row.expires_at <= chrono::Utc::now() {
            return Ok(None);
        }
        let is_access = row
            .context
            .as_ref()
            .and_then(|c| c.get("kind"))
            .and_then(serde_json::Value::as_str)
            == Some("access");
        if !is_access {
            return Ok(None);
        }
        Ok(row.context.and_then(|c| c.get("vo").cloned()))
    }

    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>> {
        use kirino::auth::store::{Claim, ConsumableStore};

        let fingerprint = kirino::auth::store::fingerprint(&jti.to_string());
        match self
            .refresh
            .claim(&fingerprint, chrono::Utc::now())
            .await
            .context("claim refresh session failed")?
        {
            Claim::Won(payload) => {
                // 签发后发生过「撤销全部」（版本已推进）：这次认领按已吊销
                // 处理，凭证已在认领时消耗，不会留下重放窗口。
                if payload.version < self.current_version(subject_id).await? {
                    return Ok(None);
                }
                Ok(Some(payload.access_jti))
            },
            _ => Ok(None),
        }
    }

    async fn delete_access(&self, _subject_id: i64, jti: Uuid) -> Result<()> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        self.sessions
            .delete_session(jti)
            .await
            .context("delete access session failed")
    }

    async fn revoke_all(&self, subject_id: i64) -> Result<()> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        let subject = subject_id.to_string();
        let next = self.current_version(subject_id).await? + 1;
        self.sessions
            .end_sessions_and_bump_version(&subject, next)
            .await
            .context("end sessions for subject failed")?;
        Ok(())
    }
}

// ── 进程内参考实现 ─────────────────────────────────────────────────────────

/// 条目上限：过期即删，到顶先清扫，仍满则拒绝**新**写入（不淘汰活凭证——
/// 淘汰活会话等于随机吊销）。只用于测试 / 单进程开发。
const MEMORY_CAP: usize = 10_000;

struct MemoryEntry {
    value: serde_json::Value,
    expires_at: Instant,
}

/// 单进程实现：`HashMap` + 互斥锁，`claim_refresh` 在锁内取走，天然原子。
pub struct InMemoryTokenStore {
    entries: Mutex<HashMap<String, MemoryEntry>>,
}

impl std::fmt::Debug for InMemoryTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryTokenStore")
            .field("entries", &self.lock().len())
            .finish()
    }
}

impl Default for InMemoryTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryTokenStore {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, MemoryEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn put(&self, key: String, value: serde_json::Value, ttl: Duration) -> bool {
        let mut map = self.lock();
        let now = Instant::now();
        map.retain(|_, entry| entry.expires_at > now);
        if map.contains_key(&key) {
            return false;
        }
        if map.len() >= MEMORY_CAP {
            tracing::warn!(target: "token_store::memory", "session store is full; refusing a new entry");
            return false;
        }
        map.insert(
            key,
            MemoryEntry {
                value,
                expires_at: now + ttl,
            },
        );
        true
    }
}

#[async_trait]
impl TokenStore for InMemoryTokenStore {
    fn required(&self) -> bool {
        false
    }

    fn kind(&self) -> &'static str {
        "memory"
    }

    async fn ping(&self) -> Result<()> {
        Ok(())
    }

    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool> {
        Ok(self.put(access_key(subject_id, jti), payload.clone(), ttl))
    }

    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool> {
        Ok(self.put(
            refresh_key(subject_id, jti),
            serde_json::Value::String(access_jti.to_string()),
            ttl,
        ))
    }

    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>> {
        let map = self.lock();
        Ok(map
            .get(&access_key(subject_id, jti))
            .filter(|entry| entry.expires_at > Instant::now())
            .map(|entry| entry.value.clone()))
    }

    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>> {
        let mut map = self.lock();
        let key = refresh_key(subject_id, jti);
        let live = map
            .get(&key)
            .is_some_and(|entry| entry.expires_at > Instant::now());
        if !live {
            map.remove(&key);
            return Ok(None);
        }
        let Some(entry) = map.remove(&key) else {
            return Ok(None);
        };
        Ok(entry
            .value
            .as_str()
            .and_then(|raw| raw.parse::<Uuid>().ok()))
    }

    async fn delete_access(&self, subject_id: i64, jti: Uuid) -> Result<()> {
        self.lock().remove(&access_key(subject_id, jti));
        Ok(())
    }

    async fn revoke_all(&self, subject_id: i64) -> Result<()> {
        let access_prefix = format!("jwt:access:{subject_id}:");
        let refresh_prefix = format!("jwt:refresh:{subject_id}:");
        self.lock()
            .retain(|key, _| !key.starts_with(&access_prefix) && !key.starts_with(&refresh_prefix));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vo() -> serde_json::Value {
        serde_json::json!({"id": 7, "username": "stub"})
    }

    fn ttl() -> Duration {
        Duration::from_secs(600)
    }

    /// 端口契约的参考实现：写入 / 读取 / 认领 / 删除 / 撤销全部，与 Redis
    /// 键值语义逐条对应。`memory` 实现让这套契约无需外部服务即可锁定。
    #[tokio::test]
    async fn memory_store_honours_the_token_store_contract() {
        let store = InMemoryTokenStore::new();
        let (sub, other) = (42, 43);
        let access = Uuid::now_v7();
        let refresh = Uuid::now_v7();

        assert!(store.put_access(sub, access, &vo(), ttl()).await.unwrap());
        // 同一 jti 不覆盖。
        assert!(
            !store
                .put_access(sub, access, &serde_json::json!({}), ttl())
                .await
                .unwrap()
        );
        assert_eq!(store.get_access(sub, access).await.unwrap(), Some(vo()));
        // jti 属于别的 subject：按不存在处理。
        assert_eq!(store.get_access(other, access).await.unwrap(), None);

        assert!(
            store
                .put_refresh(sub, refresh, access, ttl())
                .await
                .unwrap()
        );
        // 原子认领：恰好一次拿到配对的 access jti，再认领即 None。
        assert_eq!(
            store.claim_refresh(sub, refresh).await.unwrap(),
            Some(access)
        );
        assert_eq!(store.claim_refresh(sub, refresh).await.unwrap(), None);

        // 撤销全部：access / refresh 两个前缀一起清，别的用户不受影响。
        let access2 = Uuid::now_v7();
        let refresh2 = Uuid::now_v7();
        let keep = Uuid::now_v7();
        store.put_access(sub, access2, &vo(), ttl()).await.unwrap();
        store
            .put_refresh(sub, refresh2, access2, ttl())
            .await
            .unwrap();
        store.put_access(other, keep, &vo(), ttl()).await.unwrap();
        store.revoke_all(sub).await.unwrap();
        assert_eq!(store.get_access(sub, access2).await.unwrap(), None);
        assert_eq!(store.claim_refresh(sub, refresh2).await.unwrap(), None);
        assert_eq!(store.get_access(other, keep).await.unwrap(), Some(vo()));

        // 单条删除。
        store.delete_access(other, keep).await.unwrap();
        assert_eq!(store.get_access(other, keep).await.unwrap(), None);
    }

    /// 过期即不可见：过期 access 读不到，过期 refresh 认领为 None 且被清掉。
    #[tokio::test]
    async fn memory_store_expires_entries() {
        let store = InMemoryTokenStore::new();
        let (sub, access, refresh) = (1, Uuid::now_v7(), Uuid::now_v7());
        store
            .put_access(sub, access, &vo(), Duration::ZERO)
            .await
            .unwrap();
        store
            .put_refresh(sub, refresh, access, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(store.get_access(sub, access).await.unwrap(), None);
        assert_eq!(store.claim_refresh(sub, refresh).await.unwrap(), None);
        assert!(store.lock().is_empty());
    }

    /// Redis 键名是历史契约（线上已有键），锁定形态。
    #[test]
    fn redis_key_shapes_are_stable() {
        let jti = Uuid::parse_str("018f4d7e-6b4c-7cc8-8000-3b9ac9e1f2a3").unwrap();
        assert_eq!(access_key(7, jti), format!("jwt:access:7:{jti}"));
        assert_eq!(refresh_key(7, jti), format!("jwt:refresh:7:{jti}"));
    }
}
