// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026- Neutron3529 with Qwen4-35B-A3B
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your
// option) any later version. See the LICENSE file for the full text.

//! capture.rs —— capture_10 / capture_all / capture_select 命令的辅助逻辑
//! （主人裁定 2026-12-12：分辨率自动连接规则 + 多连接截图命令）。
//!
//! 职责：
//! - 分辨率排序（capture_10 按 area 降序取最大的 10 个连接；capture_all 全取）；
//! - pooling 块大小决策（截图分辨率 vs 屏幕分辨率，各方向向上取整）；
//! - average pooling 压缩（m*n 像素块平均，不是隔 n 像素 sample——sample
//!   pooling 会失真，主人裁定用 average）；
//! - PNG 编码保存（png crate，RGB 行主序 width*height*3）；
//! - 无法 pooling（块大小 <= 1，截图 <= 屏幕）：直接保存原图 png（主人
//!   2026-12-12 修正：旧行为写 `$pid.$fd.err` 不生成 png，验收/日常需要看
//!   小截图内容；save_err 保留用于 cleanup_captures 清理旧 .err 文件）；
//! - capture_select 清理运行文件夹的 `$pid.*.png` + `$pid.*.err`。
//!
//! 纯函数（排序 / 块大小 / average pooling / 清理）抽出来便于单元测试；
//! IO 函数（save_png / save_err / cleanup_captures）薄封装。

use std::path::Path;

use crate::proxy::types::CapturedFrame;

/// RGB 每像素字节数（行主序紧凑布局；见模块注释「RGB 行主序 width*height*3」）。
/// pub(crate)：control/mod.rs 的 stride 计算（CapturedFrame.stride）与 blend_pixel
/// 复用同一常量，避免魔数 3 多处重复定义。
pub(crate) const BYTES_PER_PIXEL: usize = 3;

/// 分辨率 area（i64 防溢出；None = 未渲染/无 attached buffer，视为 0）。
///
/// capture_10/capture_all 排序依据 + 分辨率自动规则比较依据。
pub fn resolution_area(res: Option<(u32, u32)>) -> i64 {
    res.map(|(w, h)| i64::from(w) * i64::from(h)).unwrap_or(0)
}

/// pooling 块大小（m, n）：截图分辨率大于屏幕分辨率（任一边）时返回各方向
/// ceil(截图/屏幕) 的块大小（向上取整）；否则 None（无法 pooling / 无需压缩）。
///
/// 规则（主人裁定）：
/// - m = ceil(截图宽 / 屏幕宽)，n = ceil(截图高 / 屏幕高)（各方向独立向上取整，
///   宽或高大于屏幕时对应方向块 >= 2）；
/// - 块大小 <= 1（截图 <= 屏幕）：无法 pooling（1x1 块平均 = 原像素，无压缩
///   意义）→ None，调用方直接保存原图 png（主人 2026-12-12 修正，旧行为写
///   err 不生成 png）；
/// - screen = None（probe 不可用，如 wayland-only 无 upstream 探测）→ None，
///   调用方跳过 pooling 判断直接保存原图（设计决策，见报告）。
pub fn pooling_block_size(
    frame: &CapturedFrame,
    screen: Option<(u32, u32)>,
) -> Option<(usize, usize)> {
    let (sw, sh) = (u64::from(frame.width), u64::from(frame.height));
    let (dw, dh) = screen?;
    let (dw, dh) = (u64::from(dw), u64::from(dh));
    if dw == 0 || dh == 0 {
        return None;
    }
    // 各方向向上取整块大小：ceil(a/b) = (a + b - 1) / b。
    let m = (sw + dw - 1) / dw;
    let n = (sh + dh - 1) / dh;
    // 块大小 <= 1（两个方向都 <= 1，即截图 <= 屏幕）：无法 pooling。
    if m <= 1 && n <= 1 {
        return None;
    }
    Some((m as usize, n as usize))
}

/// average pooling：m*n 像素块平均（块内 RGB 三通道各自求均值）。
///
/// 输出尺寸 = (ceil(w/m), ceil(h/n))；边缘不足整块的块按实际像素数平均
/// （不补零，避免边缘变暗）。m/n 为 1 的方向原样保留（宽/高单方向压缩）。
pub fn average_pool(frame: &CapturedFrame, m: usize, n: usize) -> CapturedFrame {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let m = m.max(1);
    let n = n.max(1);
    let ow = w.div_ceil(m);
    let oh = h.div_ceil(n);
    let mut rgb = vec![0u8; ow * oh * BYTES_PER_PIXEL];
    for oy in 0..oh {
        let y0 = oy * n;
        let y1 = (y0 + n).min(h);
        for ox in 0..ow {
            let x0 = ox * m;
            let x1 = (x0 + m).min(w);
            let mut sr = 0u64;
            let mut sg = 0u64;
            let mut sb = 0u64;
            let mut cnt = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * w + x) * BYTES_PER_PIXEL;
                    sr += frame.rgb[p] as u64;
                    sg += frame.rgb[p + 1] as u64;
                    sb += frame.rgb[p + 2] as u64;
                    cnt += 1;
                }
            }
            let q = (oy * ow + ox) * BYTES_PER_PIXEL;
            if cnt > 0 {
                rgb[q] = (sr / cnt) as u8;
                rgb[q + 1] = (sg / cnt) as u8;
                rgb[q + 2] = (sb / cnt) as u8;
            }
        }
    }
    CapturedFrame {
        width: ow as u32,
        height: oh as u32,
        rgb,
        // pooling 后无 shm padding：stride = 宽 * 3（行主序紧凑）。
        stride: (ow * BYTES_PER_PIXEL) as u32,
    }
}

/// 按分辨率（area）降序排序连接列表，取前 limit 个。
///
/// capture_10：limit = 10（链接多于 10 个只截分辨率最大的 10 个）；
/// capture_all：limit = usize::MAX（全部截图）。
/// 返回被选中连接的 payload（调用方传入 Arc<AppConn> 等）。
pub fn select_top_connections<T>(mut entries: Vec<(i64, T)>, limit: usize) -> Vec<T> {
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.into_iter().take(limit).map(|(_, t)| t).collect()
}

/// 保存 PNG（RGB 行主序 width*height*3，png crate 编码；无 shm padding——
/// pool 后的 CapturedFrame.rgb 就是紧凑行主序）。
pub fn save_png(path: &Path, frame: &CapturedFrame) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(path)?;
    let mut encoder =
        png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&frame.rgb)?;
    writer.finish()?;
    Ok(())
}

/// 保存 err 文件（无法 pooling / 块大小 <= 1）：写截图分辨率（"WxH" 一行），
/// 不生成 png（主人裁定：无法 pooling 时只记录分辨率供用户区分连接）。
pub fn save_err(path: &Path, frame: &CapturedFrame) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{}x{}\n", frame.width, frame.height))
}

/// 清理运行文件夹的 `$pid.*.png` + `$pid.*.err`（capture_select 手工选定后
/// 清理截图；目录不存在/无匹配文件幂等不报错）。
pub fn cleanup_captures(dir: &Path, pid: u32) -> std::io::Result<()> {
    let prefix = format!("{pid}.");
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix)
            && (name.ends_with(".png") || name.ends_with(".err"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造测试帧（w x h，每像素 RGB 固定值）。
    fn frame(w: u32, h: u32, fill: [u8; 3]) -> CapturedFrame {
        CapturedFrame {
            width: w,
            height: h,
            rgb: vec![0u8; (w * h * 3) as usize],
            stride: w * 3,
        }
        .with_fill(fill)
    }

    impl CapturedFrame {
        fn with_fill(mut self, fill: [u8; 3]) -> Self {
            for px in self.rgb.chunks_exact_mut(3) {
                px.copy_from_slice(&fill);
            }
            self
        }
    }

    /// 分辨率 area：正常尺寸 / None 视为 0 / 大尺寸不溢出（i64）。
    #[test]
    fn resolution_area_basic() {
        assert_eq!(resolution_area(Some((1920, 1080))), 1920 * 1080);
        assert_eq!(resolution_area(None), 0);
        // u32 大尺寸：area 用 i64 计算不溢出。
        assert_eq!(resolution_area(Some((65535, 65535))), 65535i64 * 65535);
    }

    /// pooling_block_size：截图大于屏幕（各方向向上取整块大小）。
    #[test]
    fn pooling_block_size_larger_than_screen() {
        // 3840x2160 vs 1920x1080：m = 2, n = 2。
        let f = frame(3840, 2160, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((1920, 1080))), Some((2, 2)));
        // 2560x1600 vs 1920x1080：m = ceil(1.333) = 2, n = ceil(1.481) = 2。
        let f = frame(2560, 1600, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((1920, 1080))), Some((2, 2)));
        // 单方向大于屏幕：宽 2 块、高 1 块（高不压缩）。
        let f = frame(3840, 1080, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((1920, 1080))), Some((2, 1)));
        // 单方向大于屏幕：宽 1 块、高 2 块。
        let f = frame(1920, 2160, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((1920, 1080))), Some((1, 2)));
    }

    /// pooling_block_size：截图 <= 屏幕（块大小 <= 1）→ None（无法 pooling）。
    #[test]
    fn pooling_block_size_not_larger_than_screen() {
        // 等于屏幕：ceil(1) = 1 → None。
        let f = frame(1920, 1080, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((1920, 1080))), None);
        // 小于屏幕 → None。
        let f = frame(800, 600, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((1920, 1080))), None);
        // 屏幕 None（probe 不可用）→ None（跳过 pooling 判断）。
        let f = frame(3840, 2160, [0; 3]);
        assert_eq!(pooling_block_size(&f, None), None);
        // 屏幕 0 尺寸（防御）→ None。
        let f = frame(3840, 2160, [0; 3]);
        assert_eq!(pooling_block_size(&f, Some((0, 0))), None);
    }

    /// average_pool：2x2 块平均（每像素不同值验证均值）。
    #[test]
    fn average_pool_2x2_blocks() {
        // 4x2 帧，块 2x1：每 2 像素平均。
        let mut f = frame(4, 2, [0; 3]);
        // 第 0 行：R 通道 0,10,20,30；G/B 通道设 0 简化验证。
        for (i, v) in [0u8, 10, 20, 30].iter().enumerate() {
            f.rgb[i * 3] = *v;
        }
        let pooled = average_pool(&f, 2, 1);
        assert_eq!(pooled.width, 2);
        assert_eq!(pooled.height, 2);
        // 块 0：mean(0, 10) = 5；块 1：mean(20, 30) = 25。
        assert_eq!(pooled.rgb[0], 5);
        assert_eq!(pooled.rgb[3], 25);
        // 第 1 行同理（默认 0 填充 → 0）。
        assert_eq!(pooled.rgb[6], 0);
    }

    /// average_pool：奇数尺寸边缘块按实际像素数平均（不补零）。
    #[test]
    fn average_pool_odd_edge_blocks() {
        // 3x1 帧，块 2x1：输出 ceil(3/2) = 2；第 2 块只有 1 像素（不补零）。
        let mut f = frame(3, 1, [0; 3]);
        f.rgb[0] = 10; // 像素 0 R
        f.rgb[3] = 20; // 像素 1 R
        f.rgb[6] = 40; // 像素 2 R
        let pooled = average_pool(&f, 2, 1);
        assert_eq!(pooled.width, 2);
        assert_eq!(pooled.rgb[0], 15); // mean(10, 20)
        assert_eq!(pooled.rgb[3], 40); // 单像素块，无补零
    }

    /// average_pool：块 >= 帧尺寸（整帧 1 块，全帧平均）。
    #[test]
    fn average_pool_block_covers_frame() {
        let mut f = frame(2, 2, [0; 3]);
        f.rgb[0] = 100; // (0,0) R
        f.rgb[3] = 0; // (1,0)
        f.rgb[6] = 0; // (0,1)
        f.rgb[9] = 0; // (1,1)
        let pooled = average_pool(&f, 4, 4);
        assert_eq!(pooled.width, 1);
        assert_eq!(pooled.height, 1);
        assert_eq!(pooled.rgb[0], 25); // mean(100, 0, 0, 0)
    }

    /// select_top_connections：降序排序 + 取前 limit；limit 超界全取。
    #[test]
    fn select_top_connections_sorts_and_limits() {
        let entries = vec![
            (100i64, "a"),
            (300, "b"),
            (200, "c"),
            (0, "d"),
        ];
        assert_eq!(select_top_connections(entries.clone(), 2), vec!["b", "c"]);
        assert_eq!(select_top_connections(entries.clone(), 10), vec!["b", "c", "a", "d"]);
        assert_eq!(select_top_connections(entries, 0), Vec::<&str>::new());
    }

    /// 独立临时目录（测试并行跑，按 tag 区分避免互踩）。
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("automate-capture-test-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// save_png：写出 PNG 文件（签名 + 尺寸可解码验证）。
    #[test]
    fn save_png_writes_valid_png() {
        let dir = tmp_dir("png");
        let path = dir.join("123.45.png");
        let f = frame(2, 2, [1, 2, 3]);
        save_png(&path, &f).unwrap();
        // PNG 签名。
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR 尺寸（第 16-23 字节 = width(4) + height(4)）。
        let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        assert_eq!((w, h), (2, 2));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// save_err：写截图分辨率一行；save_png 不生成。
    #[test]
    fn save_err_writes_resolution() {
        let dir = tmp_dir("err");
        let path = dir.join("123.45.err");
        let f = frame(800, 600, [0; 3]);
        save_err(&path, &f).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "800x600\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// cleanup_captures：删 $pid.*.png + $pid.*.err；不碰其他 pid / 其他后缀。
    #[test]
    fn cleanup_captures_removes_pid_files() {
        let dir = tmp_dir("cleanup");
        std::fs::write(dir.join("123.1.png"), "x").unwrap();
        std::fs::write(dir.join("123.2.png"), "x").unwrap();
        std::fs::write(dir.join("123.3.err"), "x").unwrap();
        std::fs::write(dir.join("124.1.png"), "x").unwrap(); // 其他 pid 不删
        std::fs::write(dir.join("123.log"), "x").unwrap(); // 其他后缀不删
        cleanup_captures(&dir, 123).unwrap();
        assert!(!dir.join("123.1.png").exists());
        assert!(!dir.join("123.2.png").exists());
        assert!(!dir.join("123.3.err").exists());
        assert!(dir.join("124.1.png").exists());
        assert!(dir.join("123.log").exists());
        // 幂等：目录不存在也不报错。
        cleanup_captures(&dir.join("nope"), 123).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
