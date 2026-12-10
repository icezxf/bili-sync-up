//! 删除视频时的附属文件清理辅助函数。

use std::path::Path;

use tokio::fs;
use tracing::{debug, warn};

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
