use rustrec_core::{GeneralConfig, HudPosition, HudSize};

pub const FADE_IN_MS: u64 = 160;
pub const FADE_OUT_MS: u64 = 280;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudKind {
    ClipSaved,
    MicMuted,
    MicUnmuted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudStyle {
    pub position: HudPosition,
    pub opacity: u8,
    pub duration_ms: u32,
    pub size: HudSize,
    pub show_details: bool,
}

impl Default for HudStyle {
    fn default() -> Self {
        Self {
            position: HudPosition::TopRight,
            opacity: 78,
            duration_ms: 2500,
            size: HudSize::Normal,
            show_details: true,
        }
    }
}

impl HudStyle {
    pub fn from_config(cfg: &GeneralConfig) -> Self {
        Self {
            position: cfg.hud_position,
            opacity: cfg.hud_opacity.clamp(25, 100),
            duration_ms: cfg.hud_duration_ms.clamp(1000, 10_000),
            size: cfg.hud_size,
            show_details: cfg.hud_show_details,
        }
    }

    pub fn size_scale(self) -> f32 {
        match self.size {
            HudSize::Compact => 0.86,
            HudSize::Normal => 1.0,
            HudSize::Large => 1.18,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HudMetrics {
    pub width: i32,
    pub height: i32,
    pub radius: f32,
    pub margin: i32,
    pub scale: f32,
    pub badge_cx: f32,
    pub badge_cy: f32,
    pub badge_r: f32,
    pub text_left: i32,
    pub text_right: i32,
    pub title_font_px: i32,
    pub sub_font_px: i32,
    pub title_top: i32,
    pub title_bottom: i32,
    pub sub_top: i32,
    pub sub_bottom: i32,
}

impl HudMetrics {
    pub fn compute(
        size: HudSize,
        dpi_scale: f32,
        has_subtitle: bool,
        measured_title_px: i32,
        measured_sub_px: i32,
    ) -> Self {
        let size_factor = match size {
            HudSize::Compact => 0.86,
            HudSize::Normal => 1.0,
            HudSize::Large => 1.18,
        };
        let scale = (dpi_scale.clamp(1.0, 2.5)) * size_factor;
        let s = |v: f32| (v * scale).round() as i32;

        let height = if has_subtitle { s(60.0) } else { s(44.0) }.max(32);
        let badge_r = (11.0 * scale).max(7.0);
        let badge_cx = 16.0 * scale + badge_r;
        let badge_cy = height as f32 * 0.5;
        let text_left = (badge_cx + badge_r + 12.0 * scale).round() as i32;
        let right_pad = s(18.0).max(12);
        let min_w = s(220.0).max(160);
        let max_w = s(420.0).max(min_w);
        let content_w = measured_title_px.max(measured_sub_px).max(0);
        let text_slack = if content_w > 0 { s(6.0).max(4) } else { 0 };
        let width = (text_left + content_w + text_slack + right_pad).clamp(min_w, max_w);
        let text_right = (width - right_pad).max(text_left + 16);

        let title_font_px = s(14.5).max(11);
        let sub_font_px = s(11.5).max(9);

        let (title_top, title_bottom, sub_top, sub_bottom) = if has_subtitle {
            (s(8.0), s(31.0), s(30.0), height - s(8.0))
        } else {
            (0, height, 0, 0)
        };

        Self {
            width,
            height,
            radius: (12.0 * scale).min(height as f32 * 0.48),
            margin: (24.0 * dpi_scale.clamp(1.0, 2.5)).round() as i32,
            scale,
            badge_cx,
            badge_cy,
            badge_r,
            text_left,
            text_right,
            title_font_px,
            sub_font_px,
            title_top,
            title_bottom,
            sub_top,
            sub_bottom,
        }
    }
}

/// Masaüstü kabuğu / görev çubuğu pencerelerini tam ekran oyun sanmamak için sınıf adını denetler.
pub fn is_desktop_shell_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    trimmed.eq_ignore_ascii_case("Progman")
        || trimmed.eq_ignore_ascii_case("WorkerW")
        || trimmed.eq_ignore_ascii_case("Shell_TrayWnd")
        || trimmed.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
}

/// Hedef monitör dikdörtgeni `(left, top, right, bottom)` içinde seçilen köşeye göre
/// bildirimin sol-üst ekran koordinatlarını hesaplar.
pub fn compute_origin(
    bounds: (i32, i32, i32, i32),
    position: HudPosition,
    width: i32,
    height: i32,
    margin: i32,
) -> (i32, i32) {
    let (left, top, right, bottom) = bounds;
    let raw_x = match position {
        HudPosition::TopLeft | HudPosition::BottomLeft => left + margin,
        HudPosition::TopRight | HudPosition::BottomRight => right - width - margin,
    };
    let raw_y = match position {
        HudPosition::TopLeft | HudPosition::TopRight => top + margin,
        HudPosition::BottomLeft | HudPosition::BottomRight => bottom - height - margin,
    };

    let max_x = (right - width).max(left);
    let max_y = (bottom - height).max(top);
    (raw_x.clamp(left, max_x), raw_y.clamp(top, max_y))
}

/// Bildirim ömrü boyunca pencere genel opaklığını (`0..=255`) hesaplar.
/// Süre dolduğunda `None` döner (pencere gizlenmelidir).
pub fn compute_window_alpha(elapsed_ms: u64, hold_duration_ms: u32) -> Option<u8> {
    let hold = u64::from(hold_duration_ms.clamp(1000, 10_000));
    let fade_out_start = FADE_IN_MS + hold;
    let total = fade_out_start + FADE_OUT_MS;

    if elapsed_ms >= total {
        return None;
    }

    if elapsed_ms < FADE_IN_MS {
        let t = (elapsed_ms as f32 / FADE_IN_MS as f32).clamp(0.0, 1.0);
        // Ease-out cubic
        let eased = 1.0 - (1.0 - t).powi(3);
        return Some((eased * 255.0).round().clamp(0.0, 255.0) as u8);
    }

    if elapsed_ms <= fade_out_start {
        return Some(255);
    }

    let fade_elapsed = (elapsed_ms - fade_out_start) as f32;
    let t = (fade_elapsed / FADE_OUT_MS as f32).clamp(0.0, 1.0);
    // Ease-in quadratic fade out
    let eased = (1.0 - t).powi(2);
    Some((eased * 255.0).round().clamp(0.0, 255.0) as u8)
}

pub fn accent_rgb(kind: HudKind) -> (u8, u8, u8) {
    match kind {
        HudKind::ClipSaved => (45, 212, 191),  // #2dd4bf (design.md HUD vurgu)
        HudKind::MicMuted => (224, 79, 79),    // #e04f4f (design.md kırmızı)
        HudKind::MicUnmuted => (53, 132, 228), // #3584e4 (design.md birincil mavi)
    }
}

pub fn badge_glyph_rgb(kind: HudKind) -> (u8, u8, u8) {
    match kind {
        HudKind::ClipSaved => (7, 18, 20),      // #071214 (design.md teal üstü metin)
        HudKind::MicMuted | HudKind::MicUnmuted => (255, 255, 255),
    }
}

/// Düşük arka plan saydamlığında bile metnin okunaklı kalmasını sağlayan metin opaklığı.
pub fn title_alpha_for_opacity(opacity_pct: u8) -> f32 {
    let bg = opacity_pct.clamp(25, 100) as f32 / 100.0;
    (0.64 + 0.36 * bg).clamp(0.64, 1.0)
}

pub fn subtitle_alpha_for_opacity(opacity_pct: u8) -> f32 {
    let bg = opacity_pct.clamp(25, 100) as f32 / 100.0;
    (0.54 + 0.36 * bg).clamp(0.54, 0.90)
}

fn rounded_rect_sdf(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let hx = w * 0.5 - r;
    let hy = h * 0.5 - r;
    let dx = (px - w * 0.5).abs() - hx;
    let dy = (py - h * 0.5).abs() - hy;
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - r
}

fn segment_distance(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let apx = px - ax;
    let apy = py - ay;
    let ab_len_sq = abx * abx + aby * aby;
    let t = if ab_len_sq > 1e-6 {
        ((apx * abx + apy * aby) / ab_len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = ax + abx * t;
    let cy = ay + aby * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Premultiplied BGRA piksel üzerine straight-alpha kaynak rengi Porter-Duff `source-over`
/// kuralıyla harmanlar ve `c <= a` (premultiplied) değişmezini korur.
pub fn blend_premultiplied(dst: &mut [u8], r: u8, g: u8, b: u8, a: f32) {
    if a <= 0.0 {
        return;
    }
    let alpha = a.clamp(0.0, 1.0);
    let inv = 1.0 - alpha;
    let out_a = ((255.0 * alpha) + (dst[3] as f32 * inv))
        .round()
        .clamp(0.0, 255.0) as u8;
    let max_c = out_a as f32;
    let out_b = ((b as f32 * alpha) + (dst[0] as f32 * inv))
        .round()
        .clamp(0.0, max_c) as u8;
    let out_g = ((g as f32 * alpha) + (dst[1] as f32 * inv))
        .round()
        .clamp(0.0, max_c) as u8;
    let out_r = ((r as f32 * alpha) + (dst[2] as f32 * inv))
        .round()
        .clamp(0.0, max_c) as u8;
    dst[0] = out_b;
    dst[1] = out_g;
    dst[2] = out_r;
    dst[3] = out_a;
}

/// Şeffaf, nötr koyu antrasit (`#1e1e23`) kart arka planını, ince cam kenarlığını ve sol
/// aksan rozetini (onay işareti / mikrofon simgesi) premultiplied BGRA tamponuna çizer.
pub fn render_pill_card_bgra(
    pixels: &mut [u8],
    metrics: &HudMetrics,
    kind: HudKind,
    opacity_pct: u8,
) {
    let width = metrics.width;
    let height = metrics.height;
    let expected = (width as usize) * (height as usize) * 4;
    debug_assert_eq!(pixels.len(), expected);
    pixels.fill(0);

    let bg_alpha = opacity_pct.clamp(25, 100) as f32 / 100.0;
    let border_alpha = (0.14 + 0.10 * bg_alpha).clamp(0.14, 0.24);
    let badge_alpha = (0.72 + 0.28 * bg_alpha).clamp(0.72, 1.0);
    let (ar, ag, ab) = accent_rgb(kind);
    let (gr, gg, gb) = badge_glyph_rgb(kind);

    let wf = width as f32;
    let hf = height as f32;
    let r = metrics.radius;
    let cx = metrics.badge_cx;
    let cy = metrics.badge_cy;
    let br = metrics.badge_r;
    let stroke_half = (1.15 * metrics.scale).max(0.85);

    // Checkmark / ikon koordinatları (badge merkezine göre)
    let chk_a = (cx - br * 0.42, cy + br * 0.02);
    let chk_b = (cx - br * 0.10, cy + br * 0.34);
    let chk_c = (cx + br * 0.46, cy - br * 0.30);

    let x_a1 = (cx - br * 0.34, cy - br * 0.34);
    let x_b1 = (cx + br * 0.34, cy + br * 0.34);
    let x_a2 = (cx + br * 0.34, cy - br * 0.34);
    let x_b2 = (cx - br * 0.34, cy + br * 0.34);

    for y in 0..height {
        let py = y as f32 + 0.5;
        let top_sheen = (1.0 - (py / (hf * 0.45))).clamp(0.0, 1.0);
        for x in 0..width {
            let px = x as f32 + 0.5;
            let idx = ((y * width + x) * 4) as usize;
            let dst = &mut pixels[idx..idx + 4];

            let sdf = rounded_rect_sdf(px, py, wf, hf, r);
            if sdf >= 0.75 {
                continue;
            }
            let cov = (0.75 - sdf).clamp(0.0, 1.0);

            // Nötr koyu antrasit arka plan (#1e1e23) + üstte çok hafif cam parlaması
            blend_premultiplied(dst, 30, 30, 35, cov * bg_alpha);
            if top_sheen > 0.0 {
                blend_premultiplied(dst, 255, 255, 255, cov * top_sheen * 0.035 * bg_alpha);
            }

            // Sol kenarda çok yumuşak aksan geçişi
            let d_halo = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let halo_r = br * 2.4;
            if d_halo < halo_r {
                let halo = ((halo_r - d_halo) / halo_r).powi(2);
                blend_premultiplied(dst, ar, ag, ab, cov * halo * 0.14 * badge_alpha);
            }

            // İnce cam kenarlığı
            if sdf > -1.45 {
                let ring = (1.0 - (sdf + 0.45).abs()).clamp(0.0, 1.0);
                let rim_boost = if py < hf * 0.35 { 1.15 } else { 0.85 };
                blend_premultiplied(dst, 255, 255, 255, cov * ring * border_alpha * rim_boost);
            }

            // Sol aksan rozet dairesi
            if d_halo < br + 0.75 {
                let dot_cov = (br + 0.75 - d_halo).clamp(0.0, 1.0);
                blend_premultiplied(dst, ar, ag, ab, cov * dot_cov * badge_alpha);

                // Rozet içi simge
                let glyph_dist = match kind {
                    HudKind::ClipSaved => segment_distance(px, py, chk_a.0, chk_a.1, chk_b.0, chk_b.1)
                        .min(segment_distance(px, py, chk_b.0, chk_b.1, chk_c.0, chk_c.1))
                        - stroke_half,
                    HudKind::MicMuted => segment_distance(px, py, x_a1.0, x_a1.1, x_b1.0, x_b1.1)
                        .min(segment_distance(px, py, x_a2.0, x_a2.1, x_b2.0, x_b2.1))
                        - stroke_half,
                    HudKind::MicUnmuted => d_halo - (br * 0.34),
                };
                if glyph_dist < 0.75 {
                    let g_cov = (0.75 - glyph_dist).clamp(0.0, 1.0);
                    blend_premultiplied(dst, gr, gg, gb, cov * dot_cov * g_cov * badge_alpha);
                }
            }
        }
    }
}

/// 8-bit metin maskesini premultiplied BGRA pikselleri üzerine harmanlar.
pub fn composite_text_mask_bgra(
    pixels: &mut [u8],
    mask: &[u8],
    r: u8,
    g: u8,
    b: u8,
    text_alpha: f32,
) {
    let alpha_scale = text_alpha.clamp(0.0, 1.0) / 255.0;
    for (i, &m) in mask.iter().enumerate() {
        if m > 0 {
            let idx = i * 4;
            if idx + 4 <= pixels.len() {
                blend_premultiplied(&mut pixels[idx..idx + 4], r, g, b, m as f32 * alpha_scale);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_origin_places_in_all_four_corners_and_handles_negative_monitors() {
        let primary = (0, 0, 1920, 1080);
        assert_eq!(compute_origin(primary, HudPosition::TopRight, 300, 60, 24), (1596, 24));
        assert_eq!(compute_origin(primary, HudPosition::TopLeft, 300, 60, 24), (24, 24));
        assert_eq!(compute_origin(primary, HudPosition::BottomRight, 300, 60, 24), (1596, 996));
        assert_eq!(compute_origin(primary, HudPosition::BottomLeft, 300, 60, 24), (24, 996));

        // Soldaki ikincil monitör (negatif X koordinatları)
        let left_monitor = (-1920, 0, 0, 1080);
        assert_eq!(
            compute_origin(left_monitor, HudPosition::TopRight, 300, 60, 24),
            (-324, 24)
        );
        assert_eq!(
            compute_origin(left_monitor, HudPosition::TopLeft, 300, 60, 24),
            (-1896, 24)
        );

        // Çok küçük monitörde taşma yapmadan sınır içine kelepçelenmeli
        let tiny = (0, 0, 200, 40);
        assert_eq!(compute_origin(tiny, HudPosition::TopRight, 300, 60, 24), (0, 0));
    }

    #[test]
    fn compute_window_alpha_fades_in_holds_fades_out_and_ends() {
        assert_eq!(compute_window_alpha(0, 2500), Some(0));
        let mid_in = compute_window_alpha(FADE_IN_MS / 2, 2500).unwrap();
        assert!(mid_in > 120 && mid_in < 255, "mid_in={mid_in}");

        assert_eq!(compute_window_alpha(FADE_IN_MS, 2500), Some(255));
        assert_eq!(compute_window_alpha(FADE_IN_MS + 1200, 2500), Some(255));
        assert_eq!(compute_window_alpha(FADE_IN_MS + 2500, 2500), Some(255));

        let mid_out = compute_window_alpha(FADE_IN_MS + 2500 + FADE_OUT_MS / 2, 2500).unwrap();
        assert!(mid_out > 0 && mid_out < 128, "mid_out={mid_out}");

        assert_eq!(compute_window_alpha(FADE_IN_MS + 2500 + FADE_OUT_MS, 2500), None);
        assert_eq!(compute_window_alpha(99_999, 2500), None);
    }

    #[test]
    fn metrics_scale_with_hud_size_and_dpi() {
        let compact = HudMetrics::compute(HudSize::Compact, 1.0, true, 160, 180);
        let normal = HudMetrics::compute(HudSize::Normal, 1.0, true, 160, 180);
        let large = HudMetrics::compute(HudSize::Large, 1.0, true, 160, 180);
        let hidpi = HudMetrics::compute(HudSize::Normal, 1.5, true, 240, 270);

        assert!(compact.height < normal.height && normal.height < large.height);
        assert!(compact.title_font_px < normal.title_font_px && normal.title_font_px < large.title_font_px);
        assert!(hidpi.height > normal.height);
        assert!(hidpi.width > normal.width);

        let single = HudMetrics::compute(HudSize::Normal, 1.0, false, 140, 0);
        assert!(single.height < normal.height);

        // Ölçülen metin genişliği, max_w altındayken GDI overhang kesilmesi yapmamak için
        // text_right - text_left alanına fazladan pay ile sığmalıdır.
        let fit = HudMetrics::compute(HudSize::Normal, 1.0, true, 210, 240);
        assert!(
            fit.text_right - fit.text_left > 240,
            "metin alanı ({}) ölçülen genişlikten (240) büyük olmalı",
            fit.text_right - fit.text_left
        );
    }

    #[test]
    fn desktop_shell_window_classes_are_excluded_from_fullscreen_detection() {
        assert!(is_desktop_shell_class("Progman"));
        assert!(is_desktop_shell_class("workerw"));
        assert!(is_desktop_shell_class("Shell_TrayWnd"));
        assert!(is_desktop_shell_class("Shell_SecondaryTrayWnd"));
        assert!(!is_desktop_shell_class("UnrealWindow"));
        assert!(!is_desktop_shell_class("SDL_app"));
        assert!(!is_desktop_shell_class(""));
    }

    #[test]
    fn render_pill_card_preserves_premultiplied_alpha_invariant_and_transparency() {
        for kind in [HudKind::ClipSaved, HudKind::MicMuted, HudKind::MicUnmuted] {
            for opacity in [25u8, 60, 78, 100] {
                let metrics = HudMetrics::compute(HudSize::Normal, 1.0, true, 160, 200);
                let mut pixels = vec![0u8; (metrics.width as usize) * (metrics.height as usize) * 4];
                render_pill_card_bgra(&mut pixels, &metrics, kind, opacity);

                // Köşe pikseli (0, 0) yuvarlatılmış dikdörtgen dışında olduğundan tam şeffaf olmalı
                assert_eq!(&pixels[0..4], &[0, 0, 0, 0]);

                // Her pikselde premultiplied alpha değişmezi (b, g, r <= a) korunmalı
                for px in pixels.as_chunks::<4>().0 {
                    assert!(
                        px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
                        "premultiplied invariant bozuldu: {px:?} (opacity={opacity}, kind={kind:?})"
                    );
                }

                // Kartın sağ orta iç bölgesinin alfa değeri seçilen opaklığa yakın olmalı
                let sample_x = metrics.width - 24;
                let sample_y = metrics.height / 2;
                let idx = ((sample_y * metrics.width + sample_x) * 4) as usize;
                let center_a = pixels[idx + 3];
                let expected_a = (f32::from(opacity) / 100.0 * 255.0).round() as i32;
                assert!(
                    (i32::from(center_a) - expected_a).abs() <= 8,
                    "opacity={opacity}: expected ~{expected_a}, got {center_a}"
                );
            }
        }
    }

    #[test]
    fn composite_text_mask_keeps_premultiplied_invariant() {
        let metrics = HudMetrics::compute(HudSize::Normal, 1.0, false, 150, 0);
        let pixel_count = (metrics.width as usize) * (metrics.height as usize);
        let mut pixels = vec![0u8; pixel_count * 4];
        render_pill_card_bgra(&mut pixels, &metrics, HudKind::ClipSaved, 45);

        let mut mask = vec![0u8; pixel_count];
        for y in 12..30 {
            for x in metrics.text_left..(metrics.text_left + 40).min(metrics.width) {
                mask[(y * metrics.width + x) as usize] = 220;
            }
        }
        composite_text_mask_bgra(&mut pixels, &mask, 245, 245, 247, title_alpha_for_opacity(45));

        for px in pixels.as_chunks::<4>().0 {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        }
    }
}
