//! BinaryMD5 archive export for items.
//!
//! Mirrors Java `ItemDocController` / `ItemDaoImpl.refreshItemBinaryList`.
//! Items are grouped by `hidden_flag`, each group becomes one page (index 0),
//! serialized to JSON, GZIP-compressed, and keyed by the MD5 of the compressed
//! bytes.
//!
//! A result-level cache avoids re-scanning the whole table on every request:
//! a warm `get_result_cached("item:result", ...)` performs zero DB queries.

use anyhow::Result;
use std::collections::BTreeMap;

use _database::{DatabaseConnectionMap, models::item::item as item_model};
use _utils::{
    db_operations::SafeEntityTrait, errors::DomainError, jwt::AuthInfo,
    models::wrapper::CommonResponse,
};
use sea_orm::QuerySelect;

use super::binary_doc::{
    BinaryMd5Vo, CachedPage, ResultEntry, get_or_compute, get_result_cached, serialize_compress_md5,
};

use super::item::{item_to_vo, type_id_map};

/// `GET /item_doc/list_page_bin_md5`
///
/// Returns the MD5 list for all item pages. Each `hidden_flag` group is a
/// single page (index 0). Served from the result cache — no DB scan on a
/// warm hit.
pub async fn do_list_page_bin_md5(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _payload: serde_json::Value,
) -> Result<CommonResponse<Vec<BinaryMd5Vo>>> {
    // 可见性（Java ItemDoc）：低等级用户拿不到高等级分组的 md5。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entries = item_result(db).await?;
    Ok(CommonResponse::new(Ok(entries
        .iter()
        .filter(|e| allowed.contains(&entry_flag(&e.key)))
        .map(|e| e.vo.clone())
        .collect())))
}

/// `GET /item_doc/list_page_bin/{md5}`
///
/// Returns the GZIP-compressed JSON bytes for the page whose MD5 matches.
/// Served from the result cache — no DB scan on a warm hit.
pub async fn do_list_page_bin(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    md5: String,
) -> Result<Vec<u8>> {
    // 与 md5 清单同口径的角色过滤：知道 md5 也不能取到越权分组。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entries = item_result(db).await?;
    entries
        .iter()
        .find(|e| e.vo.md5 == md5 && allowed.contains(&entry_flag(&e.key)))
        .map(|e| e.bytes.to_vec())
        .ok_or_else(|| DomainError::Business("分页数据未生成或超出获取范围".into()).into())
}

/// Cache key 形如 `item:{flag}` —— 解析其中的 flag。
fn entry_flag(key: &str) -> i32 {
    key.split(':')
        .nth(1)
        .and_then(|f| f.parse().ok())
        .unwrap_or(-1)
}

/// Compute (and cache) the full item page set.
async fn item_result(db: &DatabaseConnectionMap) -> Result<Vec<ResultEntry>> {
    get_result_cached(db, "item:result".into(), async {
        let db = &db.pg_conn;
        // Query all non-deleted items (once per TTL window)
        let items = item_model::Entity::find_safety().all(db).await?;
        let type_map = type_id_map(db).await?;
        let count_map = marker_count_split(db).await?;
        let area_flags = area_flag_maps(db).await?;

        // 分组键 = area 覆盖后的生效 flag（Java `getItemVoGroups` 里
        // `itemOverrideFlagMap` 的值），不是 `item.hidden_flag` 本身。
        let mut groups: BTreeMap<i32, Vec<&item_model::Model>> = BTreeMap::new();
        for item in &items {
            let effective = area_flags.effective_flag(item.hidden_flag as i32, item.area_id);
            groups.entry(effective).or_default().push(item);
        }

        // 与 Java 相同的组内排序：sortIndex DESC → areaId ASC → id ASC。
        // `items` 来自无 ORDER BY 的全表扫描，不显式排序会让档案字节随
        // 物理顺序漂移，md5 无法跨副本稳定、更无法与 Java 交叉校验。
        for group in groups.values_mut() {
            group.sort_by(|a, b| {
                b.sort_index
                    .cmp(&a.sort_index)
                    .then(a.area_id.cmp(&b.area_id))
                    .then(a.id.cmp(&b.id))
            });
        }

        // Each group → one page → cached (serialize + compress + MD5).
        // The blob is serialized through the camelCase `ItemVO` (the wire
        // contract of the item_doc pages is the Java `ItemVo` naming —
        // snake_case models would break the frontend parser).
        let mut entries = Vec::with_capacity(groups.len());
        for (flag, group_items) in &groups {
            let key = format!("item:{flag}");
            let page = get_or_compute(key.clone(), async {
                let vos: Vec<_> = group_items
                    .iter()
                    .map(|m| {
                        // Java：countSplit 先把「可被本组 flag 覆盖」的子项
                        // 归并到 flag，再按 flag 升序；count 只累加这些子项。
                        let mut vo = item_to_vo(m, &type_map, &count_map.flat);
                        let split = count_map.normalized_split(*flag, m.id);
                        vo.count = Some(split.iter().map(|(_, v)| *v).sum());
                        vo.count_split = split.into_iter().collect();
                        vo
                    })
                    .collect();
                let (compressed, md5_hex) = serialize_compress_md5(&vos)?;
                Ok(CachedPage {
                    md5: md5_hex,
                    time: chrono::Utc::now().timestamp_millis(),
                    bytes: compressed.into(),
                })
            })
            .await?;
            entries.push(ResultEntry {
                key,
                vo: BinaryMd5Vo {
                    md5: page.md5,
                    time: page.time,
                },
                bytes: page.bytes,
            });
        }
        Ok(entries)
    })
    .await
}

/// `item.area_id` → (最终地区 flag, 父地区 flag)。只取未删地区（Java
/// `areaMapper.selectList(eq(del_flag, false))`），父地区通过 `parent_id`
/// 查同一张表。`marker_doc` 的 marker 分组也复用本结构。
pub(crate) struct AreaFlagMaps {
    /// area_id → 该地区自身 flag（`is_final` 与否都记，取 flag 用）
    final_flag: std::collections::HashMap<i64, i32>,
    /// area_id → 父地区 flag（父地区不存在 / 已删时为 None）
    parent_flag: std::collections::HashMap<i64, i32>,
}

impl AreaFlagMaps {
    /// 测试用构造器：直接给出两级 flag 映射，不经过数据库。
    #[cfg(test)]
    pub(crate) fn for_test(
        final_flag: std::collections::HashMap<i64, i32>,
        parent_flag: std::collections::HashMap<i64, i32>,
    ) -> Self {
        Self {
            final_flag,
            parent_flag,
        }
    }

    /// 按覆盖规则得出实体生效 flag（两级：先最终地区、再父地区）。
    pub(crate) fn effective_flag(&self, entity_flag: i32, area_id: i64) -> i32 {
        let final_flag = self.final_flag.get(&area_id).copied();
        let parent_flag = self.parent_flag.get(&area_id).copied();
        _utils::types::effective_hidden_flag(entity_flag, final_flag, parent_flag)
    }
}

pub(crate) async fn area_flag_maps(db: &sea_orm::DatabaseConnection) -> Result<AreaFlagMaps> {
    use _database::models::area::area as area_model;
    let rows: Vec<(i64, i64, i32)> = area_model::Entity::find_safety()
        .select_only()
        .column(area_model::Column::Id)
        .column(area_model::Column::ParentId)
        .column(area_model::Column::HiddenFlag)
        .into_tuple::<(i64, i64, i32)>()
        .all(db)
        .await?;
    let mut final_flag = std::collections::HashMap::new();
    let mut parent_by_parent_id = std::collections::HashMap::new();
    for (id, parent_id, flag) in &rows {
        final_flag.insert(*id, *flag);
        parent_by_parent_id.insert(*id, (*parent_id, *flag));
    }
    let mut parent_flag = std::collections::HashMap::new();
    for (id, parent_id, _) in &rows {
        if let Some((_, flag)) = parent_by_parent_id.get(parent_id) {
            parent_flag.insert(*id, *flag);
        }
    }
    Ok(AreaFlagMaps {
        final_flag,
        parent_flag,
    })
}

/// `item_id → (marker_flag → count 之和)`。Java
/// `generateItemMarkerInfo` 先按「关联所在点位的 hidden_flag」把数量分组，
/// 再在 `getItemVoGroups` 里做覆盖归并。这里保留原始分组，归并在序列化
/// 时按当前组的 flag 现算。
pub(crate) struct ItemCountSplit {
    /// item_id → 全部关联的 count 总和（`count_split` 归一后的兜底）
    pub flat: std::collections::HashMap<i64, i64>,
    /// item_id → {marker_flag → count 之和}
    split: std::collections::HashMap<i64, std::collections::BTreeMap<i32, i64>>,
}

impl ItemCountSplit {
    /// 与 Java 一致：把「可被 `group_flag` 覆盖」的子项合并到 `group_flag`，
    /// 其余子项原样保留，最后按 flag 升序输出。
    pub(crate) fn normalized_split(&self, group_flag: i32, item_id: i64) -> Vec<(i64, i64)> {
        let Some(raw) = self.split.get(&item_id) else {
            return Vec::new();
        };
        let mut merged: std::collections::BTreeMap<i32, i64> = std::collections::BTreeMap::new();
        for (flag, count) in raw {
            let key = if _utils::types::hidden_flag_can_override(group_flag, *flag) {
                group_flag
            } else {
                *flag
            };
            *merged.entry(key).or_default() += *count;
        }
        merged.into_iter().map(|(k, v)| (k as i64, v)).collect()
    }
}

pub(crate) async fn marker_count_split(db: &sea_orm::DatabaseConnection) -> Result<ItemCountSplit> {
    use _database::models::marker::{marker as marker_model, marker_item_link as mil_model};
    // 关联行（未删）与点位 flag（未删）分两次读取再在内存里 join。
    // 拆成两次查询是为了避免 sea-orm 里对 join 后另一张表的列写限定条件
    // （`Expr::col((Entity, Column))` 不能直接作为 `QueryFilter`）。
    // 点位表只有 id / hidden_flag 两列参与，全表扫的代价远小于档案重建。
    let marker_flags: std::collections::HashMap<i64, i32> = marker_model::Entity::find_safety()
        .select_only()
        .column(marker_model::Column::Id)
        .column(marker_model::Column::HiddenFlag)
        .into_tuple::<(i64, i32)>()
        .all(db)
        .await?
        .into_iter()
        .collect();
    let links: Vec<(i64, i64, i32)> = mil_model::Entity::find_safety()
        .select_only()
        .column(mil_model::Column::ItemId)
        .column(mil_model::Column::MarkerId)
        .column(mil_model::Column::Count)
        .into_tuple::<(i64, i64, i32)>()
        .all(db)
        .await?;

    let mut split: std::collections::HashMap<i64, std::collections::BTreeMap<i32, i64>> =
        std::collections::HashMap::new();
    let mut flat: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for (item_id, marker_id, count) in links {
        // 点位已软删 → 不计入（Java `markerList` 只查 del_flag=false）
        let Some(flag) = marker_flags.get(&marker_id).copied() else {
            continue;
        };
        *split.entry(item_id).or_default().entry(flag).or_default() += count as i64;
        *flat.entry(item_id).or_default() += count as i64;
    }
    Ok(ItemCountSplit { flat, split })
}

#[cfg(test)]
mod tests {
    use super::{AreaFlagMaps, ItemCountSplit, serialize_compress_md5};

    fn area_maps(rows: &[(i64, i64, i32)]) -> AreaFlagMaps {
        // 直接用 effective_flag 的输入形态构造：final = 自身 flag，
        // parent = 父地区 flag。
        let mut final_flag = std::collections::HashMap::new();
        let mut by_id = std::collections::HashMap::new();
        for (id, parent, flag) in rows {
            final_flag.insert(*id, *flag);
            by_id.insert(*id, (*parent, *flag));
        }
        let mut parent_flag = std::collections::HashMap::new();
        for (id, parent, _) in rows {
            if let Some((_, flag)) = by_id.get(parent) {
                parent_flag.insert(*id, *flag);
            }
        }
        AreaFlagMaps {
            final_flag,
            parent_flag,
        }
    }

    /// 物品分组键必须是 area 覆盖后的 flag，否则 1/2 类物品无法并入 0/3 组
    /// （实测 Java item_doc 2 页、Rust 4 页的直接原因）。
    #[test]
    fn item_grouping_uses_area_override() {
        // area 100 是最终地区 flag=0，父 200 flag=0
        let maps = area_maps(&[(100, 200, 0), (200, -1, 0)]);
        // 物品自身 flag=1，但 area 100 flag=0 覆盖不了 1 → 保持 1
        assert_eq!(maps.effective_flag(1, 100), 1);
        // area 200 flag=1 可覆盖物品 0 → 1
        let maps = area_maps(&[(100, 200, 1), (200, -1, 0)]);
        assert_eq!(maps.effective_flag(0, 100), 1);
        // 物品 2 被 area 1 覆盖 → 1
        assert_eq!(maps.effective_flag(2, 100), 1);
    }

    /// 父地区参与覆盖：最终地区 flag=3（可覆盖 0）→3，父地区 flag=2
    /// （可覆盖 3）→2，与 Java 两段连续判断一致。
    #[test]
    fn item_grouping_applies_parent_area_as_second_step() {
        let maps = area_maps(&[(100, 200, 3), (200, -1, 2)]);
        assert_eq!(maps.effective_flag(0, 100), 2);
    }

    /// countSplit 归并：可被组 flag 覆盖的子项并入组 flag，其余保留，
    /// 输出按 flag 升序；count = 归并后求和。
    #[test]
    fn count_split_merges_overridable_buckets() {
        let mut split = std::collections::HashMap::new();
        let mut buckets = std::collections::BTreeMap::new();
        buckets.insert(0i32, 5i64);
        buckets.insert(1i32, 2i64);
        buckets.insert(3i32, 7i64);
        split.insert(42i64, buckets);
        let counts = ItemCountSplit {
            flat: std::collections::HashMap::new(),
            split,
        };
        // 组 flag=2（BETA，掩码 1|2|4|8 → 可覆盖 {0,1,2,3}）：全部并入 2
        assert_eq!(counts.normalized_split(2, 42), vec![(2, 14)]);
        // 组 flag=1（INVISIBLE，掩码 {0,1,2}）：0/1 并入 1，3 保留
        assert_eq!(counts.normalized_split(1, 42), vec![(1, 7), (3, 7)]);
        // 组 flag=3（EASTER_EGG，掩码 {0,3}）：0 与 3 并入 3，1 保留
        assert_eq!(counts.normalized_split(3, 42), vec![(1, 2), (3, 12)]);
        // 组 flag=0（NORMAL，掩码 {0}）：只有 0 是本体，1/3 保留
        assert_eq!(counts.normalized_split(0, 42), vec![(0, 5), (1, 2), (3, 7)]);
        // 无关联 → 空
        assert!(counts.normalized_split(0, 999).is_empty());
    }

    /// 档案序列化必须按 key 字母序（fastjson2 默认），否则结构体声明顺序
    /// 会静默改变每一页的 md5。
    #[test]
    fn archive_json_keys_are_alphabetical() {
        #[derive(serde::Serialize)]
        struct Z {
            zeta: u8,
            alpha: u8,
            mid: u8,
        }
        let (compressed, md5) = serialize_compress_md5(&vec![Z {
            zeta: 3,
            alpha: 1,
            mid: 2,
        }])
        .expect("serialize");
        use std::io::Read;
        let mut raw = String::new();
        flate2::read::GzDecoder::new(&compressed[..])
            .read_to_string(&mut raw)
            .expect("gunzip");
        assert_eq!(raw, r#"[{"alpha":1,"mid":2,"zeta":3}]"#);
        assert_eq!(md5.len(), 32);
        // 同样输入两次得到同样字节（缓存键必须可复现）
        let (c2, m2) = serialize_compress_md5(&vec![Z {
            zeta: 3,
            alpha: 1,
            mid: 2,
        }])
        .expect("serialize");
        assert_eq!(compressed, c2);
        assert_eq!(md5, m2);
    }
}
