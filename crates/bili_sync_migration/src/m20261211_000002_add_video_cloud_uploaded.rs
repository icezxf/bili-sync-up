use sea_orm::Statement;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 标记该视频是否已上传到云盘并清理了本地文件。
        // 保留 video 记录以防下次扫描重复下载，仅本地文件不再保留。
        if !table_has_column(manager, "video", "cloud_uploaded").await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(Video::Table)
                        .add_column(
                            ColumnDef::new(Video::CloudUploaded)
                                .boolean()
                                .not_null()
                                .default(false)
                                .to_owned(),
                        )
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drop_column_if_exists(manager, "video", "cloud_uploaded", Video::CloudUploaded).await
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

async fn drop_column_if_exists(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &str,
    col: Video,
) -> Result<(), DbErr> {
    if table_has_column(manager, table, column).await? {
        manager
            .alter_table(Table::alter().table(Video::Table).drop_column(col).to_owned())
            .await?;
    }
    Ok(())
}

#[derive(DeriveIden)]
enum Video {
    Table,
    CloudUploaded,
}
