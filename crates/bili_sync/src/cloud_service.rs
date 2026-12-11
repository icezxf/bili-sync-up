//! 云盘同步服务层：配置存取、上传文件、删除文件、映射管理。
//!
//! 配置存在 config_items（key: `mobile139_auth` / `mobile139_enabled` / `mobile139_remote_root`），
//! 映射存在 cloud_file_map 表。所有操作围绕移动云盘(139)客户端。
//!
//! 注：上传/删除辅助函数将在下载与删除流程接入后调用，未接入前允许 dead_code。
#![allow(dead_code)]

use std::path::Path;

use anyhow::{Context, Result};
use bili_sync_entity::{cloud_file_map, config_item};
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use tracing::{info, warn};

use crate::mobile_cloud::MobileCloud;
use crate::utils::time_format::now_standard_string;

pub const KEY_AUTH: &str = "mobile139_auth";
pub const KEY_ENABLED: &str = "mobile139_enabled";
pub const KEY_REMOTE_ROOT: &str = "mobile139_remote_root";
pub const PROVIDER: &str = "mobile139";

/// 读取一个 config_items 配置项（JSON value）。
async fn get_config(conn: &DatabaseConnection, key: &str) -> Result<Option<serde_json::Value>> {
    let item = config_item::Entity::find()
        .filter(config_item::Column::KeyName.eq(key))
        .one(conn)
        .await?;
    match item {
        Some(i) => Ok(Some(
            serde_json::from_str(&i.value_json).with_context(|| format!("解析配置 {} 失败", key))?,
        )),
        None => Ok(None),
    }
}

/// 写入一个 config_items 配置项。
async fn set_config(conn: &DatabaseConnection, key: &str, value: serde_json::Value) -> Result<()> {
    let value_json = serde_json::to_string(&value)?;
    let existing = config_item::Entity::find()
        .filter(config_item::Column::KeyName.eq(key))
        .one(conn)
        .await?;
    match existing {
        Some(m) => {
            let mut active: config_item::ActiveModel = m.into();
            active.value_json = Set(value_json);
            active.updated_at = Set(now_standard_string());
            active.update(conn).await?;
        }
        None => {
            config_item::ActiveModel {
                key_name: Set(key.to_string()),
                value_json: Set(value_json),
                updated_at: Set(now_standard_string()),
            }
            .insert(conn)
            .await?;
        }
    }
    Ok(())
}

pub async fn set_auth(conn: &DatabaseConnection, auth: &str) -> Result<()> {
    // 校验凭据可被解析
    crate::mobile_cloud::phone_from_auth(auth).context("移动云盘 Authorization 校验失败")?;
    set_config(conn, KEY_AUTH, serde_json::Value::String(auth.to_string())).await
}

pub async fn get_auth(conn: &DatabaseConnection) -> Result<Option<String>> {
    Ok(get_config(conn, KEY_AUTH)
        .await?
        .and_then(|v| v.as_str().map(|s| s.to_string())))
}

pub async fn is_enabled(conn: &DatabaseConnection) -> Result<bool> {
    Ok(get_config(conn, KEY_ENABLED)
        .await?
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

pub async fn set_enabled(conn: &DatabaseConnection, enabled: bool) -> Result<()> {
    set_config(conn, KEY_ENABLED, serde_json::Value::Bool(enabled)).await
}

pub async fn get_remote_root(conn: &DatabaseConnection) -> Result<String> {
    Ok(get_config(conn, KEY_REMOTE_ROOT)
        .await?
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

pub async fn set_remote_root(conn: &DatabaseConnection, root: &str) -> Result<()> {
    set_config(conn, KEY_REMOTE_ROOT, serde_json::Value::String(root.to_string())).await
}

/// 构建客户端（凭据缺失时返回 None）。
pub async fn client(conn: &DatabaseConnection) -> Result<Option<MobileCloud>> {
    match get_auth(conn).await? {
        Some(auth) if !auth.trim().is_empty() => Ok(Some(MobileCloud::new(&auth)?)),
        _ => Ok(None),
    }
}

/// 确保云盘上远程目录存在（逐级解析/创建），返回目录 fileId。
pub async fn ensure_remote_dir(cloud: &MobileCloud, remote_root: &str, rel_dir: &str) -> Result<String> {
    // 根：如果配置了远程根目录，先解析（不存在则创建）
    let mut parent = "/".to_string();
    let full = if remote_root.trim().is_empty() {
        rel_dir.trim_matches('/').to_string()
    } else {
        format!("{}/{}", remote_root.trim_matches('/'), rel_dir.trim_matches('/'))
    };
    for part in full.split('/').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let children = cloud.list_dir(&parent).await?;
        if let Some((_, _, id)) = children.iter().find(|(name, is_dir, _)| *is_dir && name == part) {
            parent = id.clone();
        } else {
            parent = cloud.mkdir(&parent, part).await?;
        }
    }
    Ok(parent)
}

/// 上传本地文件到云盘并记录映射。
/// rel_dir: 相对于网盘根目录的目录（如 "B站/UP主"）；file_name: 文件名。
/// 返回 (remote_file_id, mode)。
pub async fn upload_file(
    conn: &DatabaseConnection,
    video_id: i32,
    page_id: Option<i32>,
    local_path: &Path,
    rel_dir: &str,
) -> Result<(String, String)> {
    let cloud = client(conn).await?.context("移动云盘未配置 Authorization")?;
    let remote_root = get_remote_root(conn).await?;
    let dir_id = ensure_remote_dir(&cloud, &remote_root, rel_dir).await?;
    let file_name = local_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("本地文件名无效")?;
    let bytes = tokio::fs::read(local_path)
        .await
        .with_context(|| format!("读取本地文件失败: {}", local_path.display()))?;
    let (file_id, mode) = cloud.upload(&dir_id, file_name, &bytes).await?;

    // 记录映射
    let remote_path = if remote_root.trim().is_empty() {
        rel_dir.trim_matches('/').to_string()
    } else {
        format!("{}/{}", remote_root.trim_matches('/'), rel_dir.trim_matches('/'))
    };
    cloud_file_map::ActiveModel {
        video_id: Set(video_id),
        page_id: Set(page_id),
        remote_path: Set(remote_path),
        file_name: Set(file_name.to_string()),
        remote_file_id: Set(file_id.clone()),
        provider: Set(PROVIDER.to_string()),
        created_at: Set(now_standard_string()),
        ..Default::default()
    }
    .insert(conn)
    .await?;

    info!(
        "已上传 {} 到移动云盘（fileId={}, mode={}）",
        local_path.display(),
        file_id,
        mode
    );
    Ok((file_id, mode))
}

/// 按 video_id 删除该视频的所有云盘文件映射，并删除云盘文件。
pub async fn delete_video_cloud_files(conn: &DatabaseConnection, video_id: i32) -> Result<usize> {
    let cloud = match client(conn).await? {
        Some(c) => c,
        None => {
            warn!("移动云盘未配置，跳过云盘文件删除（video_id={}）", video_id);
            return Ok(0);
        }
    };
    let maps = cloud_file_map::Entity::find()
        .filter(cloud_file_map::Column::VideoId.eq(video_id))
        .filter(cloud_file_map::Column::Provider.eq(PROVIDER))
        .all(conn)
        .await?;
    if maps.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = maps.iter().map(|m| m.remote_file_id.clone()).collect();
    cloud.remove(&ids).await?;
    cloud_file_map::Entity::delete_many()
        .filter(cloud_file_map::Column::VideoId.eq(video_id))
        .filter(cloud_file_map::Column::Provider.eq(PROVIDER))
        .exec(conn)
        .await?;
    info!("已删除 video_id={} 的 {} 个云盘文件", video_id, ids.len());
    Ok(ids.len())
}
