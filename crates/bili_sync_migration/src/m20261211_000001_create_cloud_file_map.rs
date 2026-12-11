use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 本地视频/文件 → 移动云盘 fileId 映射。
        // 上传成功后写入，删除视频时按此映射精确删云盘文件。
        manager
            .create_table(
                Table::create()
                    .table(CloudFileMap::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(CloudFileMap::Id)
                            .integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(CloudFileMap::VideoId).integer().not_null())
                    .col(ColumnDef::new(CloudFileMap::PageId).integer())
                    .col(ColumnDef::new(CloudFileMap::RemotePath).string().not_null())
                    .col(ColumnDef::new(CloudFileMap::FileName).string().not_null())
                    .col(ColumnDef::new(CloudFileMap::RemoteFileId).string().not_null())
                    .col(
                        ColumnDef::new(CloudFileMap::Provider)
                            .string()
                            .not_null()
                            .default("mobile139"),
                    )
                    .col(ColumnDef::new(CloudFileMap::CreatedAt).string().not_null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .table(CloudFileMap::Table)
                    .name("idx_cloud_file_map_video")
                    .col(CloudFileMap::VideoId)
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .table(CloudFileMap::Table)
                    .name("idx_cloud_file_map_remote_id")
                    .col(CloudFileMap::RemoteFileId)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(CloudFileMap::Table).to_owned())
            .await?;
        Ok(())
    }
}

#[derive(DeriveIden)]
enum CloudFileMap {
    Table,
    Id,
    VideoId,
    PageId,
    RemotePath,
    FileName,
    RemoteFileId,
    Provider,
    CreatedAt,
}
