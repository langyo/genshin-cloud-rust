use serde::{Deserialize, Serialize};

use crate::types::{AccessPolicyList, SystemUserRole};

/// 角色列表 VO（Java `SysRoleVo`；前端按 `roleId`（数字）查表构建权限掩码，
/// 序列化为字符串会断掉整条数据初始化链）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysRoleVo {
    pub id: i64,
    pub name: String,
    pub code: String,
    /// 角色层级。Java `SysRoleController` 以 `CglibUtil.copy(RoleEnum → SysRoleVo)`
    /// 组装 VO，cglib BeanCopier 不拷贝 `int → Integer` 的属性，所以线上这个
    /// 字段**恒为 `null`**（键存在）；列表本身已按层级排好。前端排序把缺省
    /// 值当 0 处理，`null` 不改变顺序。
    pub sort: Option<i64>,
}

/// 用户精简 VO（Java `SysUserSmallVo`）：响应信封 `users` 的值形态，以用户
/// id 为 key（前端 `Record<string, SysUserSmallVo>`）。
///
/// 六个字符串字段**恒在**（Java Jackson 默认输出 null），**没有 id 字段**
/// —— key 即用户 id。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SysUserSmallVo {
    /// 用户名
    pub username: Option<String>,
    /// 昵称
    pub nickname: Option<String>,
    /// QQ
    pub qq: Option<String>,
    /// 手机号
    pub phone: Option<String>,
    /// 头像链接
    pub logo: Option<String>,
    /// 备注
    pub remark: Option<String>,
}

/// 用户列表记录（`POST /system/user/info/userList` 的 `record[]`，Java
/// `SysUserVo` 的完整字段集）。
///
/// [`SysUserVO`] 同时是 JWT / Redis 会话缓存的载荷，不能为了列表给它加
/// 字段；列表 VO 以 flatten 承载它，再补 Java 有、缓存载荷不需要的审计
/// 三字段（前端用户表的「修改时间」列读 `updateTime`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysUserListVo {
    #[serde(flatten)]
    pub user: SysUserVO,
    /// 乐观锁
    pub version: i64,
    /// 更新人
    pub updater_id: Option<i64>,
    /// 更新时间（毫秒时间戳，Java `Timestamp` 的 `NUMBER_INT` 形态）
    pub update_time: Option<f64>,
}

/// `roleId` 按 Java 契约序列化为**数字**（前端 `roleMap.get(roleId)` 用数字 id 匹配）。
fn serialize_role_id<S>(role: &SystemUserRole, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_i32(*role as i32)
}

/// 反序列化同时接受数字（新契约）与枚举名（旧 Redis payload / 旧客户端）。
fn deserialize_role_id<'de, D>(deserializer: D) -> Result<SystemUserRole, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    match v {
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(0) => Ok(SystemUserRole::Admin),
            Some(1) => Ok(SystemUserRole::MapManager),
            Some(2) => Ok(SystemUserRole::MapBeta),
            Some(3) => Ok(SystemUserRole::MapPunctuate),
            Some(4) => Ok(SystemUserRole::MapUser),
            Some(5) => Ok(SystemUserRole::Visitor),
            _ => Err(serde::de::Error::custom(format!("unknown role id {n}"))),
        },
        serde_json::Value::String(s) => SystemUserRole::deserialize(serde_json::Value::String(s))
            .map_err(serde::de::Error::custom),
        _ => Err(serde::de::Error::custom(
            "roleId must be an integer or enum name",
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysUserVO {
    /// ID
    pub id: i64,
    /// 用户名
    pub username: String,
    /// 昵称
    pub nickname: Option<String>,
    /// QQ
    pub qq: Option<String>,
    /// 手机号
    pub phone: Option<String>,
    /// 头像链接
    pub logo: Option<String>,

    /// 角色（序列化为数字 id，Java 契约；反序列化兼容数字与枚举名）
    #[serde(
        serialize_with = "serialize_role_id",
        deserialize_with = "deserialize_role_id"
    )]
    pub role_id: SystemUserRole,
    /// 权限策略
    pub access_policy: AccessPolicyList,
    /// 备注
    pub remark: Option<String>,
}

/// 存档 VO（对齐前端 `SysArchiveVo` 契约；`time` 为毫秒时间戳，Java `Timestamp` NUMBER_INT）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysArchiveVo {
    /// 存档时间
    pub time: f64,
    /// 存档（存档 JSON 文本）
    pub archive: String,
    /// 存档历史下标
    pub history_index: i64,
}

/// 存档槽位 VO（对齐前端 `SysArchiveSlotVo` 契约；时间字段为毫秒时间戳）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysArchiveSlotVo {
    /// 版本号
    pub version: i64,
    /// 存档 ID
    pub id: i64,
    /// 存档名称
    pub name: Option<String>,
    /// 槽位顺序
    pub slot_index: i32,
    /// 创建时间
    pub create_time: f64,
    /// 更新时间
    pub update_time: Option<f64>,
    /// 存档列表
    pub archive: Vec<SysArchiveVo>,
}

/// 存档槽位 VO（列表接口返回结构，`archive` 为存档 JSON 文本）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveSlotVo {
    /// 槽位顺序
    pub slot_index: i32,
    /// 存档时间（毫秒时间戳）
    pub time: f64,
    /// 存档（存档 JSON 文本）
    pub archive: String,
}

/// 用户设备 VO（对齐前端 `SysUserDeviceVo`；时间字段为毫秒时间戳）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysUserDeviceVo {
    /// ID
    pub id: i64,
    /// 创建时间
    pub create_time: f64,
    /// 更新时间
    pub update_time: Option<f64>,
    /// 用户 ID
    pub user_id: Option<i64>,
    /// 设备标识
    pub device_id: String,
    /// IPv4
    pub ipv4: Option<String>,
    /// 设备状态
    pub status: i32,
    /// 上次登录时间
    pub last_login_time: Option<f64>,
}

/// 操作日志 VO（对齐前端 `SysActionLogVo`；时间字段为毫秒时间戳）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysActionLogVo {
    /// ID
    pub id: i64,
    /// 创建时间
    pub create_time: f64,
    /// 更新时间
    pub update_time: Option<f64>,
    /// 用户 ID
    pub user_id: Option<i64>,
    /// IPv4
    pub ipv4: Option<String>,
    /// 设备标识
    pub device_id: String,
    /// 动作（如 "LOGIN"）
    pub action: String,
    /// 是否错误
    pub is_error: bool,
    /// 附加信息
    pub extra_data: Option<serde_json::Value>,
}

/// 用户邀请 VO（Java `SysUserInvitationVo` 的字段集；时间字段为毫秒时间戳）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysUserInvitationVo {
    /// 乐观锁
    pub version: i64,
    /// ID
    pub id: i64,
    /// 创建时间
    pub create_time: f64,
    /// 更新人 ID
    pub updater_id: Option<i64>,
    /// 更新时间
    pub update_time: Option<f64>,
    /// 创建人 ID
    pub creator_id: Option<i64>,
    /// 邀请码
    pub code: String,
    /// 用户名
    pub username: String,
    /// 角色 ID（数字）
    pub role_id: Option<i64>,
    /// 备注
    pub remark: Option<String>,
    /// 权限策略
    pub access_policy: Option<serde_json::Value>,
}

/// 用户邀请精简 VO（对齐 Java `SysUserInvitationSmallVo`，
/// `updateInvitation` 的返回体：把最终邀请码回给管理端展示/复制）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SysUserInvitationSmallVo {
    /// 邀请码
    pub code: String,
    /// 用户名
    pub username: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_vo() -> SysUserVO {
        SysUserVO {
            id: 7,
            username: "yuanshen".into(),
            nickname: Some("空荧".into()),
            qq: None,
            phone: None,
            logo: None,
            role_id: SystemUserRole::MapUser,
            access_policy: Default::default(),
            remark: None,
        }
    }

    /// 对象的键集（字典序）。`serde_json::Value` 的 Map 不保证插入序，所以只
    /// 断言键集而不断言顺序；线上字节序由结构体字段序决定。
    fn sorted_keys(wire: &serde_json::Value) -> Vec<&str> {
        let mut keys: Vec<&str> = wire
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    /// Java `SysUserSmallVo`：恰好六个字符串字段，null 原样输出，没有 id。
    #[test]
    fn small_vo_wire_is_the_java_six_field_shape() {
        let wire = serde_json::to_value(SysUserSmallVo {
            username: Some("yuanshen".into()),
            nickname: Some("空荧".into()),
            ..Default::default()
        })
        .expect("serialize small vo");
        assert_eq!(
            wire,
            serde_json::json!({
                "username": "yuanshen",
                "nickname": "空荧",
                "qq": null,
                "phone": null,
                "logo": null,
                "remark": null,
            })
        );
        assert_eq!(
            sorted_keys(&wire),
            ["logo", "nickname", "phone", "qq", "remark", "username"]
        );
    }

    /// 用户列表记录 = `SysUserVO` 的字段 + 审计三字段（Java `SysUserVo`）。
    #[test]
    fn list_vo_carries_the_java_audit_fields() {
        let wire = serde_json::to_value(SysUserListVo {
            user: user_vo(),
            version: 3,
            updater_id: Some(1),
            update_time: Some(1_699_999_999_999.0),
        })
        .expect("serialize list vo");
        assert_eq!(
            sorted_keys(&wire),
            [
                "accessPolicy",
                "id",
                "logo",
                "nickname",
                "phone",
                "qq",
                "remark",
                "roleId",
                "updateTime",
                "updaterId",
                "username",
                "version",
            ]
        );
        assert_eq!(wire["roleId"], 4);
        assert_eq!(wire["version"], 3);
        assert_eq!(wire["updaterId"], 1);
        assert_eq!(wire["updateTime"], 1_699_999_999_999.0);
    }

    /// 角色列表的 `sort` 恒为 `null`（键在），其余三字段照常。
    #[test]
    fn role_vo_serializes_sort_as_null() {
        let wire = serde_json::to_value(SysRoleVo {
            id: 0,
            name: "系统管理员".into(),
            code: "ADMIN".into(),
            sort: None,
        })
        .expect("serialize role vo");
        assert_eq!(
            wire,
            serde_json::json!({"id": 0, "name": "系统管理员", "code": "ADMIN", "sort": null})
        );
    }
}
