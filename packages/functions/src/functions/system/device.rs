//! User device business logic — mirrors Java `SysUserDeviceService`.

use anyhow::Result;
use sea_orm::{ActiveValue::Set, ColumnTrait, QueryFilter, QueryOrder, QuerySelect, prelude::*};

use _database::{DatabaseConnectionMap, models::system::sys_user_device as device_model};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{SysUserDeviceVo, wrapper::CommonResponse},
    types::DeviceSort,
};

/// Java `SysUserDeviceSearchVo` 的字符串过滤条件：空白值（null / 全空白）
/// 不参与过滤（`StrUtil.isNotBlank`）。
fn like_filter(text: Option<String>) -> Option<String> {
    text.filter(|value| !value.trim().is_empty())
}

/// List user devices with optional filtering.
///
/// 对齐 Java `searchPage` + `listPage`：
/// - `userId` 必填：缺省 / null →「用户ID不能为空」（HTTP 200 + 文案）；
/// - `deviceId` / `ipv4` 非空白时模糊匹配（`LIKE '%值%'`），`status` 非空时
///   精确匹配。
#[allow(clippy::too_many_arguments)]
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    user_id: Option<i64>,
    device_id: Option<String>,
    ipv4: Option<String>,
    status: Option<i32>,
    sort: Option<Vec<DeviceSort>>,
    size: u64,
    current: u64,
) -> Result<CommonResponse<serde_json::Value>> {
    let Some(user_id) = user_id else {
        return Err(DomainError::Business("用户ID不能为空".into()).into());
    };
    let db = &db.pg_conn;
    let mut query =
        device_model::Entity::find_safety().filter(device_model::Column::UserId.eq(user_id));

    if let Some(did) = like_filter(device_id) {
        query = query.filter(device_model::Column::DeviceId.like(format!("%{did}%")));
    }
    if let Some(ip) = like_filter(ipv4) {
        query = query.filter(device_model::Column::Ipv4.like(format!("%{ip}%")));
    }
    if let Some(s) = status {
        query = query.filter(device_model::Column::Status.eq(s));
    }

    // 排序：显式枚举映射，变体重命名会变成编译错误而非静默忽略排序键。
    if let Some(sorts) = sort {
        for s in sorts {
            let (column, desc) = match s {
                DeviceSort::DeviceId => (device_model::Column::DeviceId, false),
                DeviceSort::DeviceIdReverse => (device_model::Column::DeviceId, true),
                DeviceSort::Id => (device_model::Column::Id, false),
                DeviceSort::IdReverse => (device_model::Column::Id, true),
                DeviceSort::Ipv4 => (device_model::Column::Ipv4, false),
                DeviceSort::Ipv4Reverse => (device_model::Column::Ipv4, true),
                DeviceSort::LastLoginTime => (device_model::Column::LastLoginTime, false),
                DeviceSort::LastLoginTimeReverse => (device_model::Column::LastLoginTime, true),
                DeviceSort::Status => (device_model::Column::Status, false),
                DeviceSort::StatusReverse => (device_model::Column::Status, true),
                DeviceSort::UpdateTime => (device_model::Column::UpdateTime, false),
                DeviceSort::UpdateTimeReverse => (device_model::Column::UpdateTime, true),
            };
            query = if desc {
                query.order_by(column, sea_orm::Order::Desc)
            } else {
                query.order_by(column, sea_orm::Order::Asc)
            };
        }
    }

    let total = query.clone().count(db).await?;
    let offset = current.saturating_sub(1).saturating_mul(size);
    let items = query.limit(size).offset(offset).all(db).await?;
    let record: Vec<SysUserDeviceVo> = items
        .into_iter()
        .map(|d| SysUserDeviceVo {
            id: d.id,
            create_time: d.create_time.and_utc().timestamp_millis() as f64,
            update_time: d.update_time.map(|t| t.and_utc().timestamp_millis() as f64),
            user_id: d.user_id,
            device_id: d.device_id,
            ipv4: d.ipv4,
            status: d.status,
            last_login_time: d
                .last_login_time
                .map(|t| t.and_utc().timestamp_millis() as f64),
        })
        .collect();

    Ok(CommonResponse::new(Ok(serde_json::json!({
        "total": total,
        "size": size as i64,
        "record": record,
    }))))
}

/// Update device status (e.g. block/unblock a device).
///
/// 对齐 Java `updateDevice`：`id` 缺省或设备不存在 → `data:false`（不报错）；
/// `status` 缺省 / null 时只刷新更新人 / 更新时间（Java 的条件 `set` 会跳过
/// 该列）。
pub async fn do_update(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    id: Option<i64>,
    status: Option<i32>,
) -> Result<CommonResponse<bool>> {
    let Some(id) = id else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let pg = &db.pg_conn;
    let Some(d) = device_model::Entity::find_safety_by_id(id).one(pg).await? else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let user_id = d.user_id;
    let old_status = d.status;
    let mut am: device_model::ActiveModel = d.into();
    if let Some(status) = status {
        am.status = Set(status);
    }
    // 审计字段：修改时设置 update 组（update_time 由 before_save 钩子刷新）
    am.updater_id = Set(Some(_auth.info.id));
    device_model::Entity::update_safety(am)?.exec(pg).await?;

    // 封禁/解封状态变化后吊销该用户**全部** Redis 会话（粗粒度：踢全端，不
    // 区分设备——会话 key 是 `jwt:access/refresh:{uid}:{jti}`，没有设备→jti
    // 映射，无法按设备精确吊销）。封禁场景是安全必须：已签发的 access（15
    // 天）/refresh（30 天）若不吊销，`block_disallow_*` 只挡新登录、旧 token
    // 在 Redis 会话缓存有效期内照常可用；解封场景同样强制重新登录。封禁是
    // 低频管理动作，踢全端可接受。Redis 不可用时忽略错误（降级，与
    // revoke_user_sessions 语义一致）。
    if let Some(status) = status
        && old_status != status
        && let Some(uid) = user_id
    {
        let _ = crate::functions::system::user::revoke_user_sessions(db, uid).await;
    }

    Ok(CommonResponse::new(Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `StrUtil.isNotBlank`：null 与全空白都不参与模糊过滤。
    #[test]
    fn like_filter_drops_null_and_blank_values() {
        assert_eq!(like_filter(None), None);
        assert_eq!(like_filter(Some("   ".into())), None);
        assert_eq!(like_filter(Some("".into())), None);
        assert_eq!(
            like_filter(Some(" 1.2.3.4 ".into())),
            Some(" 1.2.3.4 ".into())
        );
    }
}
