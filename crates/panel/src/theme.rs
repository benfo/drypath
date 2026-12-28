//! Clean, neutral desktop theme (Light & Dark) and minimal helpers for `ferric-panel`.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, Sense, Stroke, TextStyle, Vec2,
};

pub struct Palette {
    pub bg_canvas: Color32,
    pub bg_card: Color32,
    pub bg_input: Color32,
    pub bg_input_hover: Color32,
    pub bg_input_active: Color32,
    pub bg_track: Color32,

    pub border_subtle: Color32,
    pub border: Color32,
    pub border_hover: Color32,

    pub fg_primary: Color32,
    pub fg_secondary: Color32,
    pub fg_muted: Color32,

    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_active: Color32,

    pub success: Color32,
    pub warning: Color32,
    pub error: Color32,
    pub info: Color32,
}

pub const DARK: Palette = Palette {
    bg_canvas: Color32::from_rgb(24, 24, 27),
    bg_card: Color32::from_rgb(31, 31, 36),
    bg_input: Color32::from_rgb(39, 39, 45),
    bg_input_hover: Color32::from_rgb(49, 49, 57),
    bg_input_active: Color32::from_rgb(58, 58, 67),
    bg_track: Color32::from_rgb(18, 18, 21),

    border_subtle: Color32::from_rgb(44, 44, 51),
    border: Color32::from_rgb(56, 56, 65),
    border_hover: Color32::from_rgb(78, 78, 90),

    fg_primary: Color32::from_rgb(242, 242, 245),
    fg_secondary: Color32::from_rgb(182, 182, 192),
    fg_muted: Color32::from_rgb(130, 130, 142),

    accent: Color32::from_rgb(47, 124, 246),
    accent_hover: Color32::from_rgb(66, 138, 250),
    accent_active: Color32::from_rgb(36, 104, 214),

    success: Color32::from_rgb(56, 196, 118),
    warning: Color32::from_rgb(230, 172, 60),
    error: Color32::from_rgb(230, 86, 86),
    info: Color32::from_rgb(76, 154, 255),
};

pub const LIGHT: Palette = Palette {
    bg_canvas: Color32::from_rgb(245, 245, 247),
    bg_card: Color32::from_rgb(255, 255, 255),
    bg_input: Color32::from_rgb(248, 248, 250),
    bg_input_hover: Color32::from_rgb(236, 236, 241),
    bg_input_active: Color32::from_rgb(255, 255, 255),
    bg_track: Color32::from_rgb(230, 230, 236),

    border_subtle: Color32::from_rgb(226, 226, 232),
    border: Color32::from_rgb(204, 204, 214),
    border_hover: Color32::from_rgb(168, 168, 180),

    fg_primary: Color32::from_rgb(24, 24, 28),
    fg_secondary: Color32::from_rgb(72, 72, 82),
    fg_muted: Color32::from_rgb(115, 115, 128),

    accent: Color32::from_rgb(37, 99, 235),
    accent_hover: Color32::from_rgb(29, 78, 216),
    accent_active: Color32::from_rgb(30, 64, 175),

    success: Color32::from_rgb(22, 163, 74),
    warning: Color32::from_rgb(194, 120, 3),
    error: Color32::from_rgb(220, 38, 38),
    info: Color32::from_rgb(37, 99, 235),
};

const ROUND_SM: CornerRadius = CornerRadius::same(3);
const ROUND_MD: CornerRadius = CornerRadius::same(4);
const ROUND_LG: CornerRadius = CornerRadius::same(6);

/// Returns the active [`Palette`] for the current Light or Dark theme.
pub fn palette(ui: &egui::Ui) -> &'static Palette {
    if ui.visuals().dark_mode {
        &DARK
    } else {
        &LIGHT
    }
}

/// Installs both Light and Dark styles so egui follows the OS theme and supports live switching.
pub fn install(ctx: &egui::Context) {
    apply_theme(ctx, egui::Theme::Dark, &DARK, true);
    apply_theme(ctx, egui::Theme::Light, &LIGHT, false);
}

fn apply_theme(ctx: &egui::Context, theme: egui::Theme, p: &Palette, dark: bool) {
    ctx.style_mut_of(theme, |style| {
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(16.0, FontFamily::Proportional),
        );
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(12.5, FontFamily::Proportional));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(12.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(11.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(11.5, FontFamily::Monospace),
        );

        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(9.0, 4.0);
        style.spacing.interact_size = Vec2::new(36.0, 22.0);
        style.spacing.icon_width = 14.0;
        style.spacing.icon_spacing = 6.0;
        style.spacing.scroll = egui::style::ScrollStyle {
            floating: false,
            bar_width: 8.0,
            bar_inner_margin: 2.0,
            bar_outer_margin: 2.0,
            ..egui::style::ScrollStyle::solid()
        };

        let mut v = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.override_text_color = Some(p.fg_primary);
        v.weak_text_color = Some(p.fg_muted);
        v.panel_fill = p.bg_canvas;
        v.window_fill = p.bg_card;
        v.window_stroke = Stroke::new(1.0, p.border);
        v.window_corner_radius = ROUND_LG;
        v.menu_corner_radius = ROUND_MD;
        v.faint_bg_color = p.bg_card;
        v.extreme_bg_color = p.bg_track;
        v.text_edit_bg_color = Some(p.bg_input);
        v.warn_fg_color = p.warning;
        v.error_fg_color = p.error;
        v.interact_cursor = Some(egui::CursorIcon::PointingHand);
        v.selection.bg_fill = Color32::from_rgba_unmultiplied(
            p.accent.r(),
            p.accent.g(),
            p.accent.b(),
            if dark { 55 } else { 38 },
        );
        v.selection.stroke = Stroke::new(1.0, p.accent);

        v.widgets.noninteractive.bg_fill = p.bg_card;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border_subtle);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.fg_secondary);
        v.widgets.noninteractive.corner_radius = ROUND_MD;

        for (w, bg, stroke) in [
            (&mut v.widgets.inactive, p.bg_input, p.border),
            (&mut v.widgets.hovered, p.bg_input_hover, p.border_hover),
            (&mut v.widgets.active, p.bg_input_active, p.accent),
            (&mut v.widgets.open, p.bg_input_hover, p.accent),
        ] {
            w.bg_fill = bg;
            w.weak_bg_fill = bg;
            w.bg_stroke = Stroke::new(1.0, stroke);
            w.fg_stroke = Stroke::new(1.0, p.fg_primary);
            w.corner_radius = ROUND_MD;
            w.expansion = 0.0;
        }

        style.visuals = v;
    });
}

/// Crisp section container with a subtle hairline border.
pub fn section(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    let p = palette(ui);
    egui::Frame::new()
        .fill(p.bg_card)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_LG)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(title)
                    .size(11.5)
                    .strong()
                    .color(p.fg_muted),
            );
            ui.add_space(4.0);
            body(ui);
        });
}

/// Crisp collapsible section container (collapsed by default for progressive disclosure).
pub fn collapsible_section(
    ui: &mut egui::Ui,
    id_salt: &str,
    title: &str,
    summary: Option<&str>,
    default_open: bool,
    body: impl FnOnce(&mut egui::Ui),
) {
    let p = palette(ui);
    egui::Frame::new()
        .fill(p.bg_card)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_LG)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut header_text = title.to_string();
            if let Some(s) = summary
                && !s.is_empty()
            {
                header_text = format!("{title}  ·  {s}");
            }
            egui::CollapsingHeader::new(
                egui::RichText::new(header_text)
                    .size(11.5)
                    .strong()
                    .color(p.fg_muted),
            )
            .id_salt(id_salt)
            .default_open(default_open)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(4.0);
                body(ui);
            });
        });
}

/// Subtle tinted inline callout box for contextual advice (warning or info).
pub fn callout(
    ui: &mut egui::Ui,
    accent: Color32,
    title: &str,
    body: impl FnOnce(&mut egui::Ui),
) {
    let dark = ui.visuals().dark_mode;
    let fill = Color32::from_rgba_unmultiplied(
        accent.r(),
        accent.g(),
        accent.b(),
        if dark { 24 } else { 18 },
    );
    let stroke_color = Color32::from_rgba_unmultiplied(
        accent.r(),
        accent.g(),
        accent.b(),
        if dark { 110 } else { 95 },
    );
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke_color))
        .corner_radius(ROUND_MD)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                egui::Label::new(egui::RichText::new(title).strong().size(12.0).color(accent))
                    .wrap(),
            );
            ui.add_space(2.0);
            body(ui);
        });
}

/// Flat right-aligned status indicator (small dot + label) intended for a right-to-left layout.
pub fn status_indicator(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.spacing_mut().item_spacing.x = 6.0;
    // In a right-to-left parent layout, adding the label first places it on the right and
    // places the dot immediately to its left without collapsing available width.
    if ui.layout().main_dir() == egui::Direction::RightToLeft {
        ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(color)).truncate());
        let (dot, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.0, color);
    } else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.0, color);
            ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(color)).truncate());
        });
    }
}

/// Standard accented primary button.
pub fn primary_button(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    let p = palette(ui);
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        if enabled {
            for (state, bg) in [
                (&mut w.inactive, p.accent),
                (&mut w.hovered, p.accent_hover),
                (&mut w.active, p.accent_active),
            ] {
                state.bg_fill = bg;
                state.weak_bg_fill = bg;
                state.bg_stroke = Stroke::new(1.0, p.accent_hover);
                state.fg_stroke = Stroke::new(1.0, Color32::WHITE);
            }
        }
        let text_color = if enabled { Color32::WHITE } else { p.fg_muted };
        ui.add_enabled(
            enabled,
            egui::Button::new(egui::RichText::new(label).color(text_color))
                .corner_radius(ROUND_MD)
                .min_size(Vec2::new(112.0, 24.0)),
        )
    })
    .inner
}

/// Compact neutral segmented control (standard desktop style).
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    let p = palette(ui);
    let mut changed = false;
    egui::Frame::new()
        .fill(p.bg_track)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_MD)
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for &(value, label) in options {
                    let selected = *current == value;
                    let clicked = ui
                        .scope(|ui| {
                            ui.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
                            let w = &mut ui.style_mut().visuals.widgets;
                            let (bg, hover, stroke, fg) = if selected {
                                (
                                    p.bg_input_active,
                                    p.bg_input_active,
                                    Stroke::new(1.0, p.border),
                                    p.fg_primary,
                                )
                            } else {
                                (
                                    Color32::TRANSPARENT,
                                    p.bg_input_hover,
                                    Stroke::NONE,
                                    p.fg_muted,
                                )
                            };
                            w.inactive.weak_bg_fill = bg;
                            w.inactive.bg_stroke = stroke;
                            w.hovered.weak_bg_fill = hover;
                            w.hovered.bg_stroke = stroke;
                            w.active.weak_bg_fill = hover;
                            w.active.bg_stroke = stroke;
                            ui.add(
                                egui::Button::new(egui::RichText::new(label).size(12.0).color(fg))
                                    .corner_radius(ROUND_SM),
                            )
                            .clicked()
                        })
                        .inner;
                    if clicked && !selected {
                        *current = value;
                        changed = true;
                    }
                }
            });
        });
    changed
}
