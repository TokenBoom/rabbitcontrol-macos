//! 纯 Rust 右下角品牌角标图标合成器（无 AppKit 主线程依赖，100% 跨线程可测）。
//!
//! 将远端应用 `128x128` / `256x256` PNG 合成 `512x512 (@2x)` Dock 图标，并在**右下角**叠加
//! 带柔和白色描边与投影的 RabbitControl 品牌角标，严格避开 macOS 右上角系统未读红点区域。
//!
//! 性能优化（PERF-P1-4）：
//! - 静态下投影、白色描边、内置兔耳徽标、兜底圆角底图及品牌角标蒙版均通过 `OnceLock` 一次性预栅格化，
//!   彻底消除每次图标合成的 ~38 万次 `powf` 调用与 `BRAND_ICON_PNG` 重复解码；
//! - 内置有界 128 条 LRU 缓存（按 `(remote_png_sha256, brand_png_sha256)` 键控），热点图标切换零重算。
//!
//! 构图与避让比例参考自 MIT 协议项目 OpenUU (`IconCompositor.swift`, `Copyright (c) 2026 onekb`)。

#![deny(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use sha2::{Digest, Sha256};

/// 合成输出的 Dock 图标物理边长（512×512 对应 256×256pt `@2x` Retina）。
pub const COMPOSITED_ICON_SIZE: u32 = 512;

/// 合成图标有界 LRU 缓存上限。
pub const COMPOSITED_ICON_CACHE_CAP: usize = 128;

/// 远端基础图标在 512×512 画布中的内边距（等价 256pt 画布的 8pt 边距）。
const BASE_INSET: f32 = 16.0;

/// 品牌角标占画布的比例（38%，约 196×196 物理像素）。
const BADGE_RATIO: f32 = 0.38;

/// 品牌角标距右下角画布边缘的间距（等价 256pt 画布的 8pt 边距）。
const BADGE_MARGIN: f32 = 16.0;

/// 白色描边向外扩展的物理像素厚度（等价 256pt 画布的 3pt）。
const WHITE_RIM_EXPAND: f32 = 6.0;

/// 纯内存 RGBA 像素缓冲（行优先，8-bit 通道，直通非预乘 alpha）。
#[derive(Clone)]
struct RgbaImage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// 裁剪到角标包围盒的预栅格化叠加层，仅混合非透明像素。
struct BadgeOverlay {
    min_x: u32,
    min_y: u32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// 一次性预计算的静态投影 + 白色描边 + 角标 Squircle 蒙版。
struct StaticBadgeTemplate {
    shadow_and_rim: BadgeOverlay,
    badge_x: f32,
    badge_y: f32,
    badge_size: f32,
    b_min_x: u32,
    b_min_y: u32,
    b_max_x: u32,
    b_max_y: u32,
    badge_mask: Vec<f32>,
}

type IconCacheKey = (Option<[u8; 32]>, Option<[u8; 32]>);

#[derive(Default)]
struct BoundedIconCache {
    entries: HashMap<IconCacheKey, Vec<u8>>,
    lru_order: VecDeque<IconCacheKey>,
}

impl BoundedIconCache {
    fn get(&mut self, key: &IconCacheKey) -> Option<Vec<u8>> {
        let bytes = self.entries.get(key)?.clone();
        self.touch(key);
        Some(bytes)
    }

    fn insert(&mut self, key: IconCacheKey, value: Vec<u8>) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.entries.entry(key) {
            e.insert(value);
            self.touch(&key);
            return;
        }
        while self.entries.len() >= COMPOSITED_ICON_CACHE_CAP {
            if let Some(oldest) = self.lru_order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.entries.insert(key, value);
        self.lru_order.push_back(key);
    }

    fn touch(&mut self, key: &IconCacheKey) {
        if let Some(pos) = self.lru_order.iter().position(|k| k == key) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(*key);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.lru_order.clear();
    }
}

type CachedBrandOverlay = Option<([u8; 32], Arc<BadgeOverlay>)>;

static STATIC_BADGE_TEMPLATE: OnceLock<StaticBadgeTemplate> = OnceLock::new();
static BUILTIN_BADGE_OVERLAY: OnceLock<BadgeOverlay> = OnceLock::new();
static FALLBACK_BASE_IMAGE: OnceLock<RgbaImage> = OnceLock::new();
static CUSTOM_BRAND_OVERLAY_CACHE: OnceLock<Mutex<CachedBrandOverlay>> = OnceLock::new();
static COMPOSITED_ICON_CACHE: OnceLock<Mutex<BoundedIconCache>> = OnceLock::new();

fn icon_cache() -> &'static Mutex<BoundedIconCache> {
    COMPOSITED_ICON_CACHE.get_or_init(|| Mutex::new(BoundedIconCache::default()))
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 返回当前合成图标有界缓存中的条目数（供测试校验命中与 128 上限）。
#[must_use]
pub fn composited_icon_cache_len() -> usize {
    icon_cache().lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// 清空合成图标内存缓存（供测试隔离使用）。
pub fn clear_composited_icon_cache() {
    icon_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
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

    fn blit_overlay(&mut self, overlay: &BadgeOverlay) {
        let ov_w = overlay.width as usize;
        for row in 0..overlay.height {
            let dst_y = overlay.min_y + row;
            if dst_y >= self.height {
                break;
            }
            let src_row_off = (row as usize) * ov_w * 4;
            for col in 0..overlay.width {
                let dst_x = overlay.min_x + col;
                if dst_x >= self.width {
                    break;
                }
                let s_idx = src_row_off + (col as usize) * 4;
                let sa_u8 = overlay.pixels[s_idx + 3];
                if sa_u8 == 0 {
                    continue;
                }
                if sa_u8 == 255 {
                    let d_idx = ((dst_y as usize) * (self.width as usize) + (dst_x as usize)) * 4;
                    self.pixels[d_idx..d_idx + 4]
                        .copy_from_slice(&overlay.pixels[s_idx..s_idx + 4]);
                } else {
                    self.blend_over(
                        dst_x,
                        dst_y,
                        [
                            f32::from(overlay.pixels[s_idx]) / 255.0,
                            f32::from(overlay.pixels[s_idx + 1]) / 255.0,
                            f32::from(overlay.pixels[s_idx + 2]) / 255.0,
                            f32::from(sa_u8) / 255.0,
                        ],
                    );
                }
            }
        }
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
            for chunk in slice.as_chunks::<3>().0 {
                pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for chunk in slice.as_chunks::<2>().0 {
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
    let outside = (qx.powf(2.4) + qy.powf(2.4)).powf(1.0 / 2.4);
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius
}

#[inline]
fn sdf_coverage(dist: f32) -> f32 {
    (0.5 - dist).clamp(0.0, 1.0)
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

/// 一次性预栅格化默认圆角方图标底图。
fn fallback_base_image() -> &'static RgbaImage {
    FALLBACK_BASE_IMAGE.get_or_init(|| {
        let mut dst = RgbaImage::new_transparent(COMPOSITED_ICON_SIZE, COMPOSITED_ICON_SIZE);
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
                    let r = 0.24 - 0.08 * t;
                    let g = 0.54 - 0.14 * t;
                    let b = 0.96 - 0.12 * t;
                    dst.blend_over(x, y, [r, g, b, cov]);
                }
            }
        }
        dst
    })
}

/// 一次性预栅格化右下角投影 + 白色描边 + 角标 Squircle 蒙版。
fn static_badge_template() -> &'static StaticBadgeTemplate {
    STATIC_BADGE_TEMPLATE.get_or_init(|| {
        let canvas = COMPOSITED_ICON_SIZE as f32;
        let badge_size = (canvas * BADGE_RATIO).round();
        let badge_x = canvas - badge_size - BADGE_MARGIN;
        let badge_y = canvas - badge_size - BADGE_MARGIN;
        let cx = badge_x + badge_size * 0.5;
        let cy = badge_y + badge_size * 0.5;
        let half = badge_size * 0.5;
        let radius = badge_size * 0.24;

        let rim_half = half + WHITE_RIM_EXPAND;
        let rim_radius = radius + WHITE_RIM_EXPAND * 0.6;
        let shadow_blur = 14.0f32;
        let shadow_cy = cy + 6.0;

        let min_x = (cx - rim_half - shadow_blur).floor().max(0.0) as u32;
        let min_y = ((cy - rim_half - 2.0).min(shadow_cy - rim_half - shadow_blur))
            .floor()
            .max(0.0) as u32;
        let max_x = ((cx + rim_half + shadow_blur).ceil() as u32).min(COMPOSITED_ICON_SIZE);
        let max_y = ((shadow_cy + rim_half + shadow_blur).ceil() as u32).min(COMPOSITED_ICON_SIZE);
        let ov_w = max_x.saturating_sub(min_x);
        let ov_h = max_y.saturating_sub(min_y);

        let mut layer = RgbaImage::new_transparent(ov_w, ov_h);

        // 1. 柔和下投影
        for y in min_y..max_y {
            let fy = (y as f32) + 0.5;
            for x in min_x..max_x {
                let fx = (x as f32) + 0.5;
                let d = squircle_sdf(fx, fy, cx, shadow_cy, rim_half, rim_radius);
                if d < shadow_blur {
                    let norm = (d / shadow_blur).clamp(0.0, 1.0);
                    let alpha = if d <= 0.0 {
                        0.42
                    } else {
                        0.42 * (1.0 - norm).powi(2)
                    };
                    layer.blend_over(x - min_x, y - min_y, [0.0, 0.0, 0.0, alpha]);
                }
            }
        }

        // 2. 96% 白色连续圆角描边
        for y in min_y..max_y {
            let fy = (y as f32) + 0.5;
            for x in min_x..max_x {
                let fx = (x as f32) + 0.5;
                let cov = sdf_coverage(squircle_sdf(fx, fy, cx, cy, rim_half, rim_radius));
                if cov > 0.0 {
                    layer.blend_over(x - min_x, y - min_y, [1.0, 1.0, 1.0, cov * 0.96]);
                }
            }
        }

        // 3. 角标本体 Squircle 抗锯齿蒙版
        let b_min_x = (badge_x.floor().max(0.0) as u32).min(COMPOSITED_ICON_SIZE);
        let b_min_y = (badge_y.floor().max(0.0) as u32).min(COMPOSITED_ICON_SIZE);
        let b_max_x = ((badge_x + badge_size).ceil() as u32).min(COMPOSITED_ICON_SIZE);
        let b_max_y = ((badge_y + badge_size).ceil() as u32).min(COMPOSITED_ICON_SIZE);
        let bw = (b_max_x - b_min_x) as usize;
        let bh = (b_max_y - b_min_y) as usize;
        let mut badge_mask = vec![0.0f32; bw * bh];
        for y in b_min_y..b_max_y {
            let fy = (y as f32) + 0.5;
            let row_off = ((y - b_min_y) as usize) * bw;
            for x in b_min_x..b_max_x {
                let fx = (x as f32) + 0.5;
                badge_mask[row_off + (x - b_min_x) as usize] =
                    sdf_coverage(squircle_sdf(fx, fy, cx, cy, half, radius));
            }
        }

        StaticBadgeTemplate {
            shadow_and_rim: BadgeOverlay {
                min_x,
                min_y,
                width: ov_w,
                height: ov_h,
                pixels: layer.pixels,
            },
            badge_x,
            badge_y,
            badge_size,
            b_min_x,
            b_min_y,
            b_max_x,
            b_max_y,
            badge_mask,
        }
    })
}

/// 一次性预栅格化内置 RabbitControl 品牌角标完整叠加层（投影 + 白边 + 靛紫底 + 白色兔耳）。
fn builtin_badge_overlay() -> &'static BadgeOverlay {
    BUILTIN_BADGE_OVERLAY.get_or_init(|| {
        let tpl = static_badge_template();
        let mut layer = RgbaImage {
            width: tpl.shadow_and_rim.width,
            height: tpl.shadow_and_rim.height,
            pixels: tpl.shadow_and_rim.pixels.clone(),
        };
        let bw = (tpl.b_max_x - tpl.b_min_x) as usize;
        for y in tpl.b_min_y..tpl.b_max_y {
            let fy = (y as f32) + 0.5;
            let ny = (fy - tpl.badge_y) / tpl.badge_size;
            let row_off = ((y - tpl.b_min_y) as usize) * bw;
            for x in tpl.b_min_x..tpl.b_max_x {
                let cov = tpl.badge_mask[row_off + (x - tpl.b_min_x) as usize];
                if cov <= 0.0 {
                    continue;
                }
                let fx = (x as f32) + 0.5;
                let nx = (fx - tpl.badge_x) / tpl.badge_size;
                let lx = x - tpl.shadow_and_rim.min_x;
                let ly = y - tpl.shadow_and_rim.min_y;
                let bg_r = 0.27 + 0.21 * ny;
                let bg_g = 0.24 + 0.07 * (1.0 - nx);
                let bg_b = 0.89 - 0.14 * ny;
                layer.blend_over(lx, ly, [bg_r, bg_g, bg_b, cov]);

                let left_ear = ellipse_sdf(nx, ny, 0.39, 0.34, 0.085, 0.20, -0.14);
                let right_ear = ellipse_sdf(nx, ny, 0.61, 0.34, 0.085, 0.20, 0.14);
                let head = ellipse_sdf(nx, ny, 0.50, 0.63, 0.23, 0.19, 0.0);
                let glyph_d = left_ear.min(right_ear).min(head) * tpl.badge_size;
                let glyph_cov = sdf_coverage(glyph_d) * cov;
                if glyph_cov > 0.0 {
                    layer.blend_over(lx, ly, [1.0, 1.0, 1.0, glyph_cov]);
                }
            }
        }
        BadgeOverlay {
            min_x: tpl.shadow_and_rim.min_x,
            min_y: tpl.shadow_and_rim.min_y,
            width: layer.width,
            height: layer.height,
            pixels: layer.pixels,
        }
    })
}

/// 预解码并预栅格化自定义品牌 PNG 叠加层（跨调用缓存，恒定 `BRAND_ICON_PNG` 仅解码栅格化一次）。
fn custom_brand_badge_overlay(
    brand_bytes: &[u8],
    brand_hash: [u8; 32],
) -> Option<Arc<BadgeOverlay>> {
    let cache = CUSTOM_BRAND_OVERLAY_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_hash, overlay)) = guard.as_ref() {
            if *cached_hash == brand_hash {
                return Some(Arc::clone(overlay));
            }
        }
    }

    let brand = decode_png_rgba(brand_bytes).ok()?;
    let tpl = static_badge_template();
    let mut layer = RgbaImage {
        width: tpl.shadow_and_rim.width,
        height: tpl.shadow_and_rim.height,
        pixels: tpl.shadow_and_rim.pixels.clone(),
    };
    let bw = (tpl.b_max_x - tpl.b_min_x) as usize;
    for y in tpl.b_min_y..tpl.b_max_y {
        let fy = (y as f32) + 0.5;
        let v = (fy - tpl.badge_y) / tpl.badge_size;
        let row_off = ((y - tpl.b_min_y) as usize) * bw;
        for x in tpl.b_min_x..tpl.b_max_x {
            let mask = tpl.badge_mask[row_off + (x - tpl.b_min_x) as usize];
            if mask > 0.0 {
                let fx = (x as f32) + 0.5;
                let u = (fx - tpl.badge_x) / tpl.badge_size;
                let mut sample = brand.sample_bilinear(u, v);
                sample[3] *= mask;
                layer.blend_over(
                    x - tpl.shadow_and_rim.min_x,
                    y - tpl.shadow_and_rim.min_y,
                    sample,
                );
            }
        }
    }
    let built = Arc::new(BadgeOverlay {
        min_x: tpl.shadow_and_rim.min_x,
        min_y: tpl.shadow_and_rim.min_y,
        width: layer.width,
        height: layer.height,
        pixels: layer.pixels,
    });
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((brand_hash, Arc::clone(&built)));
    Some(built)
}

/// 将远端应用图标 PNG 合成 512×512 (`@2x`) 带右下角 RabbitControl 品牌角标的 PNG 字节。
///
/// - `remote_png`：远端应用图标 PNG 字节（`None` 或解码失败时自动绘制预栅格化默认圆角底图）；
/// - `brand_png`：可选自定义 RabbitControl 品牌角标 PNG 字节（`None` 时使用预栅格化内置矢量角标）；
/// - 自动命中 128 条有界 LRU 缓存。
pub fn composite_dock_icon_png(
    remote_png: Option<&[u8]>,
    brand_png: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let remote_hash = remote_png.map(sha256_bytes);
    let brand_hash = brand_png.map(sha256_bytes);
    let cache_key: IconCacheKey = (remote_hash, brand_hash);
    if let Some(hit) = icon_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&cache_key)
    {
        return Ok(hit);
    }

    let mut canvas = if let Some(bytes) = remote_png {
        if let Ok(base) = decode_png_rgba(bytes) {
            let mut img = RgbaImage::new_transparent(COMPOSITED_ICON_SIZE, COMPOSITED_ICON_SIZE);
            let draw_size = (COMPOSITED_ICON_SIZE as f32) - BASE_INSET * 2.0;
            blit_scaled(
                &mut img, &base, BASE_INSET, BASE_INSET, draw_size, draw_size,
            );
            img
        } else {
            fallback_base_image().clone()
        }
    } else {
        fallback_base_image().clone()
    };

    if let (Some(b_bytes), Some(b_hash)) = (brand_png, brand_hash) {
        if let Some(custom_ov) = custom_brand_badge_overlay(b_bytes, b_hash) {
            canvas.blit_overlay(&custom_ov);
        } else {
            canvas.blit_overlay(builtin_badge_overlay());
        }
    } else {
        canvas.blit_overlay(builtin_badge_overlay());
    }

    let png_bytes = encode_png_rgba(&canvas)?;
    icon_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cache_key, png_bytes.clone());
    Ok(png_bytes)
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
