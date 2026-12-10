//! B 站视频源"源侧移除 → 本地同步删除"逻辑。
//!
//! 仅在视频源开启「扫描已删除视频」时启用：此时各 B 站源都会全量枚举，
//! "没出现在本次扫描里"才等价于"源里已经没有了"。关闭该功能时完全不介入，
//! 避免增量扫描窗口外的正常视频被误判为已删除。

use std::collections::HashSet;

use anyhow::Result;
use bili_sync_entity::video;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use tracing::{info, warn};

use crate::adapter::{VideoSource, VideoSourceEnum};
use crate::bilibili::VideoInfo;

/// 一次全量扫描中"在源里出现过"的视频标识集合。
#[derive(Default)]
pub struct SeenVideos {
    /// 普通视频用 bvid 标识。
    bvids: HashSet<String>,
    /// 剧集型（番剧/课程/漫画）用 ep_id 标识，bvid 可能重复或为占位值。
    ep_ids: HashSet<String>,
    /// 本轮是否完整扫描（未取消、未中断）。只有完整扫描才允许据此删本地。
    complete: bool,
}

impl SeenVideos {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一个本次扫描见到的视频。
    pub fn observe(&mut self, info: &VideoInfo) {
        match info {
            VideoInfo::Bangumi { ep_id, .. } | VideoInfo::Pugv { ep_id, .. } | VideoInfo::Manga { ep_id, .. } => {
                self.ep_ids.insert(ep_id.clone());
            }
            _ => {
                let bvid = match info {
                    VideoInfo::Submission { bvid, .. } => bvid,
                    VideoInfo::Dynamic { bvid, .. } => bvid,
                    VideoInfo::Detail { bvid, .. } => bvid,
                    VideoInfo::Favorite { bvid, .. } => bvid,
                    VideoInfo::WatchLater { bvid, .. } => bvid,
                    VideoInfo::Collection { bvid, .. } => bvid,
                    _ => return,
                };
                self.bvids.insert(bvid.clone());
            }
        }
    }

    pub fn mark_complete(&mut self) {
        self.complete = true;
    }

    fn contains(&self, model: &video::Model) -> bool {
        use bili_sync_entity::is_episode_source_type;
        if is_episode_source_type(model.source_type) || model.ep_id.is_some() {
            model
                .ep_id
                .as_deref()
                .map(|ep| self.ep_ids.contains(ep))
                .unwrap_or(false)
        } else {
            self.bvids.contains(&model.bvid)
        }
    }
}

/// 判断某个源当前是否可以安全地执行"源侧删除同步"。
///
/// 必须同时满足：
/// - 源开启了「扫描已删除视频」（此时 favorite/submission 的 should_take 才会恒 true、
///   走全量枚举）；
/// - 源类型能在本轮完整枚举列表。番剧 / 课程 / 漫画的流受 `latest_row_at`
///   增量过滤且优先读缓存，无法保证"没见到 == 源里没有"，因此排除，避免误删。
pub fn sync_delete_enabled(video_source: &VideoSourceEnum) -> bool {
    if !video_source.scan_deleted_videos() {
        return false;
    }
    match video_source {
        VideoSourceEnum::WatchLater(_)
        | VideoSourceEnum::Collection(_)
        | VideoSourceEnum::Favorite(_)
        | VideoSourceEnum::Submission(_) => true,
        // 剧集型源受增量/缓存影响，不能可靠判定"从源移除"，跳过同步删除。
        VideoSourceEnum::BangumiSource(_) | VideoSourceEnum::PugvSource(_) | VideoSourceEnum::MangaSource(_) => false,
    }
}

/// 扫描完成后，删除"源里已不存在"的本地视频。
///
/// 复用 `delete_video_internal`（删本地文件 + 软删标记），随后把 video 记录物理删除，
/// 实现用户要求的"硬删除、彻底清除、不可恢复"。
///
/// 安全约束：
/// - 必须是完整扫描（未被取消/中断）；
/// - 本次必须见到至少 1 个视频（空列表/接口异常返回空一律跳过）；
/// - 只处理该源下 `deleted = 0` 的记录；
/// - 删除走单条事务串行，避免与扫描/下载并发冲突。
pub async fn sync_delete_missing_videos(
    video_source: &VideoSourceEnum,
    seen: &SeenVideos,
    connection: &DatabaseConnection,
) -> Result<usize> {
    if !sync_delete_enabled(video_source) {
        return Ok(0);
    }
    if !seen.complete {
        info!(
            "{}「{}」本轮扫描未完成，跳过源侧删除同步",
            video_source.source_type_display(),
            video_source.source_name_display()
        );
        return Ok(0);
    }
    if seen.bvids.is_empty() && seen.ep_ids.is_empty() {
        warn!(
            "{}「{}」本轮扫描到空列表，为防误删跳过源侧删除同步",
            video_source.source_type_display(),
            video_source.source_name_display()
        );
        return Ok(0);
    }

    let all: Vec<video::Model> = video::Entity::find()
        .filter(video_source.filter_expr())
        .filter(video::Column::Deleted.eq(0))
        .all(connection)
        .await?;

    let mut to_delete = Vec::new();
    for model in all {
        if !seen.contains(&model) {
            to_delete.push(model);
        }
    }

    if to_delete.is_empty() {
        return Ok(0);
    }

    let mut deleted = 0usize;
    for model in &to_delete {
        // 先走已有的软删除：删本地文件（含字幕/NFO/封面 sidecar）+ 清空 page + 标记 deleted=1
        if let Err(e) = crate::task::delete_video_internal(std::sync::Arc::new(connection.clone()), model.id).await {
            warn!(
                "源侧删除同步：删除本地文件失败: {}（{}）: {:#}",
                model.name, model.bvid, e
            );
            continue;
        }
        // 再物理删除 video 记录，实现不可恢复的硬删除
        if let Err(e) = video::Entity::delete_by_id(model.id).exec(connection).await {
            warn!("源侧删除同步：物理删除 video 记录失败: video_id={}: {:#}", model.id, e);
            continue;
        }
        deleted += 1;
        info!("源侧已移除，同步硬删除本地视频: {}（{}）", model.name, model.bvid);
    }

    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn watch_later(bvid: &str) -> VideoInfo {
        serde_json::from_value(json!({
            "title": "测试视频",
            "bvid": bvid,
            "desc": "",
            "pic": "",
            "upper": { "mid": 1, "name": "UP", "face": "" },
            "ctime": 1620000000,
            "add_at": 1620000000,
            "pubdate": 1620000000,
            "duration": 100,
            "state": 0
        }))
        .expect("应解析为 WatchLater")
    }

    fn bangumi(ep_id: &str) -> VideoInfo {
        VideoInfo::Bangumi {
            title: "测试番剧".to_string(),
            season_id: "1".to_string(),
            ep_id: ep_id.to_string(),
            bvid: "BVshared".to_string(),
            cid: "1".to_string(),
            cover: String::new(),
            intro: String::new(),
            pubtime: chrono::DateTime::from_timestamp(1_620_000_000, 0).unwrap(),
            duration: Some(100),
            show_title: None,
            season_number: None,
            episode_number: None,
            share_copy: None,
            show_season_type: None,
            actors: None,
        }
    }

    #[test]
    fn observes_bvid_for_normal_videos() {
        let mut seen = SeenVideos::new();
        seen.observe(&watch_later("BV1"));
        seen.observe(&watch_later("BV2"));
        assert_eq!(seen.bvids.len(), 2);
        assert!(seen.bvids.contains("BV1"));
        assert!(seen.ep_ids.is_empty());
    }

    #[test]
    fn observes_ep_id_for_episode_videos() {
        let mut seen = SeenVideos::new();
        seen.observe(&bangumi("ep111"));
        seen.observe(&bangumi("ep222"));
        assert_eq!(seen.ep_ids.len(), 2);
        assert!(seen.ep_ids.contains("ep111"));
        assert!(seen.bvids.is_empty(), "剧集型不应写入 bvid 集合");
    }

    #[test]
    fn incomplete_scan_is_not_marked_complete() {
        let seen = SeenVideos::new();
        assert!(!seen.complete, "新建的 seen 必须默认未完成，防止中断扫描误删");
    }
}
