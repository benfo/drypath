//! Real-time dBFS peak level meters with smooth ballistic decay and peak-hold indicators.

use std::time::Instant;

use eframe::egui;
use ferric_common::DriverStatus;

use crate::theme;

const MIN_DBFS: f32 = -60.0;
const PEAK_HOLD_SECS: f32 = 1.2;
const LEVEL_FALL_DB_PER_SEC: f32 = 36.0;
const HOLD_FALL_DB_PER_SEC: f32 = 18.0;

/// Converts linear amplitude (`0.0..=1.0+`) into dBFS clamped to `[MIN_DBFS, 0.0]`.
pub fn linear_to_dbfs(linear: f32) -> f32 {
    if linear <= 1e-6 || !linear.is_finite() {
        return MIN_DBFS;
    }
    (20.0 * linear.log10()).clamp(MIN_DBFS, 0.0)
}

/// Maps a dBFS value in `[MIN_DBFS, 0.0]` into normalized `[0.0, 1.0]` bar coordinates.
pub fn dbfs_to_norm(db: f32) -> f32 {
    ((db - MIN_DBFS) / -MIN_DBFS).clamp(0.0, 1.0)
}

/// Ballistic meter state for one channel/bus.
pub struct MeterState {
    display_db: f32,
    hold_db: f32,
    hold_since: Instant,
    last_update: Instant,
}

impl Default for MeterState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            display_db: MIN_DBFS,
            hold_db: MIN_DBFS,
            hold_since: now,
            last_update: now,
        }
    }
}

impl MeterState {
    /// Updates meter ballistics with a fresh linear peak sample.
    pub fn update(&mut self, linear_peak: f32) {
        let now = Instant::now();
        let dt = now
            .saturating_duration_since(self.last_update)
            .as_secs_f32()
            .min(0.25);
        self.last_update = now;

        let target_db = linear_to_dbfs(linear_peak);
        if target_db >= self.display_db {
            self.display_db = target_db;
        } else {
            self.display_db = (self.display_db - LEVEL_FALL_DB_PER_SEC * dt).max(target_db);
        }

        if target_db >= self.hold_db {
            self.hold_db = target_db;
            self.hold_since = now;
        } else if now.saturating_duration_since(self.hold_since).as_secs_f32() >= PEAK_HOLD_SECS {
            self.hold_db = (self.hold_db - HOLD_FALL_DB_PER_SEC * dt).max(self.display_db);
        }
    }

    /// Returns `true` if the meter is still decaying and needs another animation frame.
    pub fn is_animating(&self) -> bool {
        self.display_db > MIN_DBFS + 0.1 || self.hold_db > MIN_DBFS + 0.1
    }

    pub fn display_db(&self) -> f32 {
        self.display_db
    }

    pub fn hold_db(&self) -> f32 {
        self.hold_db
    }
}

/// Draws a crisp horizontal dBFS meter with green/amber/red zones and peak-hold marker.
pub fn draw_peak_meter(ui: &mut egui::Ui, label: &str, state: &MeterState, enabled: bool) {
    let p = theme::palette(ui);
    ui.horizontal(|ui| {
        let label_color = if enabled { p.fg_secondary } else { p.fg_muted };
        ui.add_sized(
            [32.0, 16.0],
            egui::Label::new(egui::RichText::new(label).strong().color(label_color)),
        );

        let desired_width = (ui.available_width() - 72.0).max(100.0);
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(desired_width, 11.0), egui::Sense::hover());

        let painter = ui.painter_at(rect);
        let rounding = egui::CornerRadius::same(2);
        painter.rect_filled(rect, rounding, p.bg_track);

        if enabled {
            let inner = rect.shrink(1.0);
            let norm = dbfs_to_norm(state.display_db());
            let yellow_start = dbfs_to_norm(-12.0);
            let red_start = dbfs_to_norm(-3.0);

            let green_end = norm.min(yellow_start);
            if green_end > 0.0 {
                let r = egui::Rect::from_min_max(
                    inner.min,
                    egui::pos2(inner.min.x + inner.width() * green_end, inner.max.y),
                );
                painter.rect_filled(r, 1, p.success);
            }

            if norm > yellow_start {
                let yellow_end = norm.min(red_start);
                let r = egui::Rect::from_min_max(
                    egui::pos2(inner.min.x + inner.width() * yellow_start, inner.min.y),
                    egui::pos2(inner.min.x + inner.width() * yellow_end, inner.max.y),
                );
                painter.rect_filled(r, 0, p.warning);
            }

            if norm > red_start {
                let r = egui::Rect::from_min_max(
                    egui::pos2(inner.min.x + inner.width() * red_start, inner.min.y),
                    egui::pos2(inner.min.x + inner.width() * norm, inner.max.y),
                );
                painter.rect_filled(r, 0, p.error);
            }

            let hold_norm = dbfs_to_norm(state.hold_db());
            if hold_norm > 0.01 {
                let x = (inner.min.x + inner.width() * hold_norm)
                    .clamp(inner.min.x + 1.0, inner.max.x - 1.0);
                let hold_color = if state.hold_db() >= -1.0 {
                    p.error
                } else {
                    p.fg_primary
                };
                painter.line_segment(
                    [egui::pos2(x, inner.min.y), egui::pos2(x, inner.max.y)],
                    egui::Stroke::new(2.0, hold_color),
                );
            }
        }

        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.0, p.border),
            egui::StrokeKind::Inside,
        );

        let (db_text, db_color) = if !enabled {
            ("off".to_string(), p.fg_muted)
        } else if state.display_db() <= MIN_DBFS + 0.1 {
            ("-inf dB".to_string(), p.fg_muted)
        } else {
            (format!("{:.1} dB", state.display_db()), p.fg_secondary)
        };
        ui.add_sized(
            [62.0, 16.0],
            egui::Label::new(
                egui::RichText::new(db_text)
                    .monospace()
                    .small()
                    .color(db_color),
            ),
        );
    });
}

/// Draws a horizontal capture ring fill gauge (`0%..=100%`) with a target fill marker tick.
pub fn draw_ring_fill_gauge(
    ui: &mut egui::Ui,
    fill_ratio: f32,
    target_ratio: f32,
    active: bool,
) {
    let p = theme::palette(ui);
    let fill = fill_ratio.clamp(0.0, 1.0);
    let target = target_ratio.clamp(0.0, 1.0);

    ui.horizontal(|ui| {
        let bar_w = (ui.available_width() - 62.0).max(100.0);
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(bar_w, 10.0), egui::Sense::hover());

        let painter = ui.painter_at(rect);
        let rounding = egui::CornerRadius::same(2);
        painter.rect_filled(rect, rounding, p.bg_track);

        if active {
            let inner = rect.shrink(1.0);
            let bar_color = if fill < 0.04 || fill > 0.92 {
                p.error
            } else if (target > 0.0 && fill < target * 0.45) || fill > 0.80 {
                p.warning
            } else {
                p.success
            };

            if fill > 0.005 {
                let r = egui::Rect::from_min_max(
                    inner.min,
                    egui::pos2(inner.min.x + inner.width() * fill, inner.max.y),
                );
                painter.rect_filled(r, 1, bar_color);
            }

            if target > 0.01 && target < 0.99 {
                let x = (inner.min.x + inner.width() * target)
                    .clamp(inner.min.x + 1.0, inner.max.x - 1.0);
                painter.line_segment(
                    [egui::pos2(x, rect.min.y), egui::pos2(x, rect.max.y)],
                    egui::Stroke::new(2.0, p.fg_primary),
                );
            }
        }

        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.0, p.border),
            egui::StrokeKind::Inside,
        );

        if active {
            let tooltip = if target > 0.01 {
                format!(
                    "Capture ring fill: {:.0}% (target {:.0}%)",
                    fill * 100.0,
                    target * 100.0
                )
            } else {
                format!("Capture ring fill: {:.0}%", fill * 100.0)
            };
            resp.on_hover_text(tooltip);
        }

        let (label_text, label_color) = if !active {
            ("idle".to_string(), p.fg_muted)
        } else {
            (format!("{:.0}%", fill * 100.0), p.fg_secondary)
        };
        ui.add_sized(
            [52.0, 16.0],
            egui::Label::new(
                egui::RichText::new(label_text)
                    .monospace()
                    .small()
                    .color(label_color),
            ),
        );
    });
}

/// Draws a stacked horizontal latency breakdown bar (`Engine` + `Buffer` [+ `Drift Ring`])
/// with a compact color-coded legend underneath.
pub fn draw_latency_breakdown_bar(ui: &mut egui::Ui, status: &DriverStatus, has_input: bool) {
    let p = theme::palette(ui);

    let (engine_ms, buffer_ms, drift_ms) = if has_input {
        (
            (status.output_engine_latency_ms + status.input_engine_latency_ms).max(0.0),
            (status.output_buffer_latency_ms + status.input_buffer_latency_ms).max(0.0),
            status.drift_ring_latency_ms.max(0.0),
        )
    } else {
        (
            status.output_engine_latency_ms.max(0.0),
            status.output_buffer_latency_ms.max(0.0),
            0.0,
        )
    };

    let mut total_ms = engine_ms + buffer_ms + drift_ms;
    // Graceful fallback if connected to an older driver DLL that didn't populate breakdown fields.
    let (engine_ms, buffer_ms, drift_ms) = if total_ms <= 0.001 {
        let fallback_total = if has_input {
            status.output_latency_ms + status.input_latency_ms
        } else {
            status.output_latency_ms
        }
        .max(0.0);
        total_ms = fallback_total;
        (0.0, fallback_total, 0.0)
    } else {
        (engine_ms, buffer_ms, drift_ms)
    };

    let bar_w = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(bar_w, 10.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let rounding = egui::CornerRadius::same(2);
    painter.rect_filled(rect, rounding, p.bg_track);

    if total_ms > 0.001 {
        let inner = rect.shrink(1.0);
        let mut x = inner.min.x;
        let segments = [
            (engine_ms, p.info),
            (buffer_ms, p.accent),
            (drift_ms, p.warning),
        ];
        for (ms, color) in segments {
            if ms <= 0.001 {
                continue;
            }
            let frac = (ms / total_ms).clamp(0.0, 1.0);
            let seg_w = (inner.width() * frac).max(2.0);
            let x_end = (x + seg_w).min(inner.max.x);
            if x_end > x {
                let seg_rect = egui::Rect::from_min_max(
                    egui::pos2(x, inner.min.y),
                    egui::pos2(x_end, inner.max.y),
                );
                painter.rect_filled(seg_rect, 1, color);
                x = x_end;
            }
        }
    }

    painter.rect_stroke(
        rect,
        rounding,
        egui::Stroke::new(1.0, p.border),
        egui::StrokeKind::Inside,
    );

    let tooltip = if has_input {
        format!(
            "Round-Trip: {total_ms:.2} ms\nOut Engine: {:.2} ms  |  Out Buffer: {:.2} ms\nIn Engine: {:.2} ms  |  In Buffer: {:.2} ms\nDrift Ring: {:.2} ms",
            status.output_engine_latency_ms,
            status.output_buffer_latency_ms,
            status.input_engine_latency_ms,
            status.input_buffer_latency_ms,
            status.drift_ring_latency_ms,
        )
    } else {
        format!(
            "Output Total: {total_ms:.2} ms\nWASAPI Engine: {engine_ms:.2} ms\nASIO Buffer: {buffer_ms:.2} ms"
        )
    };
    resp.on_hover_text(tooltip);

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        draw_legend_item(ui, p.info, &format!("Engine {engine_ms:.2} ms"));
        draw_legend_item(ui, p.accent, &format!("Buffer {buffer_ms:.2} ms"));
        if has_input && (drift_ms > 0.001 || status.drift_compensation_active) {
            draw_legend_item(ui, p.warning, &format!("Drift Ring {drift_ms:.2} ms"));
        }
        ui.weak(format!("(Total {total_ms:.2} ms)"));
    });
}

fn draw_legend_item(ui: &mut egui::Ui, color: egui::Color32, text: &str) {
    let p = theme::palette(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let (dot, _) = ui.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(dot, egui::CornerRadius::same(2), color);
        ui.label(egui::RichText::new(text).small().color(p.fg_secondary));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbfs_conversion_and_normalization_bounds() {
        assert_eq!(linear_to_dbfs(0.0), MIN_DBFS);
        assert!((linear_to_dbfs(1.0) - 0.0).abs() < 1e-4);
        assert!((linear_to_dbfs(0.5) - (-6.0206)).abs() < 0.05);

        assert_eq!(dbfs_to_norm(MIN_DBFS), 0.0);
        assert_eq!(dbfs_to_norm(0.0), 1.0);
        assert!((dbfs_to_norm(-30.0) - 0.5).abs() < 1e-4);
    }

    #[test]
    fn meter_state_tracks_peak_and_hold() {
        let mut m = MeterState::default();
        assert!(!m.is_animating());
        m.update(0.5);
        assert!(m.is_animating());
        assert!((m.display_db() - (-6.02)).abs() < 0.1);
        assert!((m.hold_db() - (-6.02)).abs() < 0.1);
    }
}
