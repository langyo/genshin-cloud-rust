use serde::{Deserialize, Serialize};

use crate::{
    models::wrapper::Pagination,
    types::{HistoryEditType, HistoryOperationType},
};

/// 历史记录排序枚举
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HistorySort {
    #[serde(rename = "updateTime+")]
    UpdateTimeAsc,
    #[serde(rename = "updateTime-")]
    UpdateTimeDesc,
}

/// Java `java.sql.Timestamp` 的查询参数口径（`HistorySearchVo.createTimeStart` /
/// `createTimeEnd` 的字段类型是 `Timestamp`，Jackson 数字按**毫秒**解析、字符串
/// 按 ISO-8601 / 常见格式解析）。毫秒数以 `f64` 保留小数毫秒；超出可表示范围
/// 的值不在反序列化期报错（Java 侧是 SQL 执行期的 datetime 溢出 → 500），交给
/// 业务层换算时统一收敛为内部错误。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryTimestampMs(pub f64);

impl<'de> Deserialize<'de> for HistoryTimestampMs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::Number(n) => n
                .as_f64()
                .map(Self)
                .ok_or_else(|| serde::de::Error::custom("timestamp must be a finite number")),
            serde_json::Value::String(s) => {
                // 纯数字字符串：Jackson `StdDateFormat` 同样按毫秒解析
                if let Ok(ms) = s.trim().parse::<f64>() {
                    return Ok(Self(ms));
                }
                // ISO-8601 / 常见日期时间格式（Jackson StdDateFormat 的子集）
                chrono::DateTime::parse_from_rfc3339(&s)
                    .map(|dt| Self(dt.timestamp_millis() as f64))
                    .or_else(|_| {
                        chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f")
                            .map(|dt| Self(dt.and_utc().timestamp_millis() as f64))
                    })
                    .or_else(|_| {
                        chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S%.f")
                            .map(|dt| Self(dt.and_utc().timestamp_millis() as f64))
                    })
                    .map_err(|_| serde::de::Error::custom(format!("unparseable timestamp: {s}")))
            },
            _ => Err(serde::de::Error::custom(
                "timestamp must be a number (ms) or an ISO-8601 string",
            )),
        }
    }
}

/// 历史记录分页查询请求
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListRequest {
    /// 创建时间结束时间（毫秒数字或 ISO-8601 字符串）
    pub create_time_end: Option<HistoryTimestampMs>,
    /// 创建时间开始时间（毫秒数字或 ISO-8601 字符串）
    pub create_time_start: Option<HistoryTimestampMs>,
    /// 创建人 ID
    pub creator_id: Option<i64>,
    /// 编辑类型
    pub edit_type: Option<HistoryEditType>,
    /// 类型下的 ID (配合记录类型使用)
    pub id: Option<Vec<i64>>,
    /// 排序
    pub sort: Option<Vec<HistorySort>>,
    /// 记录类型
    #[serde(rename = "type")]
    pub request_type: Option<HistoryOperationType>,
    /// 分页参数
    #[serde(flatten)]
    pub page: Pagination,
}

/// 单条历史记录 VO（Java `HistoryVo` 的字段集：审计四字段 + `version`、
/// `content`/`md5`、`tid`/`type`/`ipv4`/`editType`）。
///
/// Java VO 没有 `delFlag`（实体上该字段带 `@JsonIgnore`，列表查询本身也只取
/// 未删除的行），这里不再下发。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItemVO {
    pub version: i64,
    pub id: i64,
    pub create_time: f64,
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,

    /// MD5
    pub md5: Option<String>,
    /// IPv4
    pub ipv4: Option<String>,

    #[serde(rename = "tid")]
    pub t_id: i64,
    #[serde(rename = "type")]
    pub history_type: Option<HistoryOperationType>,
    pub edit_type: HistoryEditType,
    pub content: String,
}

/// 历史记录列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListResponse {
    pub total: usize,
    /// 每页大小（Java `PageListVo.size` 契约，默认 10）
    pub size: usize,
    #[serde(rename = "record")]
    pub items: Vec<HistoryItemVO>,
}
