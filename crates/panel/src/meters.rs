//! Real-time dBFS peak level meters, dB scale ruler, ring fill gauge, and latency breakdown.

use std::time::Instant;

use drypath_common::DriverStatus;
use eframe::egui::{self, Stroke};

use crate::theme;

const MIN_DBFS: f32 = -60.0;
const PEAK_HOLD_SECS: f32 = 1.2;
const LEVEL_FALL_DB_PER_SEC: f32 = 36.0;
const HOLD_FALL_DB_PER_SEC: f32 = 18.0;

const METER_LABEL_W: f32 = 34.0;
const METER_DB_W: f32 = 66.0;
const METER_GAP: f32 = 10.0;
const BAR_HEIGHT: f32 = 10.0;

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

fn meter_bar_width(available_width: f32) -> f32 {
    (available_width - METER_LABEL_W - METER_DB_W - METER_GAP * 2.0).max(120.0)
}

/// Draws a taller rounded horizontal dBFS meter with green/amber/red zones and peak-hold tick.
pub fn draw_peak_meter(ui: &mut egui::Ui, label: &str, state: &MeterState, enabled: bool) {
    let p = theme::palette(ui);
    let bar_w = meter_bar_width(ui.available_width());

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = METER_GAP;
        let label_color = if enabled { p.fg_secondary } else { p.fg_muted };
        ui.add_sized(
            [METER_LABEL_W, 18.0],
            egui::Label::new(theme::semibold(label).size(12.5).color(label_color)),
        );

        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(bar_w, BAR_HEIGHT), egui::Sense::hover());

        let painter = ui.painter_at(rect);
        let track_rounding = egui::CornerRadius::same(5);
        painter.rect_filled(rect, track_rounding, p.bg_track);

        // Subtle reference tick marks inside the track at -24, -12, -6 dB.
        let inner = rect.shrink(1.5);
        let tick_color = egui::Color32::from_rgba_unmultiplied(
            p.fg_muted.r(),
            p.fg_muted.g(),
            p.fg_muted.b(),
            42,
        );
        for db in [-24.0_f32, -12.0, -6.0] {
            let x = inner.min.x + inner.width() * dbfs_to_norm(db);
            painter.line_segment(
                [egui::pos2(x, inner.min.y + 1.0), egui::pos2(x, inner.max.y - 1.0)],
                egui::Stroke::new(1.0, tick_color),
            );
        }

        if enabled {
            let norm = dbfs_to_norm(state.display_db());
            let yellow_start = dbfs_to_norm(-12.0);
            let red_start = dbfs_to_norm(-3.0);

            let green_end = norm.min(yellow_start);
            if green_end > 0.0 {
                let r = egui::Rect::from_min_max(
                    inner.min,
                    egui::pos2(inner.min.x + inner.width() * green_end, inner.max.y),
                );
                let rounding = if norm <= yellow_start {
                    egui::CornerRadius::same(3)
                } else {
                    egui::CornerRadius {
                        nw: 3,
                        sw: 3,
                        ne: 0,
                        se: 0,
                    }
                };
                painter.rect_filled(r, rounding, p.success);
            }

            if norm > yellow_start {
                let yellow_end = norm.min(red_start);
                let r = egui::Rect::from_min_max(
                    egui::pos2(inner.min.x + inner.width() * yellow_start, inner.min.y),
                    egui::pos2(inner.min.x + inner.width() * yellow_end, inner.max.y),
                );
                let rounding = if norm <= red_start {
                    egui::CornerRadius {
                        nw: 0,
                        sw: 0,
                        ne: 3,
                        se: 3,
                    }
                } else {
                    egui::CornerRadius::ZERO
                };
                painter.rect_filled(r, rounding, p.warning);
            }

            if norm > red_start {
                let r = egui::Rect::from_min_max(
                    egui::pos2(inner.min.x + inner.width() * red_start, inner.min.y),
                    egui::pos2(inner.min.x + inner.width() * norm, inner.max.y),
                );
                painter.rect_filled(
                    r,
                    egui::CornerRadius {
                        nw: 0,
                        sw: 0,
                        ne: 3,
                        se: 3,
                    },
                    p.error,
                );
            }

            let hold_norm = dbfs_to_norm(state.hold_db());
            if hold_norm > 0.01 {
                let x = (inner.min.x + inner.width() * hold_norm)
                    .clamp(inner.min.x + 1.5, inner.max.x - 1.5);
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
            track_rounding,
            egui::Stroke::new(1.0, p.border_subtle),
            egui::StrokeKind::Inside,
        );

        let meter_tip = if enabled {
            "Peak audio level (dBFS). Green is normal, amber is loud (-12 to -3 dB), and red is near clipping (0 dB)."
        } else {
            "Peak audio level meter. Activates automatically when audio is playing."
        };
        resp.on_hover_text(meter_tip);

        let (db_text, db_color) = if !enabled {
            ("off".to_string(), p.fg_muted)
        } else if state.display_db() <= MIN_DBFS + 0.1 {
            ("-inf dB".to_string(), p.fg_muted)
        } else {
            (format!("{:.1} dB", state.display_db()), p.fg_secondary)
        };
        ui.allocate_ui_with_layout(
            egui::vec2(METER_DB_W, 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(
                    egui::RichText::new(db_text)
                        .monospace()
                        .size(11.5)
                        .color(db_color),
                );
            },
        );
    });
}

/// Draws a subtle dBFS scale ruler aligned directly underneath [`draw_peak_meter`].
pub fn draw_meter_scale(ui: &mut egui::Ui) {
    let p = theme::palette(ui);
    let bar_w = meter_bar_width(ui.available_width());

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = METER_GAP;
        ui.add_space(METER_LABEL_W);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, 15.0), egui::Sense::hover());
        let painter = ui.painter();
        let tick_color = egui::Color32::from_rgba_unmultiplied(
            p.fg_muted.r(),
            p.fg_muted.g(),
            p.fg_muted.b(),
            100,
        );
        let text_color = egui::Color32::from_rgba_unmultiplied(
            p.fg_muted.r(),
            p.fg_muted.g(),
            p.fg_muted.b(),
            190,
        );
        let font = egui::FontId::new(10.0, egui::FontFamily::Monospace);

        let marks: &[(f32, &str, egui::Align2)] = &[
            (-60.0, "-60", egui::Align2::LEFT_TOP),
            (-48.0, "-48", egui::Align2::CENTER_TOP),
            (-24.0, "-24", egui::Align2::CENTER_TOP),
            (-12.0, "-12", egui::Align2::CENTER_TOP),
            (-6.0, "-6", egui::Align2::CENTER_TOP),
            (0.0, "0 dB", egui::Align2::RIGHT_TOP),
        ];

        let inner_x0 = rect.min.x + 1.5;
        let inner_w = (rect.width() - 3.0).max(1.0);
        for &(db, label, align) in marks {
            let norm = dbfs_to_norm(db);
            let x = inner_x0 + inner_w * norm;
            painter.line_segment(
                [egui::pos2(x, rect.min.y), egui::pos2(x, rect.min.y + 3.0)],
                egui::Stroke::new(1.0, tick_color),
            );
            let text_x = if db <= -60.0 {
                rect.min.x
            } else if db >= 0.0 {
                rect.max.x
            } else {
                x
            };
            painter.text(
                egui::pos2(text_x, rect.min.y + 3.5),
                align,
                label,
                font.clone(),
                text_color,
            );
        }
    });
}

/// Draws a rounded horizontal capture ring fill gauge (`0%..=100%`) with a target fill marker tick.
pub fn draw_ring_fill_gauge(ui: &mut egui::Ui, fill_ratio: f32, target_ratio: f32, active: bool) {
    let p = theme::palette(ui);
    let fill = fill_ratio.clamp(0.0, 1.0);
    let target = target_ratio.clamp(0.0, 1.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let label_w = 114.0;
        let bar_w = (ui.available_width() - label_w - 10.0).max(100.0);
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(bar_w, BAR_HEIGHT), egui::Sense::hover());

        let painter = ui.painter_at(rect);
        let rounding = egui::CornerRadius::same(5);
        painter.rect_filled(rect, rounding, p.bg_track);

        let (health_word, health_color) = if !active {
            ("idle", p.fg_muted)
        } else if fill < 0.04 {
            ("Empty", p.error)
        } else if fill > 0.92 {
            ("Full", p.error)
        } else if target > 0.0 && fill < target * 0.45 {
            ("Low", p.warning)
        } else if fill > 0.80 {
            ("High", p.warning)
        } else {
            ("Healthy", p.success)
        };

        if active {
            let inner = rect.shrink(1.5);
            if fill > 0.005 {
                let r = egui::Rect::from_min_max(
                    inner.min,
                    egui::pos2(inner.min.x + inner.width() * fill, inner.max.y),
                );
                painter.rect_filled(r, egui::CornerRadius::same(3), health_color);
            }

            if target > 0.01 && target < 0.99 {
                let x = (inner.min.x + inner.width() * target)
                    .clamp(inner.min.x + 1.5, inner.max.x - 1.5);
                painter.line_segment(
                    [egui::pos2(x, rect.min.y), egui::pos2(x, rect.max.y)],
                    egui::Stroke::new(2.0, p.fg_primary),
                );
            }
        }

        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.0, p.border_subtle),
            egui::StrokeKind::Inside,
        );

        let tooltip = if active {
            if target > 0.01 {
                format!(
                    "Input buffer fill: {:.0}% (target {:.0}% — {health_word}).\nKeeps separate input and output devices smoothly in sync; staying near the tick mark is healthy.",
                    fill * 100.0,
                    target * 100.0
                )
            } else {
                format!("Input buffer fill: {:.0}% ({health_word}).", fill * 100.0)
            }
        } else {
            "Shows how full the input sync buffer is while playing or recording.".to_string()
        };
        resp.on_hover_text(tooltip);

        let (label_text, label_color) = if !active {
            ("Idle".to_string(), p.fg_muted)
        } else {
            (format!("{:.0}% ({health_word})", fill * 100.0), health_color)
        };
        ui.allocate_ui_with_layout(
            egui::vec2(label_w, 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(
                    egui::RichText::new(label_text)
                        .monospace()
                        .size(11.5)
                        .color(label_color),
                );
            },
        );
    });
}

/// Draws a stacked horizontal latency breakdown bar (`Engine` + `Buffer` [+ `Sync Buffer`])
/// paired with crisp KPI tiles underneath.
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
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(bar_w, BAR_HEIGHT), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let rounding = egui::CornerRadius::same(5);
    painter.rect_filled(rect, rounding, p.bg_track);

    if total_ms > 0.001 {
        let inner = rect.shrink(1.5);
        let active_segments: Vec<(f32, egui::Color32)> = [
            (engine_ms, p.info),
            (buffer_ms, p.accent),
            (drift_ms, p.warning),
        ]
        .into_iter()
        .filter(|(ms, _)| *ms > 0.001)
        .collect();

        let seg_gap = 2.0;
        let total_gaps = seg_gap * active_segments.len().saturating_sub(1) as f32;
        let usable_w = (inner.width() - total_gaps).max(1.0);
        let mut x = inner.min.x;

        for (idx, (ms, color)) in active_segments.iter().enumerate() {
            let frac = (*ms / total_ms).clamp(0.0, 1.0);
            let seg_w = if idx + 1 == active_segments.len() {
                (inner.max.x - x).max(2.0)
            } else {
                (usable_w * frac).max(3.0)
            };
            let x_end = (x + seg_w).min(inner.max.x);
            if x_end > x {
                let seg_rect = egui::Rect::from_min_max(
                    egui::pos2(x, inner.min.y),
                    egui::pos2(x_end, inner.max.y),
                );
                painter.rect_filled(seg_rect, egui::CornerRadius::same(3), *color);
                x = x_end + seg_gap;
            }
        }
    }

    painter.rect_stroke(
        rect,
        rounding,
        egui::Stroke::new(1.0, p.border_subtle),
        egui::StrokeKind::Inside,
    );

    let tooltip = if has_input {
        format!(
            "Total Round-Trip: {total_ms:.2} ms\nOutput — Windows Engine: {:.2} ms  |  Buffer: {:.2} ms\nInput — Windows Engine: {:.2} ms  |  Buffer: {:.2} ms\nSync Buffer: {:.2} ms",
            status.output_engine_latency_ms,
            status.output_buffer_latency_ms,
            status.input_engine_latency_ms,
            status.input_buffer_latency_ms,
            status.drift_ring_latency_ms,
        )
    } else {
        format!(
            "Total Output Latency: {total_ms:.2} ms\nWindows Engine: {engine_ms:.2} ms\nAudio Buffer: {buffer_ms:.2} ms"
        )
    };
    resp.on_hover_text(tooltip);

    ui.add_space(8.0);
    let show_drift = has_input && (drift_ms > 0.001 || status.drift_compensation_active);
    let cols = if show_drift { 4 } else { 3 };
    let gap = 8.0;
    let tile_w = ((ui.available_width() - gap * (cols - 1) as f32) / cols as f32).max(96.0);
    // Reserve the same label height in every tile when the sync label wraps.
    let header_height = if show_drift {
        ui.painter()
            .layout(
                "INPUT SYNC BUFFER".to_owned(),
                egui::FontId::new(10.0, theme::semibold_family()),
                p.fg_muted,
                (tile_w - 16.0 - 12.0).max(60.0),
            )
            .size()
            .y
    } else {
        12.0
    };

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        draw_latency_kpi_tile(
            ui,
            tile_w,
            Some(p.info),
            "ENGINE",
            engine_ms,
            p.fg_primary,
            header_height,
        );
        draw_latency_kpi_tile(
            ui,
            tile_w,
            Some(p.accent),
            "BUFFER",
            buffer_ms,
            p.fg_primary,
            header_height,
        );
        if show_drift {
            draw_latency_kpi_tile(
                ui,
                tile_w,
                Some(p.warning),
                "INPUT SYNC BUFFER",
                drift_ms,
                p.fg_primary,
                header_height,
            );
        }
        draw_latency_kpi_tile(
            ui,
            tile_w,
            None,
            if has_input {
                "ROUND-TRIP"
            } else {
                "TOTAL OUTPUT"
            },
            total_ms,
            p.accent,
            header_height,
        );
    });
}

fn draw_latency_kpi_tile(
    ui: &mut egui::Ui,
    width: f32,
    swatch: Option<egui::Color32>,
    label: &str,
    ms: f32,
    value_color: egui::Color32,
    header_height: f32,
) {
    let p = theme::palette(ui);
    let inner_w = (width - 18.0).max(60.0);
    egui::Frame::new()
        .fill(p.bg_elevated)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(theme::ROUND_MD)
        .inner_margin(egui::Margin::symmetric(8, 7))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.allocate_ui_with_layout(
                    egui::vec2(inner_w, header_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if let Some(color) = swatch {
                            let (dot, _) =
                                ui.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.5, color);
                        }
                        ui.add(
                            egui::Label::new(theme::semibold(label).size(10.0).color(p.fg_muted))
                                .wrap(),
                        );
                    },
                );
                ui.label(
                    egui::RichText::new(format!("{ms:.2} ms"))
                        .monospace()
                        .strong()
                        .size(12.5)
                        .color(value_color),
                );
            });
        })
        .response
        .on_hover_text(if label == "INPUT SYNC BUFFER" {
            "Keeps separate input and output devices in sync."
        } else {
            label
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
