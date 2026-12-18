use sea_orm::Statement;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 云盘同步改为通用本地文件模型：加 local_path（唯一），video_id 可空。
        if !table_has_column(manager, "cloud_file_map", "local_path").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(CloudFileMap::Table)
                        .add_column(
                            ColumnDef::new(CloudFileMap::LocalPath)
                                .string()
                                .not_null()
                                .default("")
                                .to_owned(),
                        )
                        .to_owned(),
                )
                .await?;
        }
        // 为已有记录回填 local_path（旧记录用 remote_path 占位，避免唯一键冲突）
        let _ = manager
            .get_connection()
            .execute(Statement::from_sql_and_values(
                manager.get_database_backend(),
                "UPDATE cloud_file_map SET local_path = remote_path || '#' || remote_file_id WHERE local_path = ''",
                [],
            ))
            .await;
        // SQLite 不支持直接改列非空/唯一，用唯一索引保证 local_path 唯一
        let _ = manager
            .create_index(
                Index::create()
                    .table(CloudFileMap::Table)
                    .name("idx_cloud_file_map_local_path")
                    .col(CloudFileMap::LocalPath)
                    .unique()
                    .to_owned(),
            )
            .await;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let _ = manager
            .drop_index(Index::drop().name("idx_cloud_file_map_local_path").to_owned())
            .await;
        Ok(())
    }
}

async fn table_has_column(manager: &SchemaManager<'_>, table: &str, column: &str) -> Result<bool, DbErr> {
    let stmt = Statement::from_string(
        manager.get_database_backend(),
        format!("PRAGMA table_info('{}')", table),
    );
    let rows = sea_orm::ConnectionTrait::query_all(manager.get_connection(), stmt).await?;
    for row in rows {
        let name: Option<String> = row.try_get("", "name").ok();
        if name.as_deref() == Some(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(DeriveIden)]
enum CloudFileMap {
    Table,
    LocalPath,
}
