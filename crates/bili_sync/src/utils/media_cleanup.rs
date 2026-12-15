//! 删除视频时的附属文件清理辅助函数。

use std::path::Path;

use tokio::fs;
use tracing::{debug, warn};

/// 从起始目录往上递归删除空目录，直到（但不含）stop_at 源根目录。
/// 用于云盘模式上传后/删除视频后清理残留的空文件夹（含 Season 子目录、UP主目录等）。
pub fn cleanup_empty_dirs_upward(start: &Path, stop_at: &Path) -> usize {
    use std::fs as sfs;
    let mut removed = 0usize;
    let stop = normalize(stop_at);
    if stop.is_empty() {
        return 0;
    }
    let mut current = Some(start);
    while let Some(dir) = current {
        let dir_norm = normalize(dir);
        if dir_norm.is_empty() || dir_norm == stop {
            break;
        }
        // 不清理源根目录之外的路径
        if !dir.starts_with(stop_at) {
            break;
        }
        // 尝试删除：非空目录 remove_dir 会失败，此时停止向上
        match sfs::remove_dir(dir) {
            Ok(_) => {
                debug!("已清理空目录: {}", dir.display());
                removed += 1;
                current = dir.parent();
            }
            Err(_) => break, // 非空或不存在，停止
        }
    }
    removed
}

/// 递归删除 root 下所有空目录（自底向上），但保留 root 本身。
/// 用于删除视频后兜底清理所有残留空目录（云盘模式本地文件已删除，目录结构可能散落）。
pub fn cleanup_all_empty_dirs_under(root: &Path) -> usize {
    use std::fs as sfs;
    fn visit(dir: &Path, root: &Path, removed: &mut usize) {
        let Ok(entries) = sfs::read_dir(dir) else { return };
        let mut subdirs = Vec::new();
        for e in entries.flatten() {
            if e.path().is_dir() {
                subdirs.push(e.path());
            }
        }
        for sub in subdirs {
            visit(&sub, root, removed);
        }
        // 自底向上：子目录处理完后删当前目录（非空会失败，忽略）
        if dir != root {
            if let Ok(mut entries) = sfs::read_dir(dir) {
                if entries.next().is_none() {
                    if sfs::remove_dir(dir).is_ok() {
                        *removed += 1;
                        debug!("已清理空目录: {}", dir.display());
                    }
                }
            }
        }
    }
    let mut removed = 0usize;
    if root.is_dir() {
        visit(root, root, &mut removed);
    }
    removed
}

fn normalize(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

/// 删除视频目录里属于某个视频的字幕/弹幕 sidecar 文件。
///
/// B 站字幕按 `基名.语言[.ai|.bilingual].srt` 命名，人工轨 / AI 轨 / 双语轨会
/// 生成 `xxx.zh-CN.srt`、`xxx.zh-CN.ai.srt`、`xxx.en.srt` 等多个文件。删除视频
/// 时仅靠精确的 `xxx.srt` 匹配会漏掉所有这些带语言后缀的字幕，导致文件残留、
/// 视频目录无法清空。
///
/// 这里按 `基名.` 前缀 + `srt`/`ass` 扩展名扫描删除，既覆盖全部字幕/弹幕 sidecar，
/// 又不会误伤同目录下的其它视频（前缀带 `.` 边界，例如 `video` 不会匹配 `video2.srt`）。
pub async fn delete_subtitle_sidecars(parent_dir: &Path, file_stem: &str) -> usize {
    let prefix = format!("{}.", file_stem);
    let mut deleted = 0usize;
    let Ok(mut entries) = fs::read_dir(parent_dir).await else {
        return 0;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let is_sidecar = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "srt" | "ass" | "xml"))
            .unwrap_or(false);
        if !is_sidecar {
            continue;
        }
        match fs::remove_file(&path).await {
            Ok(_) => {
                debug!("已删除字幕/弹幕文件: {:?}", path);
                deleted += 1;
            }
            Err(e) => warn!("删除字幕/弹幕文件失败: {:?} - {}", path, e),
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("bili-sync-media-cleanup-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(dir: &std::path::Path, name: &str) {
        fs::write(dir.join(name), b"test").unwrap();
    }

    #[tokio::test]
    async fn deletes_all_subtitle_variants() {
        let dir = temp_dir("variants");
        // 该视频的各种字幕/弹幕 sidecar
        for name in [
            "video.srt",
            "video.zh-CN.srt",
            "video.zh-CN.ai.srt",
            "video.en.srt",
            "video.zh-CN.bilingual.srt",
            "video.zh-CN.default.ass",
            "video.ass",
            "video.xml",
            "video.EN.SRT", // 扩展名大小写不敏感
        ] {
            touch(&dir, name);
        }
        let deleted = delete_subtitle_sidecars(&dir, "video").await;
        assert_eq!(deleted, 9, "所有字幕变体都应被删除");
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(left.is_empty(), "不应有残留: {:?}", left);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn does_not_delete_other_videos_or_media() {
        let dir = temp_dir("boundary");
        // 目标视频的字幕
        touch(&dir, "video.zh-CN.ai.srt");
        // 另一个视频（前缀相同但带数字后缀）——不能误删
        touch(&dir, "video2.zh-CN.srt");
        // 视频本体和其它文件——不能删
        touch(&dir, "video.mp4");
        touch(&dir, "video.nfo");
        touch(&dir, "video-thumb.jpg");
        // 另一个不同基名的字幕
        touch(&dir, "other.en.srt");

        let deleted = delete_subtitle_sidecars(&dir, "video").await;
        assert_eq!(deleted, 1, "只应删除目标视频的字幕");
        assert!(dir.join("video.zh-CN.ai.srt").exists() == false);
        assert!(dir.join("video2.zh-CN.srt").exists());
        assert!(dir.join("video.mp4").exists());
        assert!(dir.join("video.nfo").exists());
        assert!(dir.join("video-thumb.jpg").exists());
        assert!(dir.join("other.en.srt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_dir_returns_zero() {
        let dir = std::env::temp_dir().join("bili-sync-media-cleanup-nonexistent");
        let _ = fs::remove_dir_all(&dir);
        let deleted = delete_subtitle_sidecars(&dir, "video").await;
        assert_eq!(deleted, 0);
    }
}
