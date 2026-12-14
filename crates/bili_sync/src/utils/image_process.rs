//! 图片处理辅助：从横版 fanart 生成竖版 poster（横向压扁，不裁切，保留全部内容）。

use std::path::Path;

use anyhow::{Context, Result};
use image::imageops::FilterType;
use image::GenericImageView;

/// 从横版图片生成竖版 poster（比例 2:3）。
///
/// 策略：不裁切、不丢内容，直接把图片缩放成 2:3 的目标尺寸。
/// 例如 1920x1080 → 1080x1620（宽度不变、高度拉伸到 1.5 倍），
/// 或更合理：目标宽度 = round(高度 * 2/3)，高度保持原值 → 竖版。
/// 这样横向被"压扁"，画面内容完整保留但会变瘦长。
pub fn generate_poster_from_fanart(fanart_path: &Path, poster_path: &Path) -> Result<bool> {
    if !fanart_path.exists() {
        return Ok(false);
    }
    let img = image::open(fanart_path).with_context(|| format!("读取 fanart 失败: {}", fanart_path.display()))?;
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return Ok(false);
    }

    // 竖版 2:3：保持高度，宽度压到 height*2/3；若原图本就是竖版则跳过
    if width <= height {
        // 已经是竖版/方形，直接复制即可
        std::fs::copy(fanart_path, poster_path)
            .with_context(|| format!("复制竖版图片失败: {}", poster_path.display()))?;
        return Ok(true);
    }

    let target_w = ((height as f64) * 2.0 / 3.0).round().max(1.0) as u32;
    let target_h = height;
    let resized = img.resize_exact(target_w, target_h, FilterType::Lanczos3);
    ensure_parent(poster_path)?;
    resized
        .save(poster_path)
        .with_context(|| format!("保存 poster 失败: {}", poster_path.display()))?;
    Ok(true)
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).with_context(|| format!("创建目录失败: {}", parent.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn generates_poster_from_landscape() {
        let dir = std::env::temp_dir().join(format!("bili-poster-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let fanart = dir.join("fanart.jpg");
        let poster = dir.join("poster.jpg");
        let img = RgbImage::from_fn(300, 100, |_x, _y| Rgb([255, 0, 0]));
        img.save(&fanart).unwrap();

        assert!(generate_poster_from_fanart(&fanart, &poster).unwrap());
        let out = image::open(&poster).unwrap();
        let (w, h) = out.dimensions();
        assert_eq!(h, 100);
        assert_eq!(w, 67); // round(100*2/3) = 67
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_fanart_returns_false() {
        let dir = std::env::temp_dir().join(format!("bili-poster-missing-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        assert!(!generate_poster_from_fanart(&dir.join("none.jpg"), &dir.join("poster.jpg")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
