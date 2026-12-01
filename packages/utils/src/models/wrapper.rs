use anyhow::Result;
use chrono::{NaiveDateTime, SubsecRound};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// 成功响应的固定文案（Java `Codes.SUCCESS` 的 `msg`）。
///
/// Java `RUtils.create(data)` 走 `new R(Codes.SUCCESS, null, null, data)`，
/// `message` 取 `code.getMsg()` —— 每个成功响应都带 `message: "成功"`。
/// 错误响应保留各自的文案（Java `R` 的两个构造器都以入参/异常消息优先）。
pub const SUCCESS_MESSAGE: &str = "成功";

/// users 字段的序列化默认值：空对象（前端 `Record<string, SysUserSmallVo>`）
fn default_users() -> serde_json::Value {
    serde_json::json!({})
}

/// 将 `CommonResponse.time` 截断到微秒精度后再走 chrono 的默认 ISO 序列化
/// （`%.f` 分组：亚秒为 0 时无小数位、整毫秒 3 位、其余微秒 6 位，截断不补零），
/// 对齐 Java `LocalDateTime`（`DateTimeFormatter.ISO_LOCAL_DATE_TIME`）的线上输出。
/// 反序列化仍沿用 chrono 默认实现，接受客户端传入的任意亚秒位数。
fn serialize_time_micros<S>(
    time: &NaiveDateTime,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    time.trunc_subsecs(6).serialize(serializer)
}

/// 收集 `CommonResponse.users` 的用户 id —— Java
/// `UserAppenderService.getUserMap` 的口径：逐行取**创建者**与**最后编辑者**，
/// 跳过 null 后去重（Java 控制器对同一批记录各调一次 `appendUser`）。
///
/// `rows` 是即将下发的那一批记录（分页接口取当前页，不是过滤后的全集）。
pub fn audit_user_ids<T>(
    rows: &[T],
    creator_id: impl Fn(&T) -> Option<i64>,
    updater_id: impl Fn(&T) -> Option<i64>,
) -> HashSet<i64> {
    let mut ids = HashSet::with_capacity(rows.len() * 2);
    for row in rows {
        if let Some(id) = creator_id(row) {
            ids.insert(id);
        }
        if let Some(id) = updater_id(row) {
            ids.insert(id);
        }
    }
    ids
}

/// 统一响应信封（Java `R<T>`）：
/// `{error, errorStatus, errorData, message, data, users, time}`。
///
/// - 成功：`message` 恒为 [`SUCCESS_MESSAGE`]，`errorStatus` 为 200；
/// - 失败：`message` 为错误文案，`errorStatus` 由调用方按场景指定
///   （Java `RestException`：业务异常 500、参数校验 501）；
/// - `users`：`{用户 id: SysUserSmallVo}`，仅部分端点填充（见各域业务函数），
///   其余端点为空对象；
/// - `time`：本地时间，至多保留微秒精度（截断纳秒、不补零），线上按 0 / 3 / 6
///   位小数分组输出，与 Java `LocalDateTime` 一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommonResponse<T> {
    pub error: bool,
    pub error_status: u16,
    pub error_data: Option<serde_json::Value>,
    pub message: String,
    pub data: Option<T>,
    /// 用户信息 map：`{id: {username, nickname, qq, phone, logo, remark}}`
    ///（Java `SysUserSmallVo`，前端按 key 取昵称）
    #[serde(default = "default_users")]
    pub users: serde_json::Value,
    #[serde(serialize_with = "serialize_time_micros")]
    pub time: NaiveDateTime,
}

impl<T> CommonResponse<T> {
    pub fn new(result: Result<T>) -> Self {
        match result {
            Ok(data) => Self {
                error: false,
                data: Some(data),
                // message / users / time 取 Default：成功文案 + 空用户表
                ..Default::default()
            },
            Err(err) => Self {
                error: true,
                // 错误信封保留自己的文案，覆盖 Default 的成功文案
                message: err.to_string(),
                ..Default::default()
            },
        }
    }

    pub fn with_users(mut self, users: serde_json::Value) -> Self {
        self.users = users;
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.error_status = status;
        self
    }

    pub fn with_error_data(mut self, error_data: serde_json::Value) -> Self {
        self.error_data = Some(error_data);
        self
    }

    pub fn with_message(mut self, message: String) -> Self {
        self.message = message;
        self
    }
}

impl<T> Default for CommonResponse<T> {
    fn default() -> Self {
        Self {
            error: false,
            error_status: 200,
            error_data: None,
            message: SUCCESS_MESSAGE.to_string(),
            data: None,
            users: serde_json::json!({}),
            // 截断至微秒精度（保留本地时钟）：对齐 Java `LocalDateTime` 的
            // 0 / 3 / 6 位小数分组，不再输出 9 位纳秒。
            time: chrono::Local::now().naive_local().trunc_subsecs(6),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pagination {
    pub current: Option<u32>,
    pub size: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `RUtils.create(data)`：成功信封固定携带 `message: "成功"`。
    #[test]
    fn new_ok_carries_the_java_success_message() {
        let resp = CommonResponse::new(Ok(vec![1, 2]));
        assert!(!resp.error);
        assert_eq!(resp.error_status, 200);
        assert_eq!(resp.error_data, None);
        assert_eq!(resp.message, "成功");
        assert_eq!(SUCCESS_MESSAGE, "成功");
        assert_eq!(resp.data, Some(vec![1, 2]));
        assert_eq!(resp.users, serde_json::json!({}));
    }

    /// `Default` 即成功信封（`new(Ok)` 以它补齐其余字段）。
    #[test]
    fn default_is_a_success_envelope() {
        let resp: CommonResponse<()> = CommonResponse::default();
        assert!(!resp.error);
        assert_eq!(resp.error_status, 200);
        assert_eq!(resp.message, "成功");
        assert_eq!(resp.data, None);
        assert_eq!(resp.users, serde_json::json!({}));
    }

    /// 错误信封保留自己的文案，不会被成功文案覆盖。
    #[test]
    fn new_err_keeps_its_own_message() {
        let resp = CommonResponse::<()>::new(Err(anyhow::anyhow!("地区不存在")));
        assert!(resp.error);
        assert_eq!(resp.message, "地区不存在");
        assert_eq!(resp.data, None);
        assert_eq!(resp.users, serde_json::json!({}));
    }

    /// 构建器：`with_message` 显式覆盖文案，`with_status` / `with_error_data`
    /// 补齐 Java `RUtils.create(codes, message, errData, data)` 的三个槽位。
    #[test]
    fn builders_override_their_own_slots_only() {
        let resp = CommonResponse::<()>::default()
            .with_status(501)
            .with_error_data(serde_json::json!(["参数不能为空"]))
            .with_message("参数校验异常".into());
        assert_eq!(resp.error_status, 501);
        assert_eq!(resp.error_data, Some(serde_json::json!(["参数不能为空"])));
        assert_eq!(resp.message, "参数校验异常");
        assert!(!resp.error, "builders do not flip the error flag");
    }

    /// 线上形态 = Java `R` 的七个字段（camelCase），字段序与 Java `R` 的声明序
    /// 一致；`serde_json::Value` 的 Map 不保证插入序，键集按字典序断言。
    #[test]
    fn serializes_with_the_java_r_field_set() {
        let resp = CommonResponse::new(Ok(serde_json::json!({"id": 7})))
            .with_users(serde_json::json!({"7": {"nickname": "空荧"}}));
        let text = serde_json::to_string(&resp).expect("serialize envelope");
        assert!(
            text.starts_with(
                r#"{"error":false,"errorStatus":200,"errorData":null,"message":"成功","data":{"id":7},"users":{"7":{"nickname":"空荧"}},"time":""#
            ),
            "wire field order follows the Java R declaration: {text}"
        );
        let wire = serde_json::to_value(&resp).expect("serialize envelope");
        let mut keys: Vec<&str> = wire
            .as_object()
            .expect("envelope is a JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "data",
                "error",
                "errorData",
                "errorStatus",
                "message",
                "time",
                "users",
            ]
        );
        assert_eq!(wire["message"], "成功");
        assert_eq!(wire["errorStatus"], 200);
        assert_eq!(wire["errorData"], serde_json::Value::Null);
        assert_eq!(wire["data"], serde_json::json!({"id": 7}));
        assert_eq!(wire["users"]["7"]["nickname"], "空荧");
        let time = wire["time"]
            .as_str()
            .expect("time is an ISO local date-time");
        let frac_len = time
            .split_once('.')
            .map(|(_, frac)| frac.len())
            .unwrap_or(0);
        assert!(
            matches!(frac_len, 0 | 3 | 6),
            "time must use Java microsecond grouping (0/3/6 fractional digits), got {time}"
        );
    }

    /// `time` 精度与分组：默认构造成员本身已截断到微秒（无纳秒残余）；序列化对
    /// 任意纳秒值截断不进位、不补零（整秒 0 位、整毫秒 3 位、其余微秒 6 位）；
    /// 反序列化仍接受客户端可能发来的任意精度。
    #[test]
    fn time_truncates_to_microseconds_and_deserializes_any_precision() {
        use chrono::{NaiveDate, Timelike};

        let fresh: CommonResponse<()> = CommonResponse::default();
        assert_eq!(
            fresh.time.nanosecond() % 1_000,
            0,
            "default time must carry at most microsecond precision: {}",
            fresh.time
        );

        let base_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let cases = [
            // 纳秒截断（不进位）-> 6 位小数
            (705_961_468, "2026-12-01T11:07:37.705961"),
            (705_961_999, "2026-12-01T11:07:37.705961"),
            // 整微秒末位为 0（非整毫秒）-> 6 位小数
            (668_490_000, "2026-12-01T11:07:37.668490"),
            // 恰好在毫秒边界 / 截断后落在毫秒边界 -> 3 位小数
            (668_000_000, "2026-12-01T11:07:37.668"),
            (668_000_999, "2026-12-01T11:07:37.668"),
            // 亚秒为 0 / 截断后为 0 -> 无小数位
            (0, "2026-12-01T11:07:37"),
            (999, "2026-12-01T11:07:37"),
        ];
        for (nanos, expected) in cases {
            let resp = CommonResponse::<()> {
                time: base_date.and_hms_nano_opt(11, 7, 37, nanos).unwrap(),
                ..Default::default()
            };
            let wire = serde_json::to_value(&resp).expect("serialize envelope");
            assert_eq!(wire["time"], expected, "nanos = {nanos}");
        }

        // 反序列化兼容 0 / 3 / 6 / 9 位小数输入。
        for raw_time in [
            "2026-12-01T11:07:37",
            "2026-12-01T11:07:37.668",
            "2026-12-01T11:07:37.668499",
            "2026-12-01T11:07:37.705961468",
        ] {
            let payload = format!(
                r#"{{"error":false,"errorStatus":200,"errorData":null,"message":"成功","data":null,"users":{{}},"time":"{raw_time}"}}"#
            );
            let parsed: CommonResponse<()> = serde_json::from_str(&payload)
                .unwrap_or_else(|e| panic!("failed to deserialize time {raw_time}: {e}"));
            assert_eq!(parsed.time.date(), base_date);
        }
    }

    /// 反序列化：请求方不带 `users`（旧客户端/旧缓存）时回落为空对象。
    #[test]
    fn missing_users_deserialize_to_an_empty_object() {
        let resp: CommonResponse<()> = serde_json::from_str(
            r#"{"error":true,"errorStatus":500,"errorData":null,"message":"地区不存在","data":null,"time":"2026-11-13T09:14:37"}"#,
        )
        .expect("deserialize envelope");
        assert!(resp.error);
        assert_eq!(resp.error_status, 500);
        assert_eq!(resp.message, "地区不存在");
        assert_eq!(resp.users, serde_json::json!({}));
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Row {
        creator_id: Option<i64>,
        updater_id: Option<i64>,
    }

    fn row(creator_id: Option<i64>, updater_id: Option<i64>) -> Row {
        Row {
            creator_id,
            updater_id,
        }
    }

    /// `users` 的 id 口径：创建者 ∪ 最后编辑者，null 跳过、重复去重。
    #[test]
    fn audit_user_ids_unions_creators_and_updaters() {
        let rows = [
            row(Some(1), Some(116)),
            row(Some(16), None),
            row(None, Some(201)),
            row(Some(1), Some(16)),
            row(None, None),
        ];
        let ids = audit_user_ids(&rows, |r| r.creator_id, |r| r.updater_id);
        assert_eq!(ids, HashSet::from([1, 16, 116, 201]));
    }

    /// 没有 id 可收集时不发用户查询（返回空集）。
    #[test]
    fn audit_user_ids_of_nothing_is_empty() {
        let rows = [row(None, None)];
        assert!(audit_user_ids(&rows, |r| r.creator_id, |r| r.updater_id).is_empty());
        let none: [Row; 0] = [];
        assert!(audit_user_ids(&none, |r| r.creator_id, |r| r.updater_id).is_empty());
    }
}
