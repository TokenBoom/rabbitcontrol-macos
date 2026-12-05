//! 纯 Rust 右下角品牌角标图标合成器（无 AppKit 主线程依赖，100% 跨线程可测）。
//!
//! 将远端应用 `128x128` / `256x256` PNG 合成 `512x512 (@2x)` Dock 图标，并在**右下角**叠加
//! 带柔和白色描边与投影的 RabbitControl 品牌角标，严格避开 macOS 右上角系统未读红点区域。
//!
//! 构图与避让比例参考自 MIT 协议项目 OpenUU (`IconCompositor.swift`, `Copyright (c) 2026 onekb`)。

#![deny(unsafe_code)]

use std::io::Cursor;
use std::path::{Path, PathBuf};

use base64::Engine as _;

/// 合成输出的 Dock 图标物理边长（512×512 对应 256×256pt `@2x` Retina）。
pub const COMPOSITED_ICON_SIZE: u32 = 512;

/// 远端基础图标在 512×512 画布中的内边距（等价 256pt 画布的 8pt 边距）。
const BASE_INSET: f32 = 16.0;

/// 品牌角标占画布的比例（38%，约 196×196 物理像素）。
const BADGE_RATIO: f32 = 0.38;

/// 品牌角标距右下角画布边缘的间距（等价 256pt 画布的 8pt 边距）。
const BADGE_MARGIN: f32 = 16.0;

/// 白色描边向外扩展的物理像素厚度（等价 256pt 画布的 3pt）。
const WHITE_RIM_EXPAND: f32 = 6.0;

/// 纯内存 RGBA 像素缓冲（行优先，8-bit 通道，直通非预乘 alpha）。
struct RgbaImage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl RgbaImage {
    fn new_transparent(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    #[inline]
    fn get_pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ]
    }

    #[inline]
    fn blend_over(&mut self, x: u32, y: u32, src: [f32; 4]) {
        if x >= self.width || y >= self.height || src[3] <= 0.0001 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let sa = src[3].clamp(0.0, 1.0);
        let da = f32::from(self.pixels[idx + 3]) / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0001 {
            return;
        }
        let dr = f32::from(self.pixels[idx]) / 255.0;
        let dg = f32::from(self.pixels[idx + 1]) / 255.0;
        let db = f32::from(self.pixels[idx + 2]) / 255.0;
        let out_r = (src[0] * sa + dr * da * (1.0 - sa)) / out_a;
        let out_g = (src[1] * sa + dg * da * (1.0 - sa)) / out_a;
        let out_b = (src[2] * sa + db * da * (1.0 - sa)) / out_a;
        self.pixels[idx] = (out_r.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.pixels[idx + 1] = (out_g.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.pixels[idx + 2] = (out_b.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.pixels[idx + 3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
    }

    fn sample_bilinear(&self, u: f32, v: f32) -> [f32; 4] {
        let fx = (u * (self.width.saturating_sub(1) as f32)).clamp(0.0, (self.width - 1) as f32);
        let fy = (v * (self.height.saturating_sub(1) as f32)).clamp(0.0, (self.height - 1) as f32);
        let x0 = fx.floor() as u32;
        let y0 = fy.floor() as u32;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let tx = fx - (x0 as f32);
        let ty = fy - (y0 as f32);

        let p00 = self.get_pixel(x0, y0);
        let p10 = self.get_pixel(x1, y0);
        let p01 = self.get_pixel(x0, y1);
        let p11 = self.get_pixel(x1, y1);

        // 预乘插值避免透明边缘产生黑边。
        let mut out = [0.0f32; 4];
        let weights = [
            (1.0 - tx) * (1.0 - ty),
            tx * (1.0 - ty),
            (1.0 - tx) * ty,
            tx * ty,
        ];
        let samples = [p00, p10, p01, p11];
        for (w, px) in weights.iter().zip(samples.iter()) {
            let a = f32::from(px[3]) / 255.0;
            out[0] += (f32::from(px[0]) / 255.0) * a * w;
            out[1] += (f32::from(px[1]) / 255.0) * a * w;
            out[2] += (f32::from(px[2]) / 255.0) * a * w;
            out[3] += a * w;
        }
        if out[3] > 0.0001 {
            out[0] /= out[3];
            out[1] /= out[3];
            out[2] /= out[3];
        }
        out
    }
}

/// 将任意合法 PNG 字节解码为 8-bit RGBA 图像。
fn decode_png_rgba(bytes: &[u8]) -> Result<RgbaImage, String> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("decode png header: {e}"))?;
    let mut raw = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|e| format!("decode png frame: {e}"))?;
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 {
        return Err("png has zero dimensions".to_string());
    }
    let slice = &raw[..info.buffer_size()];
    let mut pixels = Vec::with_capacity((w as usize) * (h as usize) * 4);
    match info.color_type {
        png::ColorType::Rgba => pixels.extend_from_slice(slice),
        png::ColorType::Rgb => {
            for chunk in slice.chunks_exact(3) {
                pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for chunk in slice.chunks_exact(2) {
                pixels.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in slice {
                pixels.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => {
            return Err("unexpected indexed png after EXPAND".to_string());
        }
    }
    Ok(RgbaImage {
        width: w,
        height: h,
        pixels,
    })
}

/// 将 RGBA 图像编码为标准 8-bit RGBA PNG 字节。
fn encode_png_rgba(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, img.width, img.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("encode png header: {e}"))?;
        writer
            .write_image_data(&img.pixels)
            .map_err(|e| format!("encode png data: {e}"))?;
    }
    Ok(out)
}

/// 计算圆角超椭圆（macOS Squircle 近似）的有符号距离（负值在内部，单位：像素）。
#[inline]
fn squircle_sdf(px: f32, py: f32, cx: f32, cy: f32, half: f32, radius: f32) -> f32 {
    let dx = (px - cx).abs() - (half - radius);
    let dy = (py - cy).abs() - (half - radius);
    let qx = dx.max(0.0);
    let qy = dy.max(0.0);
    // 略高于 L2 的 2.4 次范数产生接近 macOS 连续曲率圆角的过渡。
    let outside = (qx.powf(2.4) + qy.powf(2.4)).powf(1.0 / 2.4);
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius
}

#[inline]
fn sdf_coverage(dist: f32) -> f32 {
    (0.5 - dist).clamp(0.0, 1.0)
}

/// 将源图像双线性缩放绘制到目标画布的矩形区域内。
fn blit_scaled(dst: &mut RgbaImage, src: &RgbaImage, x0: f32, y0: f32, w: f32, h: f32) {
    let min_x = (x0.floor().max(0.0) as u32).min(dst.width);
    let min_y = (y0.floor().max(0.0) as u32).min(dst.height);
    let max_x = ((x0 + w).ceil().max(0.0) as u32).min(dst.width);
    let max_y = ((y0 + h).ceil().max(0.0) as u32).min(dst.height);
    for y in min_y..max_y {
        let v = ((y as f32) + 0.5 - y0) / h;
        if !(0.0..=1.0).contains(&v) {
            continue;
        }
        for x in min_x..max_x {
            let u = ((x as f32) + 0.5 - x0) / w;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let sample = src.sample_bilinear(u, v);
            dst.blend_over(x, y, sample);
        }
    }
}

/// 当远端应用图标缺失或损坏时，绘制简洁的默认圆角方图标底图。
fn draw_fallback_base(dst: &mut RgbaImage) {
    let inset = 40.0f32;
    let size = (COMPOSITED_ICON_SIZE as f32) - inset * 2.0;
    let half = size * 0.5;
    let cx = (COMPOSITED_ICON_SIZE as f32) * 0.5;
    let cy = cx;
    let radius = 92.0f32;
    for y in 0..dst.height {
        let fy = (y as f32) + 0.5;
        let t = ((fy - inset) / size).clamp(0.0, 1.0);
        for x in 0..dst.width {
            let fx = (x as f32) + 0.5;
            let cov = sdf_coverage(squircle_sdf(fx, fy, cx, cy, half, radius));
            if cov > 0.0 {
                // 清爽蓝灰渐变底色。
                let r = 0.24 - 0.08 * t;
                let g = 0.54 - 0.14 * t;
                let b = 0.96 - 0.12 * t;
                dst.blend_over(x, y, [r, g, b, cov]);
            }
        }
    }
}

/// 在右下角绘制柔和阴影 + 白色描边 + RabbitControl 品牌徽标（或调用方传入的品牌 PNG）。
fn draw_brand_badge(dst: &mut RgbaImage, brand_img: Option<&RgbaImage>) {
    let canvas = COMPOSITED_ICON_SIZE as f32;
    let badge_size = (canvas * BADGE_RATIO).round();
    let badge_x = canvas - badge_size - BADGE_MARGIN;
    let badge_y = canvas - badge_size - BADGE_MARGIN;
    let cx = badge_x + badge_size * 0.5;
    let cy = badge_y + badge_size * 0.5;
    let half = badge_size * 0.5;
    let radius = badge_size * 0.24;

    // 1. 柔和下投影（位于白色描边外围，偏移 y+6px、高斯近似柔和衰减）。
    let rim_half = half + WHITE_RIM_EXPAND;
    let rim_radius = radius + WHITE_RIM_EXPAND * 0.6;
    let shadow_blur = 14.0f32;
    let shadow_cy = cy + 6.0;
    let s_min_x = (cx - rim_half - shadow_blur).floor().max(0.0) as u32;
    let s_min_y = (shadow_cy - rim_half - shadow_blur).floor().max(0.0) as u32;
    let s_max_x = ((cx + rim_half + shadow_blur).ceil() as u32).min(dst.width);
    let s_max_y = ((shadow_cy + rim_half + shadow_blur).ceil() as u32).min(dst.height);
    for y in s_min_y..s_max_y {
        let fy = (y as f32) + 0.5;
        for x in s_min_x..s_max_x {
            let fx = (x as f32) + 0.5;
            let d = squircle_sdf(fx, fy, cx, shadow_cy, rim_half, rim_radius);
            if d < shadow_blur {
                let norm = (d / shadow_blur).clamp(0.0, 1.0);
                let alpha = if d <= 0.0 {
                    0.42
                } else {
                    0.42 * (1.0 - norm).powi(2)
                };
                dst.blend_over(x, y, [0.0, 0.0, 0.0, alpha]);
            }
        }
    }

    // 2. 95% 白色连续圆角描边，确保在浅色与深色应用图标上均清晰锐利。
    let r_min_x = (cx - rim_half - 2.0).floor().max(0.0) as u32;
    let r_min_y = (cy - rim_half - 2.0).floor().max(0.0) as u32;
    let r_max_x = ((cx + rim_half + 2.0).ceil() as u32).min(dst.width);
    let r_max_y = ((cy + rim_half + 2.0).ceil() as u32).min(dst.height);
    for y in r_min_y..r_max_y {
        let fy = (y as f32) + 0.5;
        for x in r_min_x..r_max_x {
            let fx = (x as f32) + 0.5;
            let cov = sdf_coverage(squircle_sdf(fx, fy, cx, cy, rim_half, rim_radius));
            if cov > 0.0 {
                dst.blend_over(x, y, [1.0, 1.0, 1.0, cov * 0.96]);
            }
        }
    }

    // 3. 绘制品牌角标本体（优先外部传入品牌图标，否则用内置矢量栅格化 RabbitControl 徽标）。
    if let Some(brand) = brand_img {
        let b_min_x = (badge_x.floor().max(0.0) as u32).min(dst.width);
        let b_min_y = (badge_y.floor().max(0.0) as u32).min(dst.height);
        let b_max_x = ((badge_x + badge_size).ceil() as u32).min(dst.width);
        let b_max_y = ((badge_y + badge_size).ceil() as u32).min(dst.height);
        for y in b_min_y..b_max_y {
            let fy = (y as f32) + 0.5;
            let v = (fy - badge_y) / badge_size;
            for x in b_min_x..b_max_x {
                let fx = (x as f32) + 0.5;
                let mask = sdf_coverage(squircle_sdf(fx, fy, cx, cy, half, radius));
                if mask > 0.0 {
                    let u = (fx - badge_x) / badge_size;
                    let mut sample = brand.sample_bilinear(u, v);
                    sample[3] *= mask;
                    dst.blend_over(x, y, sample);
                }
            }
        }
    } else {
        draw_builtin_rabbit_badge(dst, badge_x, badge_y, badge_size, cx, cy, half, radius);
    }
}

/// 内置矢量栅格化 RabbitControl 品牌角标：深靛紫渐变圆角底 + 简洁白色兔耳剪影。
#[allow(clippy::too_many_arguments)]
fn draw_builtin_rabbit_badge(
    dst: &mut RgbaImage,
    badge_x: f32,
    badge_y: f32,
    badge_size: f32,
    cx: f32,
    cy: f32,
    half: f32,
    radius: f32,
) {
    let min_x = (badge_x.floor().max(0.0) as u32).min(dst.width);
    let min_y = (badge_y.floor().max(0.0) as u32).min(dst.height);
    let max_x = ((badge_x + badge_size).ceil() as u32).min(dst.width);
    let max_y = ((badge_y + badge_size).ceil() as u32).min(dst.height);

    for y in min_y..max_y {
        let fy = (y as f32) + 0.5;
        let ny = (fy - badge_y) / badge_size;
        for x in min_x..max_x {
            let fx = (x as f32) + 0.5;
            let cov = sdf_coverage(squircle_sdf(fx, fy, cx, cy, half, radius));
            if cov <= 0.0 {
                continue;
            }
            let nx = (fx - badge_x) / badge_size;
            // 品牌靛紫渐变背景。
            let bg_r = 0.27 + 0.21 * ny;
            let bg_g = 0.24 + 0.07 * (1.0 - nx);
            let bg_b = 0.89 - 0.14 * ny;
            dst.blend_over(x, y, [bg_r, bg_g, bg_b, cov]);

            // 简洁对称双兔耳 + 圆脸品牌符号（归一化坐标 0..1）。
            let left_ear = ellipse_sdf(nx, ny, 0.39, 0.34, 0.085, 0.20, -0.14);
            let right_ear = ellipse_sdf(nx, ny, 0.61, 0.34, 0.085, 0.20, 0.14);
            let head = ellipse_sdf(nx, ny, 0.50, 0.63, 0.23, 0.19, 0.0);
            let glyph_d = left_ear.min(right_ear).min(head) * badge_size;
            let glyph_cov = sdf_coverage(glyph_d) * cov;
            if glyph_cov > 0.0 {
                dst.blend_over(x, y, [1.0, 1.0, 1.0, glyph_cov]);
            }
        }
    }
}

#[inline]
fn ellipse_sdf(x: f32, y: f32, cx: f32, cy: f32, rx: f32, ry: f32, angle: f32) -> f32 {
    let dx = x - cx;
    let dy = y - cy;
    let cos_a = angle.cos();
    let sin_a = angle.sin();
    let rx_p = dx * cos_a - dy * sin_a;
    let ry_p = dx * sin_a + dy * cos_a;
    let nx = rx_p / rx;
    let ny = ry_p / ry;
    let len = (nx * nx + ny * ny).sqrt();
    (len - 1.0) * rx.min(ry)
}

/// 将远端应用图标 PNG 合成 512×512 (`@2x`) 带右下角 RabbitControl 品牌角标的 PNG 字节。
///
/// - `remote_png`：远端应用图标 PNG 字节（`None` 或解码失败时自动绘制简洁默认圆角底图）；
/// - `brand_png`：可选自定义 RabbitControl 品牌角标 PNG 字节（`None` 时使用内置矢量角标）。
pub fn composite_dock_icon_png(
    remote_png: Option<&[u8]>,
    brand_png: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut canvas = RgbaImage::new_transparent(COMPOSITED_ICON_SIZE, COMPOSITED_ICON_SIZE);

    if let Some(bytes) = remote_png {
        if let Ok(base) = decode_png_rgba(bytes) {
            let draw_size = (COMPOSITED_ICON_SIZE as f32) - BASE_INSET * 2.0;
            blit_scaled(
                &mut canvas,
                &base,
                BASE_INSET,
                BASE_INSET,
                draw_size,
                draw_size,
            );
        } else {
            draw_fallback_base(&mut canvas);
        }
    } else {
        draw_fallback_base(&mut canvas);
    }

    let brand_decoded = brand_png.and_then(|b| decode_png_rgba(b).ok());
    draw_brand_badge(&mut canvas, brand_decoded.as_ref());
    encode_png_rgba(&canvas)
}

/// 从 Base64 编码的远端应用 PNG 合成 512×512 Dock 图标 PNG 字节。
pub fn composite_dock_icon_base64(
    remote_png_base64: Option<&str>,
    brand_png: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let decoded_remote = remote_png_base64
        .filter(|s| !s.is_empty())
        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok());
    composite_dock_icon_png(decoded_remote.as_deref(), brand_png)
}

/// 将合成后的图标 PNG 写入指定目录并返回最终文件路径（键名经安全字符清洗）。
pub fn write_composited_icon_file(
    dir: &Path,
    key: &str,
    png_bytes: &[u8],
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let safe_key: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = if safe_key.is_empty() {
        "app"
    } else {
        safe_key.as_str()
    };
    let path = dir.join(format!("rc-dock-{stem}.png"));
    std::fs::write(&path, png_bytes)?;
    Ok(path)
}
