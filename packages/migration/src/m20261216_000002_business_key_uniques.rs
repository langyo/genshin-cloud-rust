//! m20261216_000002_business_key_uniques —— 业务键的部分唯一索引。
//!
//! 第九轮盲审（round-9 P2 / C2-P2-04）：`tag.tag`、`item_type_link`、
//! `item_area_public`、`tag_type_link` 都没有唯一约束，而写入端是「先查后插」
//! 且**在事务外**——并发创建同名标签会产生两行，之后按名操作（`get_single` /
//! `delete_by_name` / `update_by_name` / `icon_id_by_tag`）只命中任意一行，
//! 另一行变成永久孤儿。
//!
//! 与 `m20261215_000001` 的做法一致：部分唯一索引（`WHERE del_flag = false`），
//! 允许软删后重建同名行。建索引前先按「保留最新一行、其余软删」清理历史重复，
//! 否则在存量库上 `CREATE UNIQUE INDEX` 会失败并阻断整条迁移链。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// (索引名, 表, 列, 唯一键表达式) —— 建索引前的去重语句由 `dedupe_sql` 生成。
const UNIQUES: &[(&str, &str, &str, &str)] = &[
    ("uq_tag_tag_live", "tag", r#"("tag")"#, r#""tag""#),
    (
        "uq_item_type_link_live",
        "item_type_link",
        r#"("item_id", "type_id")"#,
        r#""item_id", "type_id""#,
    ),
    (
        "uq_item_area_public_live",
        "item_area_public",
        r#"("item_id", "area_id")"#,
        r#""item_id", "area_id""#,
    ),
    (
        "uq_tag_type_link_live",
        "tag_type_link",
        r#"("tag_name", "type_id")"#,
        r#""tag_name", "type_id""#,
    ),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for (name, table, columns, key) in UNIQUES {
            // 1) 先软删历史重复：每组保留 update_time / id 最大的那一行。
            //    幂等——没有重复时什么也不做。
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    r#"UPDATE "{schema}"."{table}" SET "del_flag" = true
                       WHERE "del_flag" = false AND "id" NOT IN (
                           SELECT keep_id FROM (
                               SELECT max("id") AS keep_id
                               FROM "{schema}"."{table}"
                               WHERE "del_flag" = false
                               GROUP BY {key}
                           ) AS keepers
                       )"#
                ))
                .await?;
            // 2) 再建部分唯一索引（IF NOT EXISTS：重复执行是 no-op）。
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    r#"CREATE UNIQUE INDEX IF NOT EXISTS "{name}"
                       ON "{schema}"."{table}" {columns}
                       WHERE "del_flag" = false"#
                ))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for (name, _, _, _) in UNIQUES {
            manager
                .get_connection()
                .execute_unprepared(&format!(r#"DROP INDEX IF EXISTS "{schema}"."{name}""#))
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::UNIQUES;

    #[test]
    fn every_business_key_gets_a_partial_unique_index() {
        assert_eq!(UNIQUES.len(), 4);
        for (name, table, columns, key) in UNIQUES {
            assert!(name.starts_with("uq_"), "{name}");
            assert!(
                columns.starts_with('(') && columns.ends_with(')'),
                "{columns}"
            );
            assert!(!key.is_empty(), "{table} needs a dedupe key");
        }
    }
}
