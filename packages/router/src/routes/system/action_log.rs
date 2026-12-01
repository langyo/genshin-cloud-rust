use anyhow::Result;
use serde::{Deserialize, Serialize};

use axum::{
    extract::{Json, State},
    response::IntoResponse,
};

use crate::middlewares::ExtractAdmin;
use _utils::models::{Pagination, marker::jackson};

/// 格式：字段+ 字段-
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ActionLogSort {
    #[serde(rename = "action+")]
    Action,
    #[serde(rename = "action-")]
    ActionReverse,
    #[serde(rename = "createTime+")]
    CreateTime,
    #[serde(rename = "createTime-")]
    CreateTimeReverse,
    #[serde(rename = "deviceId+")]
    DeviceId,
    #[serde(rename = "deviceId-")]
    DeviceIdReverse,
    #[serde(rename = "id+")]
    Id,
    #[serde(rename = "id-")]
    IdReverse,
    #[serde(rename = "ipv4+")]
    Ipv4,
    #[serde(rename = "ipv4-")]
    Ipv4Reverse,
    #[serde(rename = "isError+")]
    IsError,
    #[serde(rename = "isError-")]
    IsErrorReverse,
    #[serde(rename = "updateTime+")]
    UpdateTime,
    #[serde(rename = "updateTime-")]
    UpdateTimeReverse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionLogParams {
    /// 操作名（Java `SysActionLogSearchVo.action` 为自由 String，非枚举；
    /// Jackson 2.12 把数字/布尔标量强转为字符串，数组/对象拒绝为 400）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub action: Option<String>,
    #[serde(flatten)]
    pub pagination: Option<Pagination>,
    /// 设备ID
    pub device_id: Option<String>,
    /// IPv4
    pub ipv4: Option<String>,
    /// 是否是错误日志
    pub is_error: Option<bool>,
    /// 排序
    pub sort: Option<Vec<ActionLogSort>>,
    /// 用户ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub user_id: Option<i64>,
}

/// 获取操作日志
/// POST /action_log/list
#[tracing::instrument(skip(db, auth))]
pub async fn list(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(query): Json<ActionLogParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let size_raw = query.pagination.as_ref().and_then(|p| p.size).unwrap_or(10);
    let size: u64 = (if size_raw > 200 { 200 } else { size_raw }) as u64;
    let current = query
        .pagination
        .as_ref()
        .and_then(|p| p.current)
        .unwrap_or(1);

    // 排序参数以 wire 字符串（"createTime+" 等）下发，由业务层映射到列
    let sort = query.sort.map(|sorts| {
        sorts
            .iter()
            .map(|s| serde_json::to_value(s).unwrap_or_default())
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect()
    });

    match _functions::functions::system::action_log::do_list(
        db.as_ref(),
        auth,
        query.user_id,
        query.action,
        query.device_id,
        query.ipv4,
        query.is_error,
        sort,
        size,
        current as u64,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `SysActionLogSearchVo.action` 是 `String`（非枚举）：接受任意字符串
    /// （含 `"LOGIN"` / `"5"` / `"UNKNOWN"` / `""`）以及 Jackson 2.12 标量强转
    /// （数字/布尔）；仅数组与对象在反序列化阶段被拒（对应 Spring 400）。
    #[test]
    fn action_log_params_accepts_string_and_scalar_action_and_rejects_containers() {
        let p: ActionLogParams =
            serde_json::from_value(serde_json::json!({"action": "LOGIN"})).unwrap();
        assert_eq!(p.action.as_deref(), Some("LOGIN"));

        let p: ActionLogParams =
            serde_json::from_value(serde_json::json!({"action": "5"})).unwrap();
        assert_eq!(p.action.as_deref(), Some("5"));

        let p: ActionLogParams = serde_json::from_value(serde_json::json!({"action": 5})).unwrap();
        assert_eq!(p.action.as_deref(), Some("5"));

        let p: ActionLogParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(p.action, None);

        let p: ActionLogParams =
            serde_json::from_value(serde_json::json!({"action": null})).unwrap();
        assert_eq!(p.action, None);

        for bad in [
            serde_json::json!({"action": {}}),
            serde_json::json!({"action": []}),
        ] {
            assert!(
                serde_json::from_value::<ActionLogParams>(bad.clone()).is_err(),
                "container action must be rejected as 400: {bad}"
            );
        }
    }
}
