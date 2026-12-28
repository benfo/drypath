//! Real-time dBFS peak level meters with smooth ballistic decay and peak-hold indicators.

use std::time::Instant;

use eframe::egui;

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
        let dt = now.saturating_duration_since(self.last_update).as_secs_f32().min(0.25);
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
    ui.horizontal(|ui| {
        ui.add_sized([34.0, 16.0], egui::Label::new(egui::RichText::new(label).strong()));

        let desired_width = (ui.available_width() - 62.0).max(120.0);
        let (rect, _resp) =
            ui.allocate_exact_size(egui::vec2(desired_width, 14.0), egui::Sense::hover());

        let painter = ui.painter_at(rect);
        let rounding = egui::CornerRadius::same(3);

        // Background track
        let bg = if enabled {
            egui::Color32::from_rgb(26, 28, 34)
        } else {
            egui::Color32::from_rgb(32, 33, 38)
        };
        painter.rect_filled(rect, rounding, bg);

        if enabled {
            let norm = dbfs_to_norm(state.display_db());
            let yellow_start = dbfs_to_norm(-12.0);
            let red_start = dbfs_to_norm(-3.0);

            let green_end = norm.min(yellow_start);
            if green_end > 0.0 {
                let r = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.min.x + rect.width() * green_end, rect.max.y),
                );
                painter.rect_filled(r, rounding, egui::Color32::from_rgb(56, 196, 108));
            }

            if norm > yellow_start {
                let yellow_end = norm.min(red_start);
                let r = egui::Rect::from_min_max(
                    egui::pos2(rect.min.x + rect.width() * yellow_start, rect.min.y),
                    egui::pos2(rect.min.x + rect.width() * yellow_end, rect.max.y),
                );
                painter.rect_filled(r, 0, egui::Color32::from_rgb(235, 190, 50));
            }

            if norm > red_start {
                let r = egui::Rect::from_min_max(
                    egui::pos2(rect.min.x + rect.width() * red_start, rect.min.y),
                    egui::pos2(rect.min.x + rect.width() * norm, rect.max.y),
                );
                painter.rect_filled(r, 0, egui::Color32::from_rgb(235, 72, 72));
            }

            // Peak-hold tick mark
            let hold_norm = dbfs_to_norm(state.hold_db());
            if hold_norm > 0.01 {
                let x = rect.min.x + rect.width() * hold_norm;
                let hold_color = if state.hold_db() > -1.0 {
                    egui::Color32::from_rgb(255, 95, 95)
                } else {
                    egui::Color32::from_rgb(235, 240, 248)
                };
                painter.line_segment(
                    [egui::pos2(x, rect.min.y + 1.0), egui::pos2(x, rect.max.y - 1.0)],
                    egui::Stroke::new(2.0, hold_color),
                );
            }
        }

        // Subtle border
        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.0, egui::Color32::from_rgb(55, 58, 68)),
            egui::StrokeKind::Inside,
        );

        let db_text = if !enabled {
            "off".to_string()
        } else if state.display_db() <= MIN_DBFS + 0.1 {
            "-inf dB".to_string()
        } else {
            format!("{:.1} dB", state.display_db())
        };
        ui.add_sized(
            [54.0, 16.0],
            egui::Label::new(egui::RichText::new(db_text).monospace().small()),
        );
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
