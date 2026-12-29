//! Procedural warm-Ferric waveform app icon for `ferric-panel`.
//!
//! Renders an antialiased RGBA icon matching the header brand mark without external image
//! decoding dependencies or large embedded assets.

use eframe::egui;

/// Renders the Ferric Audio app icon at `size x size` pixels (straight-alpha RGBA8) using
/// 4x4 supersampled signed-distance fields.
pub fn render_rgba(size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    let inv_size = 1.0 / (size as f32);

    for py in 0..size {
        for px in 0..size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            // 4x4 stratified supersampling for smooth rounded corners and crisp bars.
            for sy in 0..4 {
                for sx in 0..4 {
                    let u = ((px as f32) + (sx as f32 + 0.5) * 0.25) * inv_size;
                    let v = ((py as f32) + (sy as f32 + 0.5) * 0.25) * inv_size;
                    let [r, g, b, a] = sample_icon(u, v);
                    // Accumulate in premultiplied alpha so edges blend cleanly without dark halos.
                    acc_r += r * a;
                    acc_g += g * a;
                    acc_b += b * a;
                    acc_a += a;
                }
            }

            let a = (acc_a / 16.0).clamp(0.0, 1.0);
            let (r, g, b) = if a > 1e-4 {
                (
                    (acc_r / acc_a).clamp(0.0, 1.0),
                    (acc_g / acc_a).clamp(0.0, 1.0),
                    (acc_b / acc_a).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };

            let idx = ((py * size + px) * 4) as usize;
            out[idx] = (r * 255.0).round() as u8;
            out[idx + 1] = (g * 255.0).round() as u8;
            out[idx + 2] = (b * 255.0).round() as u8;
            out[idx + 3] = (a * 255.0).round() as u8;
        }
    }

    out
}

/// Returns the `64x64` window/taskbar icon for `egui::ViewportBuilder::with_icon`.
pub fn window_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    egui::IconData {
        rgba: render_rgba(SIZE),
        width: SIZE,
        height: SIZE,
    }
}

/// Signed distance to a rounded box centered at `(cx, cy)` with half-extents `(hx, hy)` and radius `r`.
fn sd_rounded_box(x: f32, y: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (x - cx).abs() - (hx - r);
    let qy = (y - cy).abs() - (hy - r);
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn sample_icon(u: f32, v: f32) -> [f32; 4] {
    // Rounded studio badge with a 4% outer margin so it breathes on Windows taskbars.
    let d_bg = sd_rounded_box(u, v, 0.5, 0.5, 0.46, 0.46, 0.21);
    if d_bg > 0.0 {
        return [0.0, 0.0, 0.0, 0.0];
    }

    // Deep charcoal vertical gradient.
    let mut r = lerp(36.0 / 255.0, 20.0 / 255.0, v);
    let mut g = lerp(36.0 / 255.0, 20.0 / 255.0, v);
    let mut b = lerp(43.0 / 255.0, 25.0 / 255.0, v);

    // Subtle warm Ferric ambient glow behind the waveform bars.
    let dx = (u - 0.5) * 1.15;
    let dy = (v - 0.48) * 1.15;
    let radial = (1.0 - (dx * dx + dy * dy).sqrt() / 0.52).clamp(0.0, 1.0);
    let glow = radial * radial * 0.22;
    r = lerp(r, 232.0 / 255.0, glow);
    g = lerp(g, 122.0 / 255.0, glow);
    b = lerp(b, 66.0 / 255.0, glow);

    // Refined warm inner rim stroke (brighter near top edge).
    if d_bg > -0.036 {
        let rim_strength = lerp(0.58, 0.28, v);
        r = lerp(r, 232.0 / 255.0, rim_strength);
        g = lerp(g, 130.0 / 255.0, rim_strength);
        b = lerp(b, 76.0 / 255.0, rim_strength);
    }

    // Three pill-rounded Ferric waveform bars matching the top-bar brand mark.
    let bars = [
        (0.315_f32, 0.145_f32),
        (0.500_f32, 0.265_f32),
        (0.685_f32, 0.190_f32),
    ];
    let half_w = 0.056_f32;
    for (cx, half_h) in bars {
        let d_bar = sd_rounded_box(u, v, cx, 0.5, half_w, half_h, half_w);
        if d_bar <= 0.0 {
            let t = ((v - (0.5 - half_h)) / (2.0 * half_h)).clamp(0.0, 1.0);
            r = lerp(246.0 / 255.0, 212.0 / 255.0, t);
            g = lerp(146.0 / 255.0, 96.0 / 255.0, t);
            b = lerp(90.0 / 255.0, 44.0 / 255.0, t);
            break;
        }
    }

    [r, g, b, 1.0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_expected_dimensions_transparent_corners_and_warm_center() {
        let icon = window_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);

        // Corner pixel (0, 0) should be fully transparent outside the rounded badge.
        assert_eq!(icon.rgba[3], 0);

        // Center pixel (32, 32) lies on the tall center Ferric bar (warm orange, opaque).
        let center = ((32 * 64 + 32) * 4) as usize;
        assert_eq!(icon.rgba[center + 3], 255);
        assert!(icon.rgba[center] > 200);
        assert!(icon.rgba[center] > icon.rgba[center + 2]);
    }
}
