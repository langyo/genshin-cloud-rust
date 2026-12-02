use anyhow::Result;
use chrono::Utc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    prelude::*,
};

use _database::{
    DatabaseConnectionMap,
    models::common::notice::{self as notice_model, ChannelWrapper},
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        notice::{
            NoticeAddRequest, NoticeChannel, NoticeListRequest, NoticeListResponse, NoticeSort,
            NoticeUpdateRequest, NoticeVO,
        },
        wrapper::CommonResponse,
    },
    text::escape_like,
};

/// 解析有效期字段：接受毫秒数字或 ISO/普通时间字符串，解析失败回退 `now`。
/// `None` 或 JSON `null` 表示前端传空（保持原值/NULL），不回退 `now`。
fn parse_valid_time(
    value: Option<&serde_json::Value>,
    now: chrono::NaiveDateTime,
) -> Option<chrono::NaiveDateTime> {
    match value {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(if let Some(ms) = v.as_f64() {
            chrono::DateTime::from_timestamp_millis(ms as i64)
                .map(|dt| dt.naive_utc())
                .unwrap_or(now)
        } else if let Some(s) = v.as_str() {
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|dt| dt.naive_utc())
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f"))
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
                .unwrap_or(now)
        } else {
            now
        }),
    }
}

pub async fn do_update_notice(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: NoticeUpdateRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let db = &db.pg_conn;

    let n = notice_model::Entity::find_safety_by_id(payload.id)
        .one(db)
        .await?;
    let n = n.ok_or_else(|| DomainError::Business("Notice not found".into()))?;
    let mut am: notice_model::ActiveModel = n.into();

    let now = Utc::now().naive_utc();
    // NoticeUpdateRequest 包含具体字段：全量写回（含频道/排序/有效期）
    am.title = Set(payload.title);
    am.content = Set(Some(payload.content));
    am.channel = Set(ChannelWrapper(
        payload
            .channel
            .iter()
            .map(|c| {
                serde_json::to_string(c)
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_string()
            })
            .collect(),
    ));
    am.sort_index = Set(payload.sort_index.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
    am.valid_time_start = Set(parse_valid_time(payload.valid_time_start.as_ref(), now));
    am.valid_time_end = Set(parse_valid_time(payload.valid_time_end.as_ref(), now));

    notice_model::Entity::update_safety_strict(am, db).await?;
    super::super::ws::ws_broadcast("NoticeUpdated", serde_json::json!(payload.id));
    Ok(CommonResponse::new(Ok(true)))
}

/// Java `NoticeService.listNotice` 的排序键（`PgsqlUtils.SortConfig` 的条目）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeSortKey {
    Id,
    Title,
    SortIndex,
    ValidTimeStart,
    ValidTimeEnd,
    IsValid,
    ValidType,
    UpdateTime,
}

impl NoticeSortKey {
    /// 排序键 + 是否倒序（请求形态为 `字段+` / `字段-`）。
    fn of(sort: &NoticeSort) -> (Self, bool) {
        use NoticeSort::*;
        match sort {
            IdAsc => (Self::Id, false),
            IdDesc => (Self::Id, true),
            IsValidAsc => (Self::IsValid, false),
            IsValidDesc => (Self::IsValid, true),
            SortIndexAsc => (Self::SortIndex, false),
            SortIndexDesc => (Self::SortIndex, true),
            TitleAsc => (Self::Title, false),
            TitleDesc => (Self::Title, true),
            UpdateTimeAsc => (Self::UpdateTime, false),
            UpdateTimeDesc => (Self::UpdateTime, true),
            ValidTimeEndAsc => (Self::ValidTimeEnd, false),
            ValidTimeEndDesc => (Self::ValidTimeEnd, true),
            ValidTimeStartAsc => (Self::ValidTimeStart, false),
            ValidTimeStartDesc => (Self::ValidTimeStart, true),
            ValidTypeAsc => (Self::ValidType, false),
            ValidTypeDesc => (Self::ValidType, true),
        }
    }
}

/// 毫秒时间戳（Java `Timestamp.getTime()`）；表内时间按 UTC 存。
fn notice_millis(dt: Option<chrono::NaiveDateTime>) -> Option<i64> {
    dt.map(|value| value.and_utc().timestamp_millis())
}

/// 公告当前是否落在有效期内（Java `isValid` 键与 `postGetList` 的同一判定）：
/// 起止任一为空表示该侧无界。
fn is_notice_valid(n: &notice_model::Model, now_ms: i64) -> bool {
    let start_ok = notice_millis(n.valid_time_start).is_none_or(|start| start <= now_ms);
    let end_ok = notice_millis(n.valid_time_end).is_none_or(|end| now_ms <= end);
    start_ok && end_ok
}

/// 公告当前是否仍在生效（Java `validType` 键）：只看截止时间。
fn is_notice_effective(n: &notice_model::Model, now_ms: i64) -> bool {
    notice_millis(n.valid_time_end).is_none_or(|end| now_ms <= end)
}

/// Java `String.CASE_INSENSITIVE_ORDER`：逐字符忽略大小写比较，再比长度。
fn case_insensitive_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
    for (ca, cb) in a.chars().map(fold).zip(b.chars().map(fold)) {
        if ca != cb {
            return ca.cmp(&cb);
        }
    }
    a.chars().count().cmp(&b.chars().count())
}

/// Java `NoticeService.listNotice` 的单键比较器（升序）。空值哨兵与 Java 一致：
/// 起始/更新时间缺省视为最早，截止时间缺省视为最晚。
fn compare_notice(
    a: &notice_model::Model,
    b: &notice_model::Model,
    key: NoticeSortKey,
    now_ms: i64,
) -> std::cmp::Ordering {
    match key {
        NoticeSortKey::Id => a.id.cmp(&b.id),
        NoticeSortKey::Title => case_insensitive_cmp(&a.title, &b.title),
        NoticeSortKey::SortIndex => a.sort_index.cmp(&b.sort_index),
        NoticeSortKey::ValidTimeStart => Ord::cmp(
            &notice_millis(a.valid_time_start).unwrap_or(i64::MIN),
            &notice_millis(b.valid_time_start).unwrap_or(i64::MIN),
        ),
        NoticeSortKey::ValidTimeEnd => Ord::cmp(
            &notice_millis(a.valid_time_end).unwrap_or(i64::MAX),
            &notice_millis(b.valid_time_end).unwrap_or(i64::MAX),
        ),
        NoticeSortKey::IsValid => is_notice_valid(a, now_ms).cmp(&is_notice_valid(b, now_ms)),
        NoticeSortKey::ValidType => {
            is_notice_effective(a, now_ms).cmp(&is_notice_effective(b, now_ms))
        },
        NoticeSortKey::UpdateTime => Ord::cmp(
            &notice_millis(a.update_time).unwrap_or(i64::MIN),
            &notice_millis(b.update_time).unwrap_or(i64::MIN),
        ),
    }
}

/// Java `PgsqlUtils.sortWrapper(list, sortList)`：按请求顺序组合各键的比较器
///（`-` 为倒序），稳定排序 —— 未给出排序键时保持原序。
fn sort_notices(rows: &mut [notice_model::Model], sorts: &[NoticeSort], now_ms: i64) {
    rows.sort_by(|a, b| {
        for sort in sorts {
            let (key, desc) = NoticeSortKey::of(sort);
            let ordering = compare_notice(a, b, key, now_ms);
            let ordering = if desc { ordering.reverse() } else { ordering };
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        std::cmp::Ordering::Equal
    });
}

pub async fn do_get_notice_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    payload: NoticeListRequest,
) -> Result<CommonResponse<NoticeListResponse>> {
    let db = &db.pg_conn;
    let now = Utc::now().naive_utc();

    // Java NoticeDao.getList：标题非空白才做模糊匹配；没有 ORDER BY —— 此前
    // Rust 侧恒按 sortIndex 倒序且忽略请求的 sort，无参请求取到的行集与 Java
    // 不同。公告量小：全量取回后在内存做频道/有效期过滤与排序。
    let mut query = notice_model::Entity::find_safety();
    if let Some(title) = payload.title.as_deref().filter(|t| !t.trim().is_empty()) {
        query = query.filter(notice_model::Column::Title.like(format!("%{}%", escape_like(title))));
    }
    let mut rows = query.all(db).await?;

    // Java NoticeDaoImpl.getList：频道列表为空即不过滤（前端未选频道时提交
    // `channels: []`，此前会被过滤成空列表）；非空时任一频道命中即保留。
    if let Some(channels) = payload.channels.filter(|c| !c.is_empty()) {
        let wanted: Vec<String> = channels
            .iter()
            .map(|c| {
                serde_json::to_string(c)
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_string()
            })
            .collect();
        rows.retain(|n| {
            let chans: Vec<String> =
                serde_json::from_value(serde_json::to_value(&n.channel).unwrap_or_default())
                    .unwrap_or_default();
            chans.iter().any(|c| wanted.contains(c))
        });
    }
    // Java NoticeDao.postGetList：getValid 为 null 不过滤；true 取当前有效，
    // false 取当前**无效**（此前 false 被当作不过滤）。
    if let Some(get_valid) = payload.get_valid {
        rows.retain(|n| is_notice_valid(n, now.and_utc().timestamp_millis()) == get_valid);
    }

    if let Some(sorts) = payload.sort.as_deref()
        && !sorts.is_empty()
    {
        sort_notices(&mut rows, sorts, now.and_utc().timestamp_millis());
    }

    // Java PgsqlUtils.paginateWrapper：current/size 缺省为 1/10；`size` 回的是
    // **当前页的记录数**（`list.size()`），不是请求的页大小 —— 与其它分页域不同。
    let total = rows.len();
    let size = payload.page.size.unwrap_or(10).min(200) as usize;
    let current = payload.page.current.unwrap_or(1).max(1) as usize;
    let offset = current.saturating_sub(1).saturating_mul(size);
    let items: Vec<notice_model::Model> = rows.into_iter().skip(offset).take(size).collect();

    // Java `NoticeController.listNotice`：对当前页记录调 `appendUser`，取 id 的
    // getter 是 `NoticeVo::getCreatorId` / `NoticeVo::getUpdaterId`——而
    // `NoticeSearchDto → NoticeVo` 的 `getVo()` 由 `NoticeDto`（无 creatorId 字段）
    // 拷贝而来，实测 creatorId 恒为 null，users 只含 updaterId 对应的用户。这里按
    // 实测口径：公告列表的 VO 沿用库内 creator_id（Java 该字段实测为 null），
    // users 只按 updaterId 取。
    let user_ids: std::collections::HashSet<i64> =
        items.iter().filter_map(|n| n.updater_id).collect();

    let mut arr = Vec::with_capacity(items.len());
    for it in items {
        // map channel wrapper (Vec<String>) to NoticeChannel enum where possible
        let mut channels: Vec<NoticeChannel> = Vec::new();
        if let serde_json::Value::Array(arr_val) = serde_json::to_value(&it.channel)? {
            for v in arr_val {
                if let Some(s) = v.as_str() {
                    match s {
                        "APPLICATION" => channels.push(NoticeChannel::Application),
                        "CLIENT_APP" => channels.push(NoticeChannel::ClientApp),
                        "CLIENT_PC" => channels.push(NoticeChannel::ClientPc),
                        "COMMON" => channels.push(NoticeChannel::Common),
                        "DADIAN" => channels.push(NoticeChannel::Dadian),
                        "DASHBOARD" => channels.push(NoticeChannel::Dashboard),
                        "TIANLI" => channels.push(NoticeChannel::Tianli),
                        "WEB" => channels.push(NoticeChannel::Web),
                        _ => {},
                    }
                }
            }
        }

        arr.push(NoticeVO {
            version: it.version,
            id: it.id,
            create_time: it.create_time.and_utc().timestamp_millis() as f64,
            update_time: it
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            // Java 实测：`NoticeSearchDto` → `NoticeVo` 的 `getVo()` 经 `NoticeDto`
            // 拷贝，而 DTO 没有 creatorId 字段，列表里该字段恒为 null（库里
            // creator_id 仍有值，只是不下发）。users 字典同理只含 updaterId 的用户。
            creator_id: None,
            updater_id: it.updater_id,
            title: it.title,
            content: it.content,
            channels,
            sort_index: it.sort_index as i64,
            valid_time_start: it
                .valid_time_start
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            valid_time_end: it
                .valid_time_end
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
        });
    }
    let page_len = arr.len() as i64;
    let payload = NoticeListResponse {
        total: total as i64,
        items: arr,
        size: page_len,
    };
    let users = super::sys_user_map(db, &user_ids).await?;
    Ok(CommonResponse::new(Ok(payload)).with_users(users))
}

pub async fn do_delete_notice(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let db = &db.pg_conn;
    let n = notice_model::Entity::find_safety_by_id(id).one(db).await?;
    let n = n.ok_or_else(|| DomainError::Business("Notice not found".into()))?;
    let mut am: notice_model::ActiveModel = n.into();
    am.del_flag = Set(true);
    notice_model::Entity::delete_safety(am)?.exec(db).await?;
    super::super::ws::ws_broadcast("NoticeDeleted", serde_json::json!(id));
    Ok(CommonResponse::new(Ok(true)))
}

pub async fn do_add_notice(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: NoticeAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    let now = Utc::now().naive_utc();
    let active = notice_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        title: Set(payload.title),
        content: Set(Some(payload.content)),
        channel: Set(ChannelWrapper(
            payload
                .channel
                .iter()
                .map(|c| {
                    serde_json::to_string(c)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string()
                })
                .collect(),
        )),
        sort_index: Set(payload.sort_index.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        valid_time_start: Set(parse_valid_time(payload.valid_time_start.as_ref(), now)),
        valid_time_end: Set(parse_valid_time(payload.valid_time_end.as_ref(), now)),
    };

    let res = active.insert(&db.pg_conn).await?;
    super::super::ws::ws_broadcast("NoticeAdded", serde_json::json!(res.id));
    Ok(CommonResponse::new(Ok(res.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").expect("valid timestamp")
    }

    /// 「当前时间」= 2026-06-01 00:00:00 UTC 的毫秒时间戳。
    fn now_ms() -> i64 {
        ts("2026-06-01 00:00:00").and_utc().timestamp_millis()
    }

    /// 一条公告：有效期以「相对 NOW 的天数」给出，`None` 表示无界。
    fn notice(
        id: i64,
        sort_index: i32,
        start_days: Option<i64>,
        end_days: Option<i64>,
    ) -> notice_model::Model {
        let day = chrono::Duration::days(1);
        let now = ts("2026-06-01 00:00:00");
        notice_model::Model {
            version: 1,
            id,
            create_time: now,
            update_time: Some(now),
            creator_id: Some(1),
            updater_id: None,
            del_flag: false,
            channel: ChannelWrapper(vec![]),
            title: format!("notice-{id}"),
            content: None,
            valid_time_start: start_days.map(|d| now + day * d as i32),
            valid_time_end: end_days.map(|d| now + day * d as i32),
            sort_index,
        }
    }

    fn ids(rows: &[notice_model::Model]) -> Vec<i64> {
        rows.iter().map(|r| r.id).collect()
    }

    fn sorts(values: &[&str]) -> Vec<NoticeSort> {
        values
            .iter()
            .map(|s| serde_json::from_str(&format!("\"{s}\"")).expect("valid sort key"))
            .collect()
    }

    /// 未给排序键：保持查询原序（Java `sortWrapper` 对空 sortList 原样返回）。
    #[test]
    fn no_sort_keeps_query_order() {
        let mut rows = [notice(3, 9, None, None), notice(1, 1, None, None)];
        sort_notices(&mut rows, &[], now_ms());
        assert_eq!(ids(&rows), [3, 1]);
    }

    /// 单键倒序 + 稳定排序：同键值的记录保持原序。
    #[test]
    fn sort_index_desc_is_stable() {
        let mut rows = [
            notice(1, 5, None, None),
            notice(2, 9, None, None),
            notice(3, 5, None, None),
            notice(4, 1, None, None),
        ];
        sort_notices(&mut rows, &sorts(&["sortIndex-"]), now_ms());
        assert_eq!(ids(&rows), [2, 1, 3, 4]);
    }

    /// 前端默认排序 `["isValid-", "sortIndex-"]`：有效的在前，组内再按权重倒序。
    /// 2 已过期（截止在昨天），3 尚未生效（明天开始）。
    #[test]
    fn multi_key_sort_follows_the_request_order() {
        let mut rows = [
            notice(1, 1, Some(-10), Some(10)),
            notice(2, 9, Some(-10), Some(-1)),
            notice(3, 9, Some(1), Some(10)),
            notice(4, 5, Some(-10), Some(10)),
        ];
        sort_notices(&mut rows, &sorts(&["isValid-", "sortIndex-"]), now_ms());
        assert_eq!(ids(&rows), [4, 1, 2, 3]);
    }

    /// 空值哨兵与 Java 一致：起止皆空 = 恒有效、恒生效；截止为空即仍生效。
    #[test]
    fn validity_keys_use_the_java_null_sentinels() {
        let now = now_ms();
        let unbounded = notice(1, 0, None, None);
        let expired = notice(2, 0, Some(-10), Some(-1));
        let upcoming = notice(3, 0, Some(1), Some(10));
        let open_ended = notice(4, 0, Some(-1), None);

        assert!(is_notice_valid(&unbounded, now));
        assert!(!is_notice_valid(&expired, now));
        assert!(!is_notice_valid(&upcoming, now));
        assert!(is_notice_valid(&open_ended, now));

        assert!(is_notice_effective(&unbounded, now));
        assert!(!is_notice_effective(&expired, now));
        // validType 只看截止时间：尚未生效的公告也算「生效类型」
        assert!(is_notice_effective(&upcoming, now));
        assert!(is_notice_effective(&open_ended, now));

        // validTimeEnd 升序：截止为空（最晚）排最后
        let mut rows = [expired.clone(), unbounded.clone()];
        sort_notices(&mut rows, &sorts(&["validTimeEnd+"]), now);
        assert_eq!(ids(&rows), [2, 1]);
        // validTimeStart 降序：起始为空（最早）排最后
        let mut rows = [upcoming.clone(), unbounded.clone()];
        sort_notices(&mut rows, &sorts(&["validTimeStart-"]), now);
        assert_eq!(ids(&rows), [3, 1]);
    }

    /// 标题比较忽略大小写（Java `String.CASE_INSENSITIVE_ORDER`），`id` 键可用。
    #[test]
    fn title_compare_ignores_case_and_id_sort_is_numeric() {
        assert_eq!(
            case_insensitive_cmp("Alpha", "alpha"),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            case_insensitive_cmp("alpha", "Beta"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            case_insensitive_cmp("公告", "公告"),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            case_insensitive_cmp("abc", "abcd"),
            std::cmp::Ordering::Less
        );

        let mut rows = [
            notice(10, 0, None, None),
            notice(9, 0, None, None),
            notice(100, 0, None, None),
        ];
        sort_notices(&mut rows, &sorts(&["id+"]), now_ms());
        assert_eq!(ids(&rows), [9, 10, 100]);
        sort_notices(&mut rows, &sorts(&["id-"]), now_ms());
        assert_eq!(ids(&rows), [100, 10, 9]);
    }
}
