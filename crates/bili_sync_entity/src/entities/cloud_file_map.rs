use sea_orm::entity::prelude::*;

/// 本地视频/分P文件 → 移动云盘 fileId 映射。
/// 上传成功后写入，删除视频时按此映射精确删除云盘文件。
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "cloud_file_map")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub video_id: i32,
    pub page_id: Option<i32>,
    /// 本地文件绝对路径（唯一标识，云盘同步按它判断文件是否已上传/要删除）
    pub local_path: String,
    pub remote_path: String,
    pub file_name: String,
    pub remote_file_id: String,
    pub provider: String,
    pub created_at: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
