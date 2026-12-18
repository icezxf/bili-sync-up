//! 云盘同步服务层：配置存取、上传文件、删除文件、映射管理。
//!
//! 配置存在 config_items（key: `mobile139_auth` / `mobile139_enabled` / `mobile139_remote_root`），
//! 映射存在 cloud_file_map 表。所有操作围绕移动云盘(139)客户端。
//!
//! 注：上传/删除辅助函数将在下载与删除流程接入后调用，未接入前允许 dead_code。
#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bili_sync_entity::{cloud_file_map, config_item, video};
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use tracing::{debug, info, warn};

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
        local_path: Set(local_path.to_string_lossy().to_string()),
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

/// 把一个视频的所有本地文件上传到云盘，成功后清理本地并标记 cloud_uploaded。
///
/// local_dir: 视频本地目录（video.path）；rel_dir: 云盘上的相对目录（如 "B站/UP主/视频名"）。
/// 返回上传的文件数。任一文件上传失败则整体失败（不删本地、不标记），下次可重试。
pub async fn upload_video_and_cleanup(
    conn: &DatabaseConnection,
    video_id: i32,
    local_dir: &std::path::Path,
    rel_dir: &str,
) -> Result<usize> {
    use anyhow::bail;
    let cloud = client(conn).await?.context("移动云盘未配置 Authorization")?;
    let remote_root = get_remote_root(conn).await?;
    let dir_id = ensure_remote_dir(&cloud, &remote_root, rel_dir).await?;

    // 收集目录下所有文件（含子目录，保持相对结构）
    let mut files: Vec<(std::path::PathBuf, String)> = Vec::new();
    collect_files(local_dir, local_dir, &mut files).await?;
    if files.is_empty() {
        bail!("视频目录为空，跳过上传: {}", local_dir.display());
    }

    // 逐个上传并写映射
    let remote_path = if remote_root.trim().is_empty() {
        rel_dir.trim_matches('/').to_string()
    } else {
        format!("{}/{}", remote_root.trim_matches('/'), rel_dir.trim_matches('/'))
    };
    let mut uploaded = 0usize;
    for (local_path, relative) in &files {
        let file_name = relative.clone(); // 含子目录的相对路径作为云盘文件名
        let bytes = tokio::fs::read(local_path)
            .await
            .with_context(|| format!("读取本地文件失败: {}", local_path.display()))?;
        let (file_id, mode) = cloud.upload(&dir_id, &file_name, &bytes).await?;
        cloud_file_map::ActiveModel {
            video_id: Set(video_id),
            page_id: Set(None),
            local_path: Set(local_path.to_string_lossy().to_string()),
            remote_path: Set(remote_path.clone()),
            file_name: Set(file_name.clone()),
            remote_file_id: Set(file_id.clone()),
            provider: Set(PROVIDER.to_string()),
            created_at: Set(now_standard_string()),
            ..Default::default()
        }
        .insert(conn)
        .await?;
        uploaded += 1;
        info!("已上传 {}（fileId={}, mode={}）", relative, file_id, mode);
    }

    // 全部成功后删除本地文件与目录
    for (local_path, _) in &files {
        if let Err(e) = tokio::fs::remove_file(local_path).await {
            warn!("删除本地文件失败: {} - {}", local_path.display(), e);
        }
    }
    // 递归删除空目录
    let _ = remove_empty_dirs(local_dir).await;

    // 标记 video 已上传（保留记录避免重复下载）
    if let Some(video) = bili_sync_entity::video::Entity::find_by_id(video_id).one(conn).await? {
        let mut active: bili_sync_entity::video::ActiveModel = video.into();
        active.cloud_uploaded = Set(true);
        active.update(conn).await?;
    }

    info!(
        "视频 video_id={} 已全部上传云盘（{} 个文件），本地已清理",
        video_id, uploaded
    );
    Ok(uploaded)
}

/// 递归收集目录下所有文件，relative 为相对 root 的路径（用 / 分隔）。
fn collect_files<'a>(
    root: &'a std::path::Path,
    dir: &'a std::path::Path,
    out: &'a mut Vec<(std::path::PathBuf, String)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let mut entries = tokio::fs::read_dir(dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.is_dir() {
                collect_files(root, &path, out).await?;
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((path, rel));
            }
        }
        Ok(())
    })
}

/// 递归删除空目录（从叶到根）。
fn remove_empty_dirs(dir: &std::path::Path) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.path().is_dir() {
                remove_empty_dirs(&entry.path()).await;
            }
        }
        // 尝试删除当前目录（非空会失败，忽略）
        let _ = tokio::fs::remove_dir(dir).await;
    })
}

/// 清理云盘上一串空目录：从指定路径解析目录，自底向上删除空目录。
/// remote_path 形如 "BiliSync/B站/UP主/视频名"，不含前导 /。
/// 返回删除的目录数。遇到非空目录即停止向上（父目录可能还有其它视频）。
async fn cleanup_remote_empty_dirs(cloud: &MobileCloud, remote_path: &str) -> Result<usize> {
    let parts: Vec<&str> = remote_path
        .split('/')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Ok(0);
    }
    debug!("[云盘] 尝试清理空目录链: {}", remote_path);
    // 逐级解析出 (名称, fileId) 链
    let mut chain: Vec<(String, String)> = Vec::new();
    let mut parent = "/".to_string();
    for part in &parts {
        let children = cloud.list_dir(&parent).await?;
        match children.iter().find(|(name, is_dir, _)| *is_dir && name == part) {
            Some((name, _, id)) => {
                parent = id.clone();
                chain.push((name.clone(), id.clone()));
            }
            None => {
                debug!("[云盘] 目录链中未找到 '{}'（父 {}），停止清理", part, parent);
                return Ok(0);
            }
        }
    }
    // 自底向上删除空目录
    let mut removed = 0usize;
    for (name, id) in chain.iter().rev() {
        // 139 的 batchTrash 是异步任务：刚删完子目录后，父目录列表可能短时间内
        // 仍显示它（假"非空"）。因此非空时等待并复查几次，避免误判留下空目录。
        let mut children = cloud.list_dir(id).await?;
        for _ in 0..3 {
            if children.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            children = cloud.list_dir(id).await?;
        }
        if !children.is_empty() {
            debug!("[云盘] 目录 '{}' 确认非空（{} 项），停止向上清理", name, children.len());
            break;
        }
        cloud.remove(std::slice::from_ref(id)).await?;
        debug!("[云盘] 已删除空目录: {}", name);
        removed += 1;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Ok(removed)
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
    // batchTrash 是异步任务，等待文件真正从目录移除后再清理空目录
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    // 收集这些文件所在的云盘目录（去重），删除文件后清理空目录
    let mut dirs: std::collections::HashSet<String> = maps.iter().map(|m| m.remote_path.clone()).collect();
    cloud_file_map::Entity::delete_many()
        .filter(cloud_file_map::Column::VideoId.eq(video_id))
        .filter(cloud_file_map::Column::Provider.eq(PROVIDER))
        .exec(conn)
        .await?;
    // 云盘端：逐个尝试删除空目录（自底向上，遇到非空则停止该分支）
    // 注意：remote_path 记录时已经包含 remote_root 前缀，这里不能重复拼接。
    for dir_path in dirs.drain() {
        if dir_path.trim().is_empty() || dir_path == "/" {
            continue;
        }
        match cleanup_remote_empty_dirs(&cloud, &dir_path).await {
            Ok(n) if n > 0 => info!("[云盘] 清理空目录 {}（{} 级）", dir_path, n),
            _ => {}
        }
    }
    let deleted_name = video::Entity::find_by_id(video_id)
        .one(conn)
        .await
        .ok()
        .flatten()
        .map(|v| v.name)
        .unwrap_or_else(|| format!("video_id={}", video_id));
    crate::utils::notification::record_cloud_delete(&deleted_name);
    info!("已删除 video_id={} 的 {} 个云盘文件", video_id, ids.len());
    Ok(ids.len())
}

/// 上传一个已完成的视频：以每个 page.path 的绝对路径为基准，按相对 source_root
/// 的路径上传到云盘，完整保留本地目录结构（含命名模板、AI 重命名、平铺模式）。
/// 同时上传同目录的 sidecar（封面/NFO/弹幕/字幕/poster 等）。
/// 返回上传的文件数；未启用或已上传时返回 0。
pub async fn upload_video_from_source(
    conn: &DatabaseConnection,
    video: &video::Model,
    source_root: &Path,
) -> Result<usize> {
    use bili_sync_entity::page;

    // cloud_uploaded=true 不代表一定无需上传：视频被重置/删除重下后，本地会重新出现
    // 新文件而标记可能仍为 true。这里以"本地是否存在已下载文件"为准。
    if !is_enabled(conn).await? || video.deleted == 1 {
        return Ok(0);
    }
    let cloud = match client(conn).await? {
        Some(c) => c,
        None => return Ok(0),
    };
    let remote_root = get_remote_root(conn).await?;

    // 收集该视频所有 page 的媒体文件
    let pages = page::Entity::find()
        .filter(page::Column::VideoId.eq(video.id))
        .all(conn)
        .await?;
    let mut media_files: Vec<PathBuf> = Vec::new();
    for p in &pages {
        if let Some(path) = p.path.as_deref().filter(|s| !s.is_empty()) {
            let pb = PathBuf::from(path);
            if pb.is_file() {
                media_files.push(pb);
            }
        }
    }
    if media_files.is_empty() {
        debug!("[云盘] 视频「{}」无已下载文件，跳过上传", video.name);
        return Ok(0);
    }

    // 收集每个媒体文件同目录的 sidecar（字幕/弹幕/封面/NFO/poster 等）
    let mut all_files: HashSet<PathBuf> = media_files.iter().cloned().collect();
    for media in &media_files {
        if let Some(dir) = media.parent() {
            let stem = media.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let fp = entry.path();
                    if !fp.is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let is_sidecar = name.starts_with(&format!("{}.", stem))
                        || (name.starts_with(stem)
                            && (name.contains("-thumb") || name.contains("-fanart") || name.contains("-poster")))
                        || matches!(
                            name.as_str(),
                            "poster.jpg" | "folder.jpg" | "fanart.jpg" | "tvshow.nfo" | "season.nfo"
                        );
                    if is_sidecar {
                        all_files.insert(fp);
                    }
                }
            }
        }
    }

    let mut uploaded = 0usize;
    for local_file in &all_files {
        // 相对 source_root 的路径即云盘目录结构，完整保留本地层级
        let rel = local_file
            .strip_prefix(source_root)
            .unwrap_or_else(|_| Path::new(local_file.file_name().unwrap_or_default()));
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let (rel_dir, file_name) = match rel_str.rsplit_once('/') {
            Some((dir, name)) => (dir.to_string(), name.to_string()),
            None => (String::new(), rel_str.clone()),
        };
        let dir_id = ensure_remote_dir(&cloud, &remote_root, &rel_dir).await?;
        let bytes = tokio::fs::read(local_file)
            .await
            .with_context(|| format!("读取文件失败: {}", local_file.display()))?;
        let (file_id, _mode) = cloud.upload(&dir_id, &file_name, &bytes).await?;
        let remote_path = if remote_root.trim().is_empty() {
            rel_dir.clone()
        } else {
            format!("{}/{}", remote_root.trim_matches('/'), rel_dir.trim_matches('/'))
        };
        let page_id = pages
            .iter()
            .find(|p| p.path.as_deref() == Some(local_file.to_string_lossy().as_ref()))
            .map(|p| p.id);
        cloud_file_map::ActiveModel {
            video_id: Set(video.id),
            page_id: Set(page_id),
            local_path: Set(local_file.to_string_lossy().to_string()),
            remote_path: Set(remote_path),
            file_name: Set(file_name.clone()),
            remote_file_id: Set(file_id),
            provider: Set(PROVIDER.to_string()),
            created_at: Set(now_standard_string()),
            ..Default::default()
        }
        .insert(conn)
        .await?;
        uploaded += 1;
    }

    // 全部上传成功后删除本地文件与空目录（从文件所在目录往上递归清理到源根目录）
    for f in &all_files {
        if let Err(e) = tokio::fs::remove_file(f).await {
            warn!("[云盘] 删除本地文件失败: {} - {}", f.display(), e);
        }
    }
    let mut dirs: Vec<PathBuf> = all_files
        .iter()
        .filter_map(|f| f.parent().map(|p| p.to_path_buf()))
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        crate::utils::media_cleanup::cleanup_empty_dirs_upward(&dir, source_root);
    }

    // 标记已上传（保留 DB 记录防止重复下载）
    if let Some(v) = video::Entity::find_by_id(video.id).one(conn).await? {
        let mut active: bili_sync_entity::video::ActiveModel = v.into();
        active.cloud_uploaded = Set(true);
        active.update(conn).await?;
    }
    crate::utils::notification::record_cloud_upload(&video.name);
    info!(
        "[云盘] 视频「{}」上传完成（{} 文件，保留本地目录结构）",
        video.name, uploaded
    );
    Ok(uploaded)
}

// ==================== 通用本地文件 ↔ 云盘同步（不绑定视频源） ====================
// 云盘同步本质是"本地文件搬到云盘"，与是 B站/YouTube/抖音 无关。
// 每轮任务结束统一扫描所有下载根目录，未上传的文件上传后删本地。

/// 收集所有下载根目录（B站各源表 + 外源表）。
pub async fn collect_all_source_roots(conn: &DatabaseConnection) -> Result<Vec<PathBuf>> {
    use bili_sync_entity::{collection, favorite, submission, video_source, watch_later, youtube_source};
    let mut roots: HashSet<PathBuf> = HashSet::new();
    macro_rules! add_paths {
        ($entity:path, $col:ident) => {
            match <$entity as EntityTrait>::find().all(conn).await {
                Ok(rows) => {
                    for r in rows {
                        let p: String = r.$col;
                        if !p.trim().is_empty() {
                            roots.insert(PathBuf::from(p));
                        }
                    }
                }
                Err(e) => warn!("[云盘] 收集源路径失败: {}", e),
            }
        };
    }
    add_paths!(collection::Entity, path);
    add_paths!(favorite::Entity, path);
    add_paths!(submission::Entity, path);
    add_paths!(watch_later::Entity, path);
    add_paths!(video_source::Entity, path);
    add_paths!(youtube_source::Entity, path);
    Ok(roots.into_iter().collect())
}

/// 判断某个本地文件是否已上传过。
async fn is_uploaded(conn: &DatabaseConnection, path: &Path) -> Result<bool> {
    let p = path.to_string_lossy().to_string();
    Ok(cloud_file_map::Entity::find()
        .filter(cloud_file_map::Column::LocalPath.eq(p))
        .count(conn)
        .await?
        > 0)
}

/// 每轮任务结束时调用：扫描所有源根目录下的文件，未上传的上传云盘后删本地。
/// 返回 (上传文件数, 涉及视频名列表)。与视频源类型无关。
pub async fn sync_all_local_files_to_cloud(conn: &DatabaseConnection) -> Result<usize> {
    if !is_enabled(conn).await? {
        return Ok(0);
    }
    let roots = collect_all_source_roots(conn).await?;
    if roots.is_empty() {
        return Ok(0);
    }
    let cloud = match client(conn).await? {
        Some(c) => c,
        None => return Ok(0),
    };
    let remote_root = get_remote_root(conn).await?;

    // 反向同步：映射里记录了但本地文件已不存在（被任何方式删除）→ 删云盘文件。
    // 这样无论 B站/外源/手动/源侧删除，只要本地文件没了，下一轮都会同步删云盘。
    let all_maps = cloud_file_map::Entity::find().all(conn).await?;
    let mut stale_ids: Vec<String> = Vec::new();
    let mut stale_map_ids: Vec<i32> = Vec::new();
    let mut stale_dirs: HashSet<String> = HashSet::new();
    for m in &all_maps {
        // 跳过本轮通用同步占位（local_path 为空）的记录
        if m.local_path.is_empty() || m.local_path.starts_with("/") == false {
            continue;
        }
        if !std::path::Path::new(&m.local_path).exists() {
            stale_ids.push(m.remote_file_id.clone());
            stale_map_ids.push(m.id);
            stale_dirs.insert(m.remote_path.clone());
        }
    }
    if !stale_ids.is_empty() {
        if let Err(e) = cloud.remove(&stale_ids).await {
            warn!("[云盘] 清理已删本地文件的云盘副本失败: {:#}", e);
        } else {
            for id in stale_map_ids {
                let _ = cloud_file_map::Entity::delete_by_id(id).exec(conn).await;
            }
            for dir in &stale_dirs {
                let _ = cleanup_remote_empty_dirs(&cloud, dir).await;
            }
            info!("[云盘] 已同步删除 {} 个本地已不存在的云盘文件", stale_ids.len());
            crate::utils::notification::record_cloud_delete(&format!("本地已删除 {} 个", stale_ids.len()));
        }
    }

    // 递归收集所有文件（排除隐藏临时文件）
    let mut files: Vec<PathBuf> = Vec::new();
    for root in &roots {
        if root.is_dir() {
            collect_files(root, root, &mut files).await?;
        }
    }
    let mut uploaded = 0usize;
    for local_file in files {
        let path_str = local_file.to_string_lossy().to_string();
        // 跳过临时/半成品文件
        let name = local_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.')
            || name.ends_with(".tmp_video")
            || name.ends_with(".tmp_audio")
            || name.ends_with(".resume")
            || name.ends_with(".download")
        {
            continue;
        }
        if is_uploaded(conn, &local_file).await? {
            continue;
        }
        // 相对哪个根目录
        let root = roots
            .iter()
            .find(|r| local_file.starts_with(r))
            .cloned()
            .unwrap_or_else(|| local_file.parent().unwrap_or(&local_file).to_path_buf());
        let rel = local_file.strip_prefix(&root).unwrap_or(&local_file);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let (rel_dir, file_name) = match rel_str.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), rel_str.clone()),
        };
        let dir_id = ensure_remote_dir(&cloud, &remote_root, &rel_dir).await?;
        let bytes = match tokio::fs::read(&local_file).await {
            Ok(b) => b,
            Err(e) => {
                warn!("[云盘] 读取文件失败 {}: {}", path_str, e);
                continue;
            }
        };
        let (file_id, _mode) = match cloud.upload(&dir_id, &file_name, &bytes).await {
            Ok(v) => v,
            Err(e) => {
                warn!("[云盘] 上传失败 {}: {:#}", path_str, e);
                continue;
            }
        };
        let remote_path = if remote_root.trim().is_empty() {
            rel_dir.clone()
        } else {
            format!("{}/{}", remote_root.trim_matches('/'), rel_dir.trim_matches('/'))
        };
        cloud_file_map::ActiveModel {
            video_id: Set(0), // 通用同步不绑定 video，用 local_path 唯一标识
            page_id: Set(None),
            local_path: Set(path_str.clone()),
            remote_path: Set(remote_path),
            file_name: Set(file_name),
            remote_file_id: Set(file_id),
            provider: Set(PROVIDER.to_string()),
            created_at: Set(now_standard_string()),
            ..Default::default()
        }
        .insert(conn)
        .await?;
        // 上传成功后删本地文件
        if let Err(e) = tokio::fs::remove_file(&local_file).await {
            warn!("[云盘] 删除本地文件失败 {}: {}", path_str, e);
        }
        uploaded += 1;
        info!("[云盘] 已上传并清理本地: {}", path_str);
    }
    // 清理所有源根目录下的空目录
    for root in &roots {
        crate::utils::media_cleanup::cleanup_all_empty_dirs_under(root);
    }
    if uploaded > 0 {
        crate::utils::notification::record_cloud_upload(&format!("本地文件 {} 个", uploaded));
    }
    Ok(uploaded)
}

/// 按本地文件路径删除云盘文件（通用，适用于 B站和外源）。
/// 返回删除的云盘文件数。
pub async fn delete_cloud_files_by_local_paths(
    conn: &DatabaseConnection,
    local_paths: &[std::path::PathBuf],
) -> Result<usize> {
    if local_paths.is_empty() || !is_enabled(conn).await? {
        return Ok(0);
    }
    let cloud = match client(conn).await? {
        Some(c) => c,
        None => return Ok(0),
    };
    let mut ids = Vec::new();
    let mut map_ids = Vec::new();
    let mut dirs = HashSet::new();
    for p in local_paths {
        let ps = p.to_string_lossy().to_string();
        let maps = cloud_file_map::Entity::find()
            .filter(cloud_file_map::Column::LocalPath.eq(ps))
            .all(conn)
            .await?;
        for m in maps {
            ids.push(m.remote_file_id.clone());
            map_ids.push(m.id);
            dirs.insert(m.remote_path.clone());
        }
    }
    if ids.is_empty() {
        return Ok(0);
    }
    cloud.remove(&ids).await?;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    for id in map_ids {
        let _ = cloud_file_map::Entity::delete_by_id(id).exec(conn).await;
    }
    for dir in dirs {
        let _ = cleanup_remote_empty_dirs(&cloud, &dir).await;
    }
    crate::utils::notification::record_cloud_delete(&format!("本地文件 {} 个", ids.len()));
    Ok(ids.len())
}
