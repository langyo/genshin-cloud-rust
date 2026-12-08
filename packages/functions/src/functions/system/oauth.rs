use anyhow::{Result, anyhow};
use once_cell::sync::Lazy;
use std::net::SocketAddr;

use redis::{AsyncTypedCommands, SetOptions};
use sea_orm::{
    ActiveEnum,
    ActiveValue::{NotSet, Set},
    QueryOrder,
    prelude::*,
};

use _database::{DatabaseConnectionMap, models};
use _utils::{
    bcrypt::verify_password,
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::{Claims, EXPIRED_APPEND_DURATION, REFRESH_APPEND_DURATION, generate_token, verify_token},
    models::SysUserVO,
    types::{
        AccessPolicyItemEnum, AccessPolicyList, SystemActionLogAction, SystemUserRole,
        auth::{OauthAnonymousResponse, OauthLoginResponse, OauthScopeType, OauthTokenType},
    },
};

/// 基础设施错误（数据库 / Redis 等）不回传实现细节，统一为通用文案，
/// 避免向客户端暴露 SQL / 连接等内部信息。
fn internal_error(_err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("Internal server error")
}

/// 按用户的 access_policy 校验登录环境（IP / 设备）。
///
/// 数据源为 `sys_user_device` 表：
/// - `ip:same_last_ip`：请求 IP 必须等于该用户最近一次登录的 IP
/// - `dev:same_last_device`：请求 User-Agent 必须等于最近一次登录的设备
/// - `ip:block_disallow_ip` / `dev:block_disallow_device`：命中 `status != 0`
///   （禁用）的登记条目时拒绝
/// - 其余策略（允许列表、地区等）在当前数据模型下无对应存储，放行
/// - 无任何历史记录（首次登录）时，same_* 类策略放行
async fn check_access_policy(
    db: &DatabaseConnectionMap,
    user_id: i64,
    access_policy: &[AccessPolicyItemEnum],
    ip: SocketAddr,
    user_agent: &str,
) -> Result<()> {
    // 本地/测试环境可跳过全部登录环境策略（IP/设备绑定等）。
    if std::env::var("SKIP_ACCESS_POLICY").as_deref() == Ok("true") {
        return Ok(());
    }
    let db = &db.pg_conn;
    let last = models::system::sys_user_device::Entity::find_safety()
        .filter(models::system::sys_user_device::Column::UserId.eq(Some(user_id)))
        .order_by_desc(models::system::sys_user_device::Column::LastLoginTime)
        .one(db)
        .await
        .map_err(internal_error)?;

    for policy in access_policy {
        match policy {
            AccessPolicyItemEnum::IpSameLastIp => {
                if let Some(dev) = &last
                    && let Some(last_ip) = &dev.ipv4
                    && ip.ip().to_string() != *last_ip
                {
                    return Err(DomainError::Business(format!(
                        "Access denied: IP {} does not match the last login IP {last_ip}",
                        ip
                    ))
                    .into());
                }
            },
            AccessPolicyItemEnum::DevSameLastDevice => {
                if let Some(dev) = &last
                    && dev.device_id != *user_agent
                {
                    return Err(DomainError::Business(
                        "Access denied: device does not match the last login device".into(),
                    )
                    .into());
                }
            },
            AccessPolicyItemEnum::IpBlockDisallowIp => {
                let blocked = models::system::sys_user_device::Entity::find_safety()
                    .filter(models::system::sys_user_device::Column::UserId.eq(Some(user_id)))
                    .filter(models::system::sys_user_device::Column::Status.ne(0i32))
                    .filter(
                        models::system::sys_user_device::Column::Ipv4.eq(Some(ip.ip().to_string())),
                    )
                    .one(db)
                    .await
                    .map_err(internal_error)?;
                if blocked.is_some() {
                    return Err(DomainError::Business(format!(
                        "Access denied: IP {} is blocked",
                        ip
                    ))
                    .into());
                }
            },
            AccessPolicyItemEnum::DevBlockDisallowDevice => {
                let blocked = models::system::sys_user_device::Entity::find_safety()
                    .filter(models::system::sys_user_device::Column::UserId.eq(Some(user_id)))
                    .filter(models::system::sys_user_device::Column::Status.ne(0i32))
                    .filter(models::system::sys_user_device::Column::DeviceId.eq(user_agent))
                    .one(db)
                    .await
                    .map_err(internal_error)?;
                if blocked.is_some() {
                    return Err(
                        DomainError::Business("Access denied: device is blocked".into()).into(),
                    );
                }
            },
            // 允许列表 / 地区类策略：当前数据模型无对应存储，放行
            _ => {},
        }
    }
    Ok(())
}

/// 登录成功后登记设备（upsert `sys_user_device`：user_id + device_id 唯一）。
async fn record_device(
    db: &DatabaseConnectionMap,
    user_id: i64,
    ip: SocketAddr,
    user_agent: &str,
) -> Result<()> {
    let db = &db.pg_conn;
    let existing = models::system::sys_user_device::Entity::find_safety()
        .filter(models::system::sys_user_device::Column::UserId.eq(Some(user_id)))
        .filter(models::system::sys_user_device::Column::DeviceId.eq(user_agent))
        .one(db)
        .await?;

    let now = chrono::Utc::now().naive_utc();
    if let Some(dev) = existing {
        // 已有登记：仅刷新 IP / 最近登录时间。status（封禁状态）随
        // `dev.into()` 原样保留，不因成功登录被静默重置为 0。
        let mut am: models::system::sys_user_device::ActiveModel = dev.into();
        // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
        am.updater_id = Set(Some(user_id));
        am.ipv4 = Set(Some(ip.ip().to_string()));
        am.last_login_time = Set(Some(now));
        models::system::sys_user_device::Entity::update_safety(am)?
            .exec(db)
            .await?;
        return Ok(());
    }

    // 首次登记：status 初始化为 0（正常）。
    let am = models::system::sys_user_device::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        user_id: Set(Some(user_id)),
        device_id: Set(user_agent.to_string()),
        ipv4: Set(Some(ip.ip().to_string())),
        status: Set(0),
        last_login_time: Set(Some(now)),
    };
    // 并发首次登录同设备时，两次 check 都可能查不到（check-then-act
    // 竞态）；数据库唯一约束冲突（Postgres SQLSTATE 23505）由后插者
    // 触发，视为已登记成功，直接忽略。
    match models::system::sys_user_device::Entity::insert(am)
        .exec(db)
        .await
    {
        Ok(_) => Ok(()),
        Err(DbErr::Exec(RuntimeErr::SqlxError(err)))
            if matches!(
                err.as_ref(),
                sea_orm::sqlx::Error::Database(db_err)
                    if db_err.code().as_deref() == Some("23505")
            ) =>
        {
            Ok(())
        },
        Err(err) => Err(err.into()),
    }
}

/// 登录响应 `env` 字段来源（Java 契约：Spring active profile 的对应物）。
/// 读 `APP_ENV`（去空白、转小写），未设置或为空时默认 `dev`；生产部署应
/// 显式设置 `APP_ENV=prod`。
fn environment_id() -> String {
    std::env::var("APP_ENV")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "dev".to_string())
}

/// Java `AuthorizationServerConfiguration` tokenEnhancer 告警文案：
/// 设备或 IP 策略不命中时随 token 响应返回，放行但提示前端告警。
const DEVICE_ACCESS_WARNING_MESSAGE: &str = "账户登录设备或IP存在波动，请注意账号安全";

fn device_access_message(device_accessible: bool) -> String {
    if device_accessible {
        String::new()
    } else {
        DEVICE_ACCESS_WARNING_MESSAGE.to_string()
    }
}

/// 为用户签发 access/refresh token（含 Redis 会话存储，Redis 不可用时降级）。
///
/// access 与 refresh 使用**不同的 jti**（S2：access token 无法冒充 refresh），
/// Redis 键结构：
/// - `jwt:access:{uid}:{access_jti}` → 用户 VO JSON（受保护端点校验）
/// - `jwt:refresh:{uid}:{refresh_jti}` → 配对 access_jti 字符串（refresh
///   端点校验；轮换时据此吊销旧 access token）
async fn issue_token(
    db: &DatabaseConnectionMap,
    item: &models::system::sys_user::Model,
    device_accessible: bool,
) -> Result<OauthLoginResponse> {
    let access_jti = Uuid::now_v7();
    let refresh_jti = Uuid::now_v7();
    let now = chrono::Utc::now();
    let access_token = generate_token(
        now,
        item.id,
        access_jti,
        "access",
        chrono::Duration::days(15),
    )
    .await?;
    let refresh_token = generate_token(
        now,
        item.id,
        refresh_jti,
        "refresh",
        chrono::Duration::days(30),
    )
    .await?;

    let id = item.id;
    let vo: SysUserVO = item.clone().into();

    // Store token in Redis if available (graceful degradation for e2e mode
    // where Redis is not running — oauth_parse_token will fall back to
    // JWT + DB validation without Redis session lookup).
    if let Some(redis_client) = &db.redis_conn
        && let Ok(mut redis_conn) = redis_client.get_multiplexed_async_connection().await
    {
        let _ = redis_conn
            .set_options(
                format!("jwt:access:{}:{}", id, access_jti),
                serde_json::to_string(&vo)?,
                SetOptions::default()
                    .conditional_set(redis::ExistenceCheck::NX)
                    .with_expiration(redis::SetExpiry::EX(
                        EXPIRED_APPEND_DURATION.as_seconds_f32() as u64,
                    )),
            )
            .await;
        let _ = redis_conn
            .set_options(
                format!("jwt:refresh:{}:{}", id, refresh_jti),
                access_jti.to_string(),
                SetOptions::default()
                    .conditional_set(redis::ExistenceCheck::NX)
                    .with_expiration(redis::SetExpiry::EX(
                        REFRESH_APPEND_DURATION.as_seconds_f32() as u64,
                    )),
            )
            .await;
    }

    Ok(OauthLoginResponse {
        access_token,
        refresh_token,
        token_type: OauthTokenType::Bearer,
        expires_in: EXPIRED_APPEND_DURATION.as_seconds_f32() as i64,
        scope: OauthScopeType::All,
        jti: access_jti,
        // Java 契约（AuthorizationServerConfiguration additionalInfo）：
        // 前端 `SysToken` 依赖 userId / userRoles 恢复用户态与权限掩码；
        // env / message 为必有字符串字段（null 会破坏前端契约）。
        user_id: id,
        user_roles: vec![role_code(item.role_id)],
        env: Some(environment_id()),
        message: Some(device_access_message(device_accessible)),
    })
}

/// SystemUserRole → Java `RoleEnum` code（前端 `RoleTypeEnum` 契约）。
///
/// 代码必须与 Java `RoleEnum`（`genshin-map-data-system-model` 的 `RoleEnum.java`）
/// 逐字一致：`userRoles` 随登录 / 刷新响应发给前端，前端按 code 查权限掩码
/// （`ROLE_MASK_MAP[role.code]`、`HIDDEN_FLAG_BINARY_MASK`），对不上的 code 得到
/// `undefined` 掩码。`MAP_NEIGUI` 是测试打点员的历史名——Java 与前端
/// （`RoleTypeEnum.MAP_BETA`，2026-04 起）都已改用 `MAP_BETA`，这里不再签发。
fn role_code(role: _utils::types::SystemUserRole) -> String {
    match role {
        _utils::types::SystemUserRole::Admin => "ADMIN",
        _utils::types::SystemUserRole::MapManager => "MAP_MANAGER",
        _utils::types::SystemUserRole::MapBeta => "MAP_BETA",
        _utils::types::SystemUserRole::MapPunctuate => "MAP_PUNCTUATE",
        _utils::types::SystemUserRole::MapUser => "MAP_USER",
        _utils::types::SystemUserRole::Visitor => "VISITOR",
    }
    .to_string()
}

async fn oauth_password_login_inner(
    db: &DatabaseConnectionMap,
    item: models::system::sys_user::Model,
    password_raw: String,
    ip: SocketAddr,
    user_agent: &str,
) -> Result<OauthLoginResponse> {
    if !verify_password(password_raw, item.password.clone())? {
        return Err(DomainError::Business("Invalid username or password".into()).into());
    }

    // 身份验证通过后，按用户的 access_policy 校验登录环境。
    // Java `AuthorizationServerConfiguration.checkDeviceAccess`：策略不命中只
    // 影响提示信息与审计日志，登录仍然成功 —— 对齐为「警告放行」而非拒绝。
    let policy: Vec<_> = item.access_policy.clone().map(|a| a.0).unwrap_or_default();
    let device_accessible = match check_access_policy(db, item.id, &policy, ip, user_agent).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(user_id = item.id, error = %e, "access policy violation (allowed through, Java-compatible)");
            false
        },
    };

    issue_token(db, &item, device_accessible).await
}

/// 匿名（client_credentials）身份 VO：id=0 + VISITOR 角色。
///
/// `AuthInfo::is_anonymous` / `require_non_anonymous`（jwt.rs）只按
/// `info.id == 0` 判定，因此构造 id=0 即自动实现：只读接口放行、
/// 写操作（require_non_anonymous）拒绝。
fn anonymous_vo() -> SysUserVO {
    SysUserVO {
        id: 0,
        username: "anonymous".into(),
        nickname: None,
        qq: None,
        phone: None,
        logo: None,
        role_id: SystemUserRole::Visitor,
        access_policy: AccessPolicyList(vec![]),
        remark: None,
    }
}

pub async fn oauth_parse_token(
    db: &DatabaseConnectionMap,
    token: String,
) -> Result<(SysUserVO, Claims)> {
    let claims = verify_token(&token).await?;

    // S2：refresh token 不得当 access token 使用。旧令牌无 token_type
    // 声明（None），走下方 access key 校验路径，保持兼容。
    if claims.token_type.as_deref() == Some("refresh") {
        return Err(DomainError::Business(
            "Refresh token cannot be used as an access token".into(),
        )
        .into());
    }

    // S1：会话校验。Redis key 命中 → 放行；key 明确不存在 → 会话已被吊销
    // （登出/踢出/改密/刷新轮换删除），必须拒绝；仅当 Redis 连接/命令失败
    // （无法判定存在性）或未配置连接时降级 DB 校验。REDIS_REQUIRED=true 时
    // 无论连接失败还是 db.redis_conn 为 None 一律 fail-closed，与
    // oauth_refresh_token 保持一致。
    let redis_required = std::env::var("REDIS_REQUIRED").as_deref() == Ok("true");
    match &db.redis_conn {
        Some(redis_client) => {
            let key = format!("jwt:access:{}:{}", claims.sub, claims.jti);
            match redis_client.get_multiplexed_async_connection().await {
                Ok(mut redis_conn) => match redis_conn.get::<String>(key).await {
                    // 会话命中：以 Redis 中缓存的 VO 为准
                    Ok(Some(item)) => return parse_cached_payload(&item, &claims),
                    // 键明确不存在 = 吊销已生效（登出/踢出/改密/刷新轮换）
                    Ok(None) => return Err(DomainError::Business("Token revoked".into()).into()),
                    // Redis 命令失败（连接中断等）→ 无法判定存在性
                    Err(_) if redis_required => {
                        return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
                    },
                    Err(_) => {},
                },
                // Redis 连接失败 → 无法判定存在性
                Err(_) if redis_required => {
                    return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
                },
                Err(_) => {},
            }
        },
        None if redis_required => {
            return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
        },
        None => {},
    }

    // 匿名身份（sub=0）不需要也不能查库（库中无 id=0 用户），直接构造匿名 VO。
    if claims.sub == 0 {
        return Ok((anonymous_vo(), claims));
    }

    // Fallback: look up user from DB by the JWT subject (user_id)
    let user = models::system::sys_user::Entity::find()
        .filter(models::system::sys_user::Column::Id.eq(claims.sub))
        .filter(models::system::sys_user::Column::DelFlag.eq(false))
        .one(&db.pg_conn)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| DomainError::Business("User not found for token".into()))?;
    Ok((user.into(), claims))
}

/// 解析 Redis 中缓存的 access payload：`{"anon":true}`（client_credentials
/// 发牌）→ 构造匿名 VO；否则按 `SysUserVO` 反序列化用户 VO。
fn parse_cached_payload(item: &str, claims: &Claims) -> Result<(SysUserVO, Claims)> {
    let value: serde_json::Value = serde_json::from_str(item)?;
    if value.get("anon").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok((anonymous_vo(), claims.clone()));
    }
    Ok((serde_json::from_value::<SysUserVO>(value)?, claims.clone()))
}

/// 登录暴力破解限流：按 IP 固定窗口（每分钟最多 5 次失败的密码登录尝试，
/// 窗口自首次失败起算，不随后续失败滑动）。只计数失败尝试（成功登录不
/// 消耗额度），窗口过后自动重置。
///
/// 计数优先走 Redis（key `login_fail:{ip}`，自首次失败起 60 秒的固定窗口，
/// SET NX EX + INCR 模式）：
/// 多实例部署共享同一计数，攻击者无法靠打 N 个副本把额度放大 N 倍。Redis
/// 不可用/命令失败时降级为进程内 HashMap（保留原有单实例行为，避免 Redis
/// 抖动导致全站拒绝登录）。
const LOGIN_RATE_LIMIT_PER_MINUTE: u32 = 5;
const LOGIN_RATE_LIMIT_WINDOW_SECS: u64 = 60;

static LOGIN_FAILURES: Lazy<std::sync::Mutex<std::collections::HashMap<String, (u32, i64)>>> =
    Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 清理窗口已过期的限流条目（防止 `LOGIN_FAILURES` 按唯一 IP 无限累积）。
fn sweep_stale_login_failures(map: &mut std::collections::HashMap<String, (u32, i64)>, now: i64) {
    map.retain(|_, (_, window_start)| {
        now.saturating_sub(*window_start) < LOGIN_RATE_LIMIT_WINDOW_SECS as i64
    });
}

/// 两条路径（Redis 与进程内兜底）统一为**固定窗口**：自**首次失败**起 60 秒
/// 内持续计数，窗口起点不随后续失败滑动。此前的「时钟分钟桶」实现（本地，
/// `now / 60` 分桶）会在分钟边界把计数清零——5 次失败跨过整分后第 6 次
/// 放行（CI 无 Redis 走本路径时为确定性抖动源）；Redis 侧曾用无条件
/// EXPIRE 续期，把窗口劣化为随每次失败滑动的滚动窗口，与本地路径不一致。
///
/// Redis 侧失败计数。返回 `None` 表示 Redis 不可用/命令失败，由调用方降级
/// 到进程内 HashMap。
///
/// `record=true` 用 SET NX + INCR 模式写入：`SET key 1 NX EX 60` 原子创建
/// 窗口（并发首击不会重复建键），已有键则 INCR 累加且**不**续期（保持首次
/// 失败锚定的固定窗口）；仅当 INCR 返回 1（键在 SET 与 INCR 之间恰好过期、
/// 被 INCR 重建为无 TTL 的键）时补设一次过期，防止计数键永不过期。
async fn login_failure_count_redis(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    record: bool,
) -> Option<u32> {
    let client = db.redis_conn.as_ref()?;
    let mut conn = client.get_multiplexed_async_connection().await.ok()?;
    // 关键 key 只取 IP（不含端口）
    let key = format!("login_fail:{}", ip.ip());
    if record {
        let created: bool = redis::cmd("SET")
            .arg(&key)
            .arg(1)
            .arg("NX")
            .arg("EX")
            .arg(LOGIN_RATE_LIMIT_WINDOW_SECS)
            .query_async(&mut conn)
            .await
            .ok()?;
        let count: u32 = if created {
            1
        } else {
            let n: i64 = redis::cmd("INCR")
                .arg(&key)
                .query_async(&mut conn)
                .await
                .ok()?;
            // 仅当 INCR 返回 1（键在 SET 与 INCR 之间恰好过期、被 INCR 重建
            // 为无 TTL 的键）时补一次 EXPIRE；无条件续期会把窗口劣化为随
            // 每次失败滑动的滚动窗口，与本地兜底的「锚定首次失败」固定
            // 窗口语义不一致。
            if n == 1 {
                let _: i64 = redis::cmd("EXPIRE")
                    .arg(&key)
                    .arg(LOGIN_RATE_LIMIT_WINDOW_SECS)
                    .query_async(&mut conn)
                    .await
                    .ok()?;
            }
            n.max(0) as u32
        };
        Some(count)
    } else {
        let count: i64 = redis::cmd("GET")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .ok()?;
        Some(count.max(0) as u32)
    }
}

/// 限流检查主入口：Redis 可用时以 Redis 计数为准（跨实例一致），Redis 不可
/// 用时降级到进程内 map（保留原单实例行为）。
async fn check_login_rate_limit(db: &DatabaseConnectionMap, ip: SocketAddr) -> Result<()> {
    match login_failure_count_redis(db, ip, false).await {
        Some(count) if count >= LOGIN_RATE_LIMIT_PER_MINUTE => Err(DomainError::Business(
            "Too many failed login attempts; try again in a minute".into(),
        )
        .into()),
        Some(_) => Ok(()),
        None => check_login_rate_limit_local(ip),
    }
}

/// 进程内 HashMap 兜底实现（Redis 不可用时的降级路径）。
fn check_login_rate_limit_local(ip: SocketAddr) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let mut map = LOGIN_FAILURES.lock().unwrap();
    sweep_stale_login_failures(&mut map, now);
    // 同 login_failure_count_redis：key 仅取 IP 不含临时端口
    let entry = map.entry(ip.ip().to_string()).or_insert((0, now));
    if now.saturating_sub(entry.1) >= LOGIN_RATE_LIMIT_WINDOW_SECS as i64 {
        *entry = (0, now);
    }
    if entry.0 >= LOGIN_RATE_LIMIT_PER_MINUTE {
        return Err(DomainError::Business(
            "Too many failed login attempts; try again in a minute".into(),
        )
        .into());
    }
    Ok(())
}

/// 失败计数入口：Redis 可用时写 Redis，不可用时降级到进程内 map。
async fn record_login_failure(db: &DatabaseConnectionMap, ip: SocketAddr) {
    if login_failure_count_redis(db, ip, true).await.is_some() {
        return;
    }
    record_login_failure_local(ip);
}

/// 进程内 HashMap 兜底实现（Redis 不可用时的降级路径）。
fn record_login_failure_local(ip: SocketAddr) {
    let now = chrono::Utc::now().timestamp();
    let mut map = LOGIN_FAILURES.lock().unwrap();
    sweep_stale_login_failures(&mut map, now);
    // 同 check_login_rate_limit_local：key 仅取 IP 不含临时端口
    let entry = map.entry(ip.ip().to_string()).or_insert((0, now));
    if now.saturating_sub(entry.1) >= LOGIN_RATE_LIMIT_WINDOW_SECS as i64 {
        *entry = (0, now);
    }
    entry.0 += 1;
}

/// 写登录审计日志（成功/失败统一入口）。失败路径（限流命中、用户不存在、
/// QQ 未注册、密码错误）同样落库保证审计完整；user_id 未知时记 None。
/// 审计写入失败不影响登录主流程（调用方按需忽略/透传）。
async fn record_login_log(
    db: &DatabaseConnectionMap,
    user_id: Option<i64>,
    ip: SocketAddr,
    user_agent: &str,
    is_error: bool,
) -> Result<()> {
    models::system::sys_action_log::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置；操作者即登录主体
        //（未知用户名的失败登录记 0）
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(Some(chrono::Utc::now().naive_utc())),
        creator_id: Set(Some(user_id.unwrap_or(0))),
        updater_id: Set(Some(user_id.unwrap_or(0))),
        del_flag: Set(false),
        user_id: Set(user_id),
        ipv4: Set(Some(ip.ip().to_string())),
        device_id: Set(user_agent.to_string()),
        // 列是自由字符串（Java `String action`）；本仓库只写 "LOGIN"。
        action: Set(SystemActionLogAction::Login.to_value()),
        is_error: Set(is_error),
        // Java 登录日志的 extraData 形态：`{"accessPaths":[{policy, passed}]}`
        //（AccessPathVo 的两个字段，SysUserDeviceService.java:113-120 追加策略
        // 判定、AuthorizationServerConfiguration.java:81-84 写入）。本仓库未
        // 实装设备风控策略链，恒为空列表；extraData 本身可容纳任意 JSON 对象
        //（Java `Map<String, Object>`，缺省 `{}`）。
        extra_data: Set(Some(serde_json::json!({"accessPaths": []}))),
    }
    .insert(&db.pg_conn)
    .await
    .map_err(internal_error)?;
    Ok(())
}

pub async fn oauth_password_login(
    db: &DatabaseConnectionMap,
    username: String,
    password_raw: String,
    ip: SocketAddr,
    user_agent: String,
) -> Result<OauthLoginResponse> {
    // 限流检查在用户名查询之前：避免攻击者用无效用户名做无代价探测。
    if let Err(e) = check_login_rate_limit(db, ip).await {
        // 限流命中同样写失败审计日志（user_id 未知，记 None）
        let _ = record_login_log(db, None, ip, &user_agent, true).await;
        return Err(e);
    }

    let item = models::system::sys_user::Entity::find()
        .filter(models::system::sys_user::Column::DelFlag.eq(false))
        .filter(models::system::sys_user::Column::Username.eq(username))
        .one(&db.pg_conn)
        .await
        .map_err(internal_error)?;
    let Some(item) = item else {
        // 与“密码错误”返回同一文案并同样计入失败限流，
        // 避免用户名枚举与无代价探测。
        record_login_failure(db, ip).await;
        // 用户不存在同样写失败审计日志（user_id 未知，记 None）
        let _ = record_login_log(db, None, ip, &user_agent, true).await;
        return Err(DomainError::Business("Invalid username or password".into()).into());
    };
    let user_id = item.id;

    let ret = oauth_password_login_inner(db, item, password_raw, ip, &user_agent).await;

    if ret.is_err() {
        record_login_failure(db, ip).await;
    } else {
        // 登录成功：登记设备（幂等 upsert）
        let _ = record_device(db, user_id, ip, &user_agent).await;
    }

    // 成功/失败（密码错误）统一写审计日志
    record_login_log(db, Some(user_id), ip, &user_agent, ret.is_err()).await?;

    ret
}

// ── OAuth 客户端鉴权（`/oauth/token` 的调用方凭据）────────────────────────
//
// Java 的令牌端点要求**每一类 grant** 都先过客户端鉴权：凭据来自
// `Authorization: Basic base64(client_id:client_secret)` 或请求参数
// `client_id` / `client_secret`（`allowFormAuthenticationForClients()`），对照
// `oauth_client_details` 表校验。下面的类型与函数是这条链路里不含 HTTP 的部分；
// 解析请求、按通道映射响应在 `routes::system::oauth`。

/// 客户端凭据的来源通道。Java 对两个通道的鉴权失败给出**不同响应**（Basic →
/// `BasicAuthenticationEntryPoint`，参数 → `OAuth2AuthenticationEntryPoint`），
/// 因此鉴权结果之外还要把通道带回给路由层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientCredentialsChannel {
    /// `Authorization: Basic base64(client_id:client_secret)`
    Basic,
    /// 请求参数 `client_id` / `client_secret`（query / 表单 / multipart）
    RequestParameter,
}

/// 请求携带的客户端凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub channel: ClientCredentialsChannel,
}

/// 客户端鉴权失败。两种失败都**拒绝签发**（fail-closed），区别只在运维语义：
/// 凭据问题是普通的客户端错误，查询失败是需要告警的基础设施故障。
#[derive(Debug)]
pub enum OauthClientAuthError {
    /// `oauth_client_details` 里没有这个 `client_id`（或该行已逻辑删除）。
    /// Java 的参数通道把它与「密钥错误」分成两条文案（`客户端不存在` /
    /// `Bad client credentials`），路由层据此给出不同的响应体与 challenge。
    UnknownClient,
    /// 客户端存在，但密钥错误，或存储的密钥不是本实现支持的编码。
    InvalidCredentials,
    /// `oauth_client_details` 查询失败（表不存在、连接错误、行无法反序列化……）。
    /// 绝不能退化成「放行」：表缺失 / 空表意味着没人能登录，而不是人人都能登录。
    Lookup(anyhow::Error),
}

/// 通过客户端鉴权的调用方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedClient {
    pub client_id: String,
    /// Java `OauthClientDetailsDto.getAuthorizedGrantTypes()` 的原始逗号串；
    /// 未配置（NULL / 空白）拒绝一切 grant（见 [`client_may_use_grant`]）。
    authorized_grant_types: Option<String>,
    /// 客户端登记的 scope 原始串（Java `BaseClientDetails.getScope()` 的来源）。
    scope: Option<String>,
}

impl AuthenticatedClient {
    /// 该客户端是否被允许使用 `grant_type`（见 [`client_may_use_grant`]）。
    pub fn authorize_grant(&self, grant_type: &str) -> Result<(), String> {
        if client_may_use_grant(self.authorized_grant_types.as_deref(), grant_type) {
            Ok(())
        } else {
            // Java `AbstractOAuth2TokenGranter.validateGrantType` 的异常文案
            Err(format!("Unauthorized grant type: {grant_type}"))
        }
    }

    /// 客户端登记的 scope 原始串（`invalid_scope` 响应体的 `scope` 字段原样回传）。
    pub fn registered_scope(&self) -> &str {
        self.scope.as_deref().unwrap_or("")
    }

    /// 请求的 scope 里客户端未登记的那些项，按出现顺序、去重。
    ///
    /// Java 实测口径：请求串按 `String.split(" ")` 切分（逗号不是分隔符，`"all,nope"`
    /// 是一个整体；末尾的空串被丢弃，开头的空串保留——`" all"` 里就有一个空名
    /// 的未知项），逐项对照客户端登记的 scope（逗号 / 空白分隔），未登记的项以
    /// 逗号拼接进 `Invalid scope: …` 文案。请求未带 scope 时为空（取客户端默认）。
    pub fn unknown_scopes<'a>(&self, requested: Option<&'a str>) -> Vec<&'a str> {
        let Some(requested) = requested else {
            return Vec::new();
        };
        let registered: std::collections::HashSet<&str> = self
            .registered_scope()
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let mut unknown: Vec<&str> = Vec::new();
        for token in java_split_on_space(requested) {
            if !registered.contains(token) && !unknown.contains(&token) {
                unknown.push(token);
            }
        }
        unknown
    }
}

/// Java `String.split(" ")` 的结果：按单个空格切分，末尾的空串丢弃，其余（含开头
/// 与中间的空串）保留。
fn java_split_on_space(value: &str) -> Vec<&str> {
    let mut tokens: Vec<&str> = value.split(' ').collect();
    while tokens.last().is_some_and(|token| token.is_empty()) {
        tokens.pop();
    }
    tokens
}

/// `authorized_grant_types` 是否放行 `grant_type`。
///
/// Java `AbstractOAuth2TokenGranter.validateGrantType`：`authorizedGrantTypes`
/// 非空且不含 `grantType` 才拒绝——但本仓库的 `OauthClientDetailsDto` 对 NULL
/// 列直接 NPE（500），对空串 `split(",")` 得到 `[""]` 而拒绝一切 grant；
/// 也就是说在 Java 上未配置的客户端行**发不出任何 token**。这里对 NULL /
/// 空白同样按拒绝处理（fail-closed），而不是套用 Spring `BaseClientDetails`
/// 的「未配置 = 不限制」——放行会让一行没配 grant 的客户端拿到所有 grant。
///
/// 配置后按逗号拆分，逐项去空白后精确比对。逗号后的空白 Java 不剔除
/// （`"password, refresh_token"` 里的 `" refresh_token"` 永远匹配不上），
/// 这里剔除。
pub fn client_may_use_grant(authorized_grant_types: Option<&str>, grant_type: &str) -> bool {
    let Some(list) = authorized_grant_types
        .map(str::trim)
        .filter(|l| !l.is_empty())
    else {
        return false;
    };
    list.split(',')
        .map(str::trim)
        .any(|granted| granted == grant_type)
}

/// 拆出 Spring 委托式 PasswordEncoder 的 `{id}encoded` 两段。前缀必须位于串首
/// （Spring `DelegatingPasswordEncoder.extractId` 取第一个 `{`）。
fn delegating_encoder_parts(stored: &str) -> Option<(&str, &str)> {
    if !stored.starts_with('{') {
        return None;
    }
    let end = stored.find('}')?;
    Some((&stored[1..end], &stored[end + 1..]))
}

/// 常数时间相等比较：长度差异并入累加器而不是提前返回，逐字节比较不短路。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: usize = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = usize::from(a.get(i).copied().unwrap_or(0));
        let y = usize::from(b.get(i).copied().unwrap_or(0));
        diff |= x ^ y;
    }
    diff == 0
}

/// 校验客户端密钥，语义对齐 Spring
/// `PasswordEncoderFactories.createDelegatingPasswordEncoder()`（Java
/// `WebSecurityConfiguration` 的 `PasswordEncoder` bean，客户端密钥与用户口令
/// 同一套编码）：
///
/// - `{noop}`：`NoOpPasswordEncoder`，密钥原文相等（这里用常数时间比较加固）；
/// - `{bcrypt}`：`BCryptPasswordEncoder`，接受 `$2a$` / `$2b$` / `$2y$`；
/// - 其余（无前缀、未知前缀、空串）一律判负。
///
/// 只支持这两种是有意的收敛：Spring 另登记了 sha256 / pbkdf2 / scrypt / argon2
/// 等前缀，用到它们的客户端行在此处会被判为无效客户端（Java 对无前缀 /
/// 未知前缀则是抛 `IllegalArgumentException` → 500）。部署前请确认客户端行的
/// 密钥前缀是 `{noop}` 或 `{bcrypt}`（见 `deploy/README.md`）。
///
/// **阻塞**：`{bcrypt}` 分支是一次完整的 bcrypt 运算（默认 cost 12 约数百毫秒
/// CPU），异步调用方须经 `spawn_blocking`，见 [`authenticate_oauth_client`]。
pub fn verify_client_secret(raw_secret: &str, stored_secret: &str) -> bool {
    let Some((scheme, encoded)) = delegating_encoder_parts(stored_secret) else {
        return false;
    };
    match scheme {
        "noop" => constant_time_eq(raw_secret.as_bytes(), encoded.as_bytes()),
        "bcrypt" => bcrypt::verify(raw_secret, encoded).unwrap_or(false),
        _ => false,
    }
}

/// 按 `client_id` 读取客户端鉴权所需的列（`ClientAuthRow` 投影）。
///
/// 软删除的行视为不存在——Java `BaseEntity.delFlag` 带 `@TableLogic`，
/// MyBatis-Plus 的 `selectOne` 自动追加 `del_flag = false`，对应本仓库的
/// `find_safety()`。查询错误原样上抛（保留原始 `DbErr`，只进服务端日志、
/// 绝不回传客户端），由调用方 fail-closed。
pub async fn load_oauth_client(
    db: &DatabaseConnectionMap,
    client_id: &str,
) -> Result<Option<models::system::oauth_client_details::ClientAuthRow>> {
    use _utils::db_operations::SafeEntityTrait;

    use models::system::oauth_client_details::{ClientAuthRow, Column, Entity};

    Entity::find_safety()
        .filter(Column::ClientId.eq(client_id))
        .into_partial_model::<ClientAuthRow>()
        .one(&db.pg_conn)
        .await
        .map_err(anyhow::Error::new)
}

/// `/oauth/token` 的客户端鉴权：查行 → 校验密钥。失败一律返回
/// [`OauthClientAuthError`]，绝不产出 [`AuthenticatedClient`]。
///
/// 密钥校验放进 `spawn_blocking`：bcrypt 是同步 CPU 运算，直接在 executor 线程
/// 上跑会在并发登录时占住 worker。任务 panic / 被取消同样判负。
pub async fn authenticate_oauth_client(
    db: &DatabaseConnectionMap,
    credentials: &ClientCredentials,
) -> std::result::Result<AuthenticatedClient, OauthClientAuthError> {
    let row = load_oauth_client(db, &credentials.client_id)
        .await
        .map_err(OauthClientAuthError::Lookup)?
        .ok_or(OauthClientAuthError::UnknownClient)?;

    let raw_secret = credentials.client_secret.clone();
    let stored_secret = row.client_secret;
    let verified =
        tokio::task::spawn_blocking(move || verify_client_secret(&raw_secret, &stored_secret))
            .await
            .unwrap_or(false);
    if !verified {
        return Err(OauthClientAuthError::InvalidCredentials);
    }
    Ok(AuthenticatedClient {
        client_id: row.client_id,
        authorized_grant_types: row.authorized_grant_types,
        scope: row.scope,
    })
}

/// 把请求中的 scope 字符串映射为 `OauthScopeType`。
/// 当前仅支持 `all`（默认，大小写不敏感）；未知 scope 直接拒绝，避免
/// 静默降级为全局权限。
pub fn map_scope(scope: &str) -> Result<OauthScopeType> {
    let normalized = scope.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "" | "all" => Ok(OauthScopeType::All),
        other => Err(DomainError::Business(format!("Unsupported scope: {other}")).into()),
    }
}

pub async fn oauth_client_credentials(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    scope: String,
) -> Result<OauthAnonymousResponse> {
    // 公开端点限流：每 IP 每分钟最多 60 次匿名发牌（签发含 JWT 生成，
    // 不限量时是公开的 CPU 消耗面）。
    super::rate_limit::enforce_ip_rate_limit(db, "oauth_cc", ip, 60, 60).await?;
    // 使用系统匿名用户 id = 0 表示客户端凭据/匿名访问
    let id: i64 = 0;

    let scope_enum = map_scope(&scope)?;

    // access/refresh 用不同 jti 并带 token_type 声明（与 issue_token 一致）
    let access_jti = Uuid::now_v7();
    let refresh_jti = Uuid::now_v7();
    let now = chrono::Utc::now();
    let access_token =
        generate_token(now, id, access_jti, "access", chrono::Duration::days(15)).await?;
    let _refresh_token =
        generate_token(now, id, refresh_jti, "refresh", chrono::Duration::days(30)).await?;

    // Redis 不可用时静默跳过（与 issue_token 一致）：降级模式下
    // `oauth_parse_token` 对 sub=0 特判构造匿名 VO，不发 Redis 键也能解析；
    // REDIS_REQUIRED=true 的 fail-closed 语义由解析侧（oauth_parse_token）保证。
    if let Some(redis_client) = &db.redis_conn
        && let Ok(mut redis_conn) = redis_client.get_multiplexed_async_connection().await
    {
        // 对于匿名/客户端凭据，存储一个空的 payload 或简单标记
        let payload = serde_json::to_string(&serde_json::json!({"anon": true}))?;

        let _ = redis_conn
            .set_options(
                format!("jwt:access:{}:{}", id, access_jti),
                payload,
                SetOptions::default()
                    .conditional_set(redis::ExistenceCheck::NX)
                    .with_expiration(redis::SetExpiry::EX(
                        EXPIRED_APPEND_DURATION.as_seconds_f32() as u64,
                    )),
            )
            .await;
        let _ = redis_conn
            .set_options(
                format!("jwt:refresh:{}:{}", id, refresh_jti),
                access_jti.to_string(),
                SetOptions::default()
                    .conditional_set(redis::ExistenceCheck::NX)
                    .with_expiration(redis::SetExpiry::EX(
                        REFRESH_APPEND_DURATION.as_seconds_f32() as u64,
                    )),
            )
            .await;
    }

    Ok(OauthAnonymousResponse {
        access_token,
        token_type: OauthTokenType::Bearer,
        expires_in: EXPIRED_APPEND_DURATION.as_seconds_f32() as i64,
        scope: scope_enum,
        jti: access_jti,
    })
}

/// 生成 JWKS（JSON Web Key Set），向第三方分发当前 JWT 密钥的公钥信息。
///
/// 签名算法由 `JWT_RSA_PRIVATE_KEY_PEM` 决定：配置了 RSA 私钥时签发 RS256
/// 并以 `kty: RSA` 公布公钥；否则维持 HS256，以 `kty: oct` 公布 HMAC 密钥
/// （RFC 7517 §6.4）。
pub async fn do_jwks() -> Result<serde_json::Value> {
    _utils::jwt::jwks()
}

pub async fn oauth_refresh(
    db: &DatabaseConnectionMap,
    refresh_token: String,
    ip: SocketAddr,
    user_agent: String,
) -> Result<OauthLoginResponse> {
    // 公开端点限流：每 IP 每分钟最多 60 次刷新尝试（refresh_token 是
    // 可猜测凭据，先于任何 JWT 验签/DB 工作拒绝滥用）。
    super::rate_limit::enforce_ip_rate_limit(db, "oauth_refresh", ip, 60, 60).await?;
    // 验证传入的 refresh token 并获取 claims
    let claims = verify_token(&refresh_token).await?;

    // S2：只接受 refresh 类型令牌。access token 直接拒绝；旧格式令牌
    // （无 token_type 声明）一律拒绝，强制重新登录（旧格式即本漏洞来源）。
    if claims.token_type.as_deref() != Some("refresh") {
        return Err(DomainError::Business("Not a refresh token".into()).into());
    }

    // 匿名身份（sub=0）从不签发 refresh token（OauthAnonymousResponse 无
    // refresh_token 字段），提前拒绝，避免查询不存在的用户行。
    if claims.sub == 0 {
        return Err(DomainError::Business("Anonymous identity cannot be refreshed".into()).into());
    }

    let user = models::system::sys_user::Entity::find_safety_by_id(claims.sub)
        .one(&db.pg_conn)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| DomainError::Business("User not found".into()))?;
    let vo: SysUserVO = user.clone().into();

    // 与登录一致地校验 access_policy（IP / 设备绑定策略）：对齐 Java
    // `checkDeviceAccess`（token enhancer 对所有签发路径生效）—— 策略违规
    // 只影响审计日志与提示信息，登录/刷新仍然成功（「警告放行」）。
    // 无策略用户（空 policy）天然放行；SKIP_ACCESS_POLICY=true 时跳过。
    let policy: Vec<_> = user.access_policy.clone().map(|a| a.0).unwrap_or_default();
    let device_accessible = match check_access_policy(db, user.id, &policy, ip, &user_agent).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(user_id = user.id, error = %e, "access policy violation (allowed through, Java-compatible)");
            false
        },
    };

    // 降级策略（与 oauth_parse_token 一致，补齐与密码登录 issue_token 的
    // 对齐，M1）：
    // - Redis 可达：原子 GETDEL 轮换（旧 refresh 立即作废，吊销旧 access）；
    // - REDIS_REQUIRED=true 且 Redis 不可达：fail-closed，拒绝刷新；
    // - REDIS_REQUIRED=false 且 Redis 不可达：降级为「只验 JWT 签名 +
    //   token_type + 用户存在」，**不轮换**（旧 refresh token 仍有效），
    //   直接签发新 token 对（issue_token 内部同样静默跳过 Redis 存储）。
    let redis_required = std::env::var("REDIS_REQUIRED").as_deref() == Ok("true");
    let redis_conn = match &db.redis_conn {
        Some(client) => match client.get_multiplexed_async_connection().await {
            Ok(conn) => Some(conn),
            Err(_) if redis_required => {
                return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
            },
            Err(_) => None,
        },
        None if redis_required => {
            return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
        },
        None => None,
    };
    let Some(mut redis_conn) = redis_conn else {
        return issue_token(db, &user, device_accessible).await;
    };

    // 原子 claim 旧 refresh key（GETDEL）：返回 None 说明 key 已不存在
    // （已被轮换/吊销/登出），拒绝重放；同时取出配对 access_jti。
    let refresh_key = format!("jwt:refresh:{}:{}", claims.sub, claims.jti);
    let old_access_jti: Option<String> = redis_conn
        .get_del(&refresh_key)
        .await
        .map_err(internal_error)?;
    if old_access_jti.is_none() {
        return Err(DomainError::Business("Refresh token not found or already used".into()).into());
    }

    // 吊销旧 access token（其 jti 记录在 refresh key 的 value 中）
    if let Some(old_access_jti) = old_access_jti.as_deref()
        && !old_access_jti.is_empty()
    {
        let _deleted: usize = redis_conn
            .del(format!("jwt:access:{}:{}", claims.sub, old_access_jti))
            .await
            .map_err(internal_error)?;
    }

    // 生成新的 jti 和 token（旧 refresh 已作废：轮换后立即失效）
    let new_access_jti = Uuid::now_v7();
    let new_refresh_jti = Uuid::now_v7();
    let now = chrono::Utc::now();
    let access_token = generate_token(
        now,
        claims.sub,
        new_access_jti,
        "access",
        chrono::Duration::days(15),
    )
    .await?;
    let refresh_token_new = generate_token(
        now,
        claims.sub,
        new_refresh_jti,
        "refresh",
        chrono::Duration::days(30),
    )
    .await?;

    // 写入新的 access/refresh 条目（payload 取 DB 最新用户信息，
    // 不再依赖旧 access key 的缓存内容）
    let access_key = format!("jwt:access:{}:{}", claims.sub, new_access_jti);
    let refresh_key_new = format!("jwt:refresh:{}:{}", claims.sub, new_refresh_jti);

    redis_conn
        .set_options(
            &access_key,
            serde_json::to_string(&vo)?,
            SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(
                    EXPIRED_APPEND_DURATION.as_seconds_f32() as u64,
                )),
        )
        .await
        .map_err(internal_error)?;

    redis_conn
        .set_options(
            &refresh_key_new,
            new_access_jti.to_string(),
            SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(
                    REFRESH_APPEND_DURATION.as_seconds_f32() as u64,
                )),
        )
        .await
        .map_err(internal_error)?;

    Ok(OauthLoginResponse {
        access_token,
        refresh_token: refresh_token_new,
        token_type: OauthTokenType::Bearer,
        expires_in: EXPIRED_APPEND_DURATION.as_seconds_f32() as i64,
        scope: OauthScopeType::All,
        jti: new_access_jti,
        user_id: claims.sub,
        user_roles: vec![role_code(user.role_id)],
        env: Some(environment_id()),
        message: Some(device_access_message(device_accessible)),
    })
}

#[cfg(test)]
mod client_auth_tests {
    use super::*;

    #[test]
    fn device_access_message_matches_java_branches() {
        assert_eq!(device_access_message(true), "");
        assert_eq!(
            device_access_message(false),
            "账户登录设备或IP存在波动，请注意账号安全"
        );
    }

    /// `bcrypt` crate 自带的公开测试向量（cost 4 / 5，跨实现可验）：不是任何
    /// 环境的真实凭据。
    const BCRYPT_PASSWORD: &str = "$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96";
    const BCRYPT_HORSE: &str = "$2b$04$EGdrhbKUv8Oc9vGiXX0HQOxSg445d458Muh7DAHskb6QbtCvdxcie";
    const BCRYPT_2B05: &str = "$2b$05$HlFShUxTu4ZHHfOLJwfmCeDj/kuKFKboanXtDJXxCC7aIPTUgxNDe";

    /// `{noop}`：原文相等即通过（NoOpPasswordEncoder），大小写与空白均敏感。
    #[test]
    fn noop_secret_requires_exact_match() {
        assert!(verify_client_secret("test-secret", "{noop}test-secret"));
        assert!(!verify_client_secret("Test-secret", "{noop}test-secret"));
        assert!(!verify_client_secret("test-secret ", "{noop}test-secret"));
        assert!(!verify_client_secret("wrong", "{noop}test-secret"));
        // 密钥里带 `{` `}` `:` 等字符不被误拆：只认串首的第一个 `{id}`。
        assert!(verify_client_secret("a{b}:c", "{noop}a{b}:c"));
    }

    /// `{bcrypt}`：三种 Spring 接受的版本前缀都能验，错口令判负。
    #[test]
    fn bcrypt_secret_verifies_all_spring_accepted_versions() {
        assert!(verify_client_secret(
            "password",
            &format!("{{bcrypt}}{BCRYPT_PASSWORD}")
        ));
        assert!(verify_client_secret(
            "correctbatteryhorsestapler",
            &format!("{{bcrypt}}{BCRYPT_HORSE}")
        ));
        assert!(verify_client_secret(
            "My S3cre7 P@55w0rd!",
            &format!("{{bcrypt}}{BCRYPT_2B05}")
        ));
        assert!(!verify_client_secret(
            "wrong",
            &format!("{{bcrypt}}{BCRYPT_HORSE}")
        ));
    }

    /// 无前缀 / 未知前缀 / 畸形编码一律判负（fail-closed）：Spring 对无前缀与
    /// 未知 id 是抛异常（500），这里统一为「无效客户端」。
    #[test]
    fn unsupported_or_malformed_encoding_is_rejected() {
        for stored in [
            "",
            "plain-secret",
            "{noop",
            "noop}test-secret",
            "xx{noop}test-secret",
            "{NOOP}test-secret",
            "{sha256}abc",
            "{argon2}abc",
            "{bcrypt}",
            "{bcrypt}not-a-bcrypt-hash",
            "{bcrypt}$2a$04$truncated",
        ] {
            assert!(
                !verify_client_secret("test-secret", stored),
                "{stored:?} 必须被判负"
            );
        }
    }

    /// 委托式编码的 `{id}` 拆分：只认串首，到第一个 `}` 为止。
    #[test]
    fn delegating_encoder_parts_only_accepts_leading_id() {
        assert_eq!(
            delegating_encoder_parts("{noop}s{e}c"),
            Some(("noop", "s{e}c"))
        );
        assert_eq!(delegating_encoder_parts("a{noop}c"), None);
        assert_eq!(delegating_encoder_parts("{"), None);
        assert_eq!(delegating_encoder_parts(""), None);
    }

    #[test]
    fn constant_time_eq_compares_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    /// 未配置 `authorized_grant_types`（NULL / 空 / 空白）= 拒绝一切 grant
    /// （Java `OauthClientDetailsDto` 对 NULL 是 NPE、对空串是空集合，两种
    /// 情况都发不出 token；这里 fail-closed）。
    #[test]
    fn grant_is_denied_when_not_configured() {
        for list in [None, Some(""), Some("   "), Some("\t")] {
            for grant in ["password", "client_credentials", "refresh_token"] {
                assert!(!client_may_use_grant(list, grant), "{list:?} / {grant}");
            }
        }
    }

    /// 已配置：逗号列表逐项比对（大小写敏感、非子串匹配），不在列表里的 grant 拒绝。
    #[test]
    fn grant_must_be_listed_when_configured() {
        let list = Some("client_credentials,password,refresh_token");
        assert!(client_may_use_grant(list, "password"));
        assert!(client_may_use_grant(list, "client_credentials"));
        assert!(client_may_use_grant(list, "refresh_token"));
        assert!(!client_may_use_grant(list, "authorization_code"));
        assert!(!client_may_use_grant(list, "Password"));
        assert!(!client_may_use_grant(list, "pass"));

        let refresh_only = Some("refresh_token");
        assert!(client_may_use_grant(refresh_only, "refresh_token"));
        assert!(!client_may_use_grant(refresh_only, "password"));
        assert!(!client_may_use_grant(refresh_only, "client_credentials"));
    }

    /// 逗号后的空白被剔除（与 Java DTO 的 `split(",")` 不剔除相反，见函数文档）。
    #[test]
    fn grant_list_tolerates_whitespace_around_commas() {
        assert!(client_may_use_grant(
            Some(" password , refresh_token "),
            "refresh_token"
        ));
        assert!(client_may_use_grant(
            Some(" password , refresh_token "),
            "password"
        ));
        assert!(!client_may_use_grant(
            Some(" password , "),
            "client_credentials"
        ));
    }

    /// `authorize_grant` 的错误文案与 Java `UnauthorizedClientException` 一致。
    #[test]
    fn authorize_grant_carries_java_error_text() {
        let client = AuthenticatedClient {
            client_id: "web".into(),
            authorized_grant_types: Some("refresh_token".into()),
            scope: Some("all".into()),
        };
        assert_eq!(
            client.authorize_grant("password"),
            Err("Unauthorized grant type: password".into())
        );
        assert_eq!(client.authorize_grant("refresh_token"), Ok(()));
    }

    /// scope 校验对齐 Java 实测口径（`String.split(" ")` + 客户端登记 scope 的逗号/
    /// 空白分隔），未登记项按出现顺序去重：
    /// - 未带 scope → 无未登记项（取客户端默认）；
    /// - `"all"` / `"all "` → 无（末尾空串被 Java 丢弃）；
    /// - `"all read"` → `read`；`"all,nope"` → 整体 `all,nope`（逗号不是分隔符）；
    /// - `" all"` → 开头空串算一个未登记项。
    #[test]
    fn unknown_scopes_follow_java_split_and_registered_scope() {
        let client = AuthenticatedClient {
            client_id: "client".into(),
            authorized_grant_types: Some("password".into()),
            scope: Some("all".into()),
        };
        assert!(client.unknown_scopes(None).is_empty());
        assert!(client.unknown_scopes(Some("all")).is_empty());
        assert!(client.unknown_scopes(Some("all ")).is_empty());
        assert_eq!(client.unknown_scopes(Some("all read")), vec!["read"]);
        assert_eq!(client.unknown_scopes(Some("all,nope")), vec!["all,nope"]);
        assert_eq!(client.unknown_scopes(Some(" all")), vec![""]);
        assert_eq!(
            client.unknown_scopes(Some("all read read nope")),
            vec!["read", "nope"]
        );

        // 客户端登记多个 scope：逗号 / 空白都算分隔。
        let multi = AuthenticatedClient {
            client_id: "client".into(),
            authorized_grant_types: Some("password".into()),
            scope: Some("all,read".into()),
        };
        assert!(multi.unknown_scopes(Some("all read")).is_empty());
        assert_eq!(multi.unknown_scopes(Some("all write")), vec!["write"]);
    }
}

#[cfg(test)]
mod role_code_tests {
    use strum::IntoEnumIterator as _;

    use super::*;
    use _utils::types::SystemUserRole;

    /// `role_code` 与 Java `RoleEnum` 的 code 逐一对应。逐一枚举而不是抽样：
    /// 任何一个 code 漂移都会让该角色在前端拿到 `undefined` 权限掩码。
    #[test]
    fn role_codes_match_java_role_enum() {
        let cases = [
            (SystemUserRole::Admin, "ADMIN"),
            (SystemUserRole::MapManager, "MAP_MANAGER"),
            (SystemUserRole::MapBeta, "MAP_BETA"),
            (SystemUserRole::MapPunctuate, "MAP_PUNCTUATE"),
            (SystemUserRole::MapUser, "MAP_USER"),
            (SystemUserRole::Visitor, "VISITOR"),
        ];
        // 六个角色全部覆盖，没有漏掉的变体。
        assert_eq!(cases.len(), SystemUserRole::iter().count());
        for (role, expected) in cases {
            assert_eq!(role_code(role), expected, "{role:?}");
        }
    }

    /// `issue_token` 的响应以 `role_code` 填 `userRoles`：MapBeta 用户拿到
    /// `["MAP_BETA"]`（不是历史名 `MAP_NEIGUI`）。登录与刷新两条签发路径都经
    /// `role_code`，这里锁定签发端的最终输出。
    #[tokio::test]
    async fn issued_token_carries_map_beta_role_code() {
        // JWT_SECRET 无默认值（Lazy 密钥在首次签发时读取）；本 crate 的单元测试
        // 里只有本用例签发令牌，不存在并发读写该变量的用例。
        // SAFETY: see above.
        unsafe { std::env::set_var("JWT_SECRET", "functions-unit-test-secret-0123456789abcdef") };
        // Redis 缺省：`issue_token` 跳过会话键写入；`pg_conn` 是未连接的占位连接
        // （`DatabaseConnection::default()`），签发路径不触碰它。
        let db = DatabaseConnectionMap {
            pg_conn: sea_orm::DatabaseConnection::default(),
            redis_conn: None,
            minio_conn: None,
        };
        let user = models::system::sys_user::Model {
            version: 1,
            id: 7,
            create_time: chrono::Utc::now().naive_utc(),
            update_time: None,
            creator_id: None,
            updater_id: None,
            del_flag: false,
            username: "role-code-tester".into(),
            password: String::new(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: SystemUserRole::MapBeta,
            access_policy: None,
            remark: None,
        };

        let issued = issue_token(&db, &user, true).await.expect("issue token");
        assert_eq!(issued.user_roles, vec!["MAP_BETA".to_owned()]);
        assert_eq!(issued.user_id, 7);
        assert_eq!(issued.message.as_deref(), Some(""));
        assert!(!issued.access_token.is_empty());
        assert!(!issued.refresh_token.is_empty());

        let warned = issue_token(&db, &user, false)
            .await
            .expect("issue token warned");
        assert_eq!(
            warned.message.as_deref(),
            Some("账户登录设备或IP存在波动，请注意账号安全")
        );
    }
}
