//! Modern studio-utility theme (Light & Dark), runtime Windows system fonts, and UI helpers.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Sense,
    Stroke, TextStyle, Vec2,
};

pub const SEMIBOLD_FAMILY: &str = "Semibold";

pub const ROUND_SM: CornerRadius = CornerRadius::same(5);
pub const ROUND_MD: CornerRadius = CornerRadius::same(7);
pub const ROUND_LG: CornerRadius = CornerRadius::same(11);
pub const ROUND_PILL: CornerRadius = CornerRadius::same(99);

pub struct Palette {
    pub bg_canvas: Color32,
    pub bg_chrome: Color32,
    pub bg_card: Color32,
    pub bg_elevated: Color32,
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
    bg_canvas: Color32::from_rgb(22, 22, 27),
    bg_chrome: Color32::from_rgb(28, 28, 34),
    bg_card: Color32::from_rgb(33, 33, 40),
    bg_elevated: Color32::from_rgb(24, 24, 30),
    bg_input: Color32::from_rgb(26, 26, 32),
    bg_input_hover: Color32::from_rgb(44, 44, 54),
    bg_input_active: Color32::from_rgb(52, 52, 64),
    bg_track: Color32::from_rgb(14, 14, 17),

    border_subtle: Color32::from_rgb(48, 48, 58),
    border: Color32::from_rgb(64, 64, 78),
    border_hover: Color32::from_rgb(92, 92, 110),

    fg_primary: Color32::from_rgb(244, 244, 248),
    fg_secondary: Color32::from_rgb(186, 186, 198),
    fg_muted: Color32::from_rgb(128, 128, 144),

    // Warm copper-amber accent
    accent: Color32::from_rgb(229, 122, 68),
    accent_hover: Color32::from_rgb(241, 139, 87),
    accent_active: Color32::from_rgb(204, 102, 50),

    success: Color32::from_rgb(52, 204, 126),
    warning: Color32::from_rgb(238, 178, 64),
    error: Color32::from_rgb(238, 92, 92),
    info: Color32::from_rgb(96, 165, 250),
};

pub const LIGHT: Palette = Palette {
    bg_canvas: Color32::from_rgb(245, 245, 247),
    bg_chrome: Color32::from_rgb(255, 255, 255),
    bg_card: Color32::from_rgb(255, 255, 255),
    bg_elevated: Color32::from_rgb(246, 246, 249),
    bg_input: Color32::from_rgb(249, 249, 251),
    bg_input_hover: Color32::from_rgb(238, 238, 244),
    bg_input_active: Color32::from_rgb(255, 255, 255),
    bg_track: Color32::from_rgb(232, 232, 239),

    border_subtle: Color32::from_rgb(228, 228, 235),
    border: Color32::from_rgb(206, 206, 217),
    border_hover: Color32::from_rgb(168, 168, 184),

    fg_primary: Color32::from_rgb(22, 22, 27),
    fg_secondary: Color32::from_rgb(76, 76, 89),
    fg_muted: Color32::from_rgb(120, 120, 136),

    // Rich copper accent calibrated for light surfaces
    accent: Color32::from_rgb(212, 98, 42),
    accent_hover: Color32::from_rgb(192, 84, 32),
    accent_active: Color32::from_rgb(168, 72, 26),

    success: Color32::from_rgb(22, 163, 74),
    warning: Color32::from_rgb(202, 124, 12),
    error: Color32::from_rgb(220, 38, 38),
    info: Color32::from_rgb(37, 99, 235),
};

/// Returns the active [`Palette`] for the current Light or Dark theme.
pub fn palette(ui: &egui::Ui) -> &'static Palette {
    if ui.visuals().dark_mode {
        &DARK
    } else {
        &LIGHT
    }
}

/// Returns a `FontFamily` referencing the Semibold UI typeface.
pub fn semibold_family() -> FontFamily {
    FontFamily::Name(Arc::from(SEMIBOLD_FAMILY))
}

/// Convenience helper for Semibold proportional `RichText`.
pub fn semibold(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).family(semibold_family())
}

/// Installs runtime Windows system fonts plus both Light and Dark styles so egui follows the OS theme.
pub fn install(ctx: &egui::Context) {
    install_system_fonts(ctx);
    apply_theme(ctx, egui::Theme::Dark, &DARK, true);
    apply_theme(ctx, egui::Theme::Light, &LIGHT, false);
}

fn read_first_font(candidates: &[PathBuf]) -> Option<Vec<u8>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(bytes);
        }
    }
    None
}

fn install_system_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let win_fonts = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let local_fonts = std::env::var_os("LOCALAPPDATA").map(|d| {
        PathBuf::from(d)
            .join("Microsoft")
            .join("Windows")
            .join("Fonts")
    });

    let mut proportional_candidates = vec![
        win_fonts.join("segoeui.ttf"),
        win_fonts.join("SegUIVar.ttf"),
    ];
    let mut semibold_candidates = vec![
        win_fonts.join("seguisb.ttf"),
        win_fonts.join("segoeuib.ttf"),
        win_fonts.join("segoeui.ttf"),
    ];
    let mut mono_candidates = Vec::new();
    if let Some(ref local) = local_fonts {
        mono_candidates.push(local.join("CascadiaMono.ttf"));
        mono_candidates.push(local.join("CascadiaCode.ttf"));
    }
    mono_candidates.push(win_fonts.join("CascadiaMono.ttf"));
    mono_candidates.push(win_fonts.join("consola.ttf"));

    // Allow user-installed Segoe UI if present in local fonts as a fallback.
    if let Some(ref local) = local_fonts {
        proportional_candidates.push(local.join("segoeui.ttf"));
        semibold_candidates.push(local.join("seguisb.ttf"));
    }

    let mut semibold_chain = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    if let Some(bytes) = read_first_font(&proportional_candidates) {
        let key = "win_ui_regular".to_string();
        fonts
            .font_data
            .insert(key.clone(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, key.clone());
        semibold_chain.insert(0, key);
    }

    if let Some(bytes) = read_first_font(&semibold_candidates) {
        let key = "win_ui_semibold".to_string();
        fonts
            .font_data
            .insert(key.clone(), Arc::new(FontData::from_owned(bytes)));
        semibold_chain.insert(0, key);
    }

    fonts.families.insert(semibold_family(), semibold_chain);

    if let Some(bytes) = read_first_font(&mono_candidates) {
        let key = "win_ui_mono".to_string();
        fonts
            .font_data
            .insert(key.clone(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, key);
    }

    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context, theme: egui::Theme, p: &Palette, dark: bool) {
    ctx.style_mut_of(theme, |style| {
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::new(16.0, semibold_family()));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(13.0, FontFamily::Proportional));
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
            FontId::new(12.0, FontFamily::Monospace),
        );

        // Explicit section/row gaps add to this base rhythm in egui.
        style.spacing.item_spacing = Vec2::new(8.0, 4.0);
        style.spacing.button_padding = Vec2::new(11.0, 5.0);
        style.spacing.interact_size = Vec2::new(38.0, 28.0);
        style.spacing.combo_height = 260.0;
        style.spacing.icon_width = 16.0;
        style.spacing.icon_spacing = 8.0;
        style.spacing.scroll = egui::style::ScrollStyle {
            floating: false,
            bar_width: 6.0,
            bar_inner_margin: 3.0,
            bar_outer_margin: 3.0,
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
        v.faint_bg_color = p.bg_elevated;
        v.extreme_bg_color = p.bg_track;
        v.text_edit_bg_color = Some(p.bg_input);
        v.warn_fg_color = p.warning;
        v.error_fg_color = p.error;
        v.interact_cursor = Some(egui::CursorIcon::PointingHand);
        v.selection.bg_fill = Color32::from_rgba_unmultiplied(
            p.accent.r(),
            p.accent.g(),
            p.accent.b(),
            if dark { 52 } else { 36 },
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

/// Airy modern card container with soft corners and hairline border.
pub fn section(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    section_with_meta(ui, title, None, None, body);
}

/// Airy modern card container with an uppercase studio header, optional right-aligned monospace
/// metadata, and optional `(?)` help tooltip.
pub fn section_with_meta(
    ui: &mut egui::Ui,
    title: &str,
    meta: Option<&str>,
    help: Option<&str>,
    body: impl FnOnce(&mut egui::Ui),
) {
    let p = palette(ui);
    let upper = title.to_ascii_uppercase();
    egui::Frame::new()
        .fill(p.bg_card)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_LG)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    semibold(&upper)
                        .size(11.5)
                        .color(p.fg_secondary)
                        .extra_letter_spacing(0.5),
                );
                if let Some(tip) = help {
                    help_badge(ui, tip);
                }
                if let Some(m) = meta
                    && !m.is_empty()
                {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(m)
                                .monospace()
                                .size(11.0)
                                .color(p.fg_muted),
                        );
                    });
                }
            });
            ui.add_space(8.0);
            body(ui);
        });
}

/// Quiet circular `?` badge that stays low-contrast at rest and highlights warmly on hover.
pub fn help_badge(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let p = palette(ui);
    let size = Vec2::splat(15.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let hovered = resp.hovered();
    let stroke_color = if hovered {
        p.accent
    } else {
        Color32::from_rgba_unmultiplied(p.fg_muted.r(), p.fg_muted.g(), p.fg_muted.b(), 85)
    };
    let text_color = if hovered {
        p.accent
    } else {
        Color32::from_rgba_unmultiplied(p.fg_muted.r(), p.fg_muted.g(), p.fg_muted.b(), 170)
    };
    let fill = if hovered {
        Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 26)
    } else {
        Color32::TRANSPARENT
    };

    let painter = ui.painter();
    let center = rect.center();
    painter.circle(center, 6.5, fill, Stroke::new(1.0, stroke_color));
    painter.text(
        center + Vec2::new(0.0, 0.2),
        egui::Align2::CENTER_CENTER,
        "?",
        FontId::new(10.0, FontFamily::Proportional),
        text_color,
    );

    resp.on_hover_cursor(egui::CursorIcon::Help)
        .on_hover_text(tooltip)
}

/// Airy collapsible card container without body indentation so form labels stay aligned
/// on the exact same left vertical rail as non-collapsible sections.
pub fn collapsible_section(
    ui: &mut egui::Ui,
    id_salt: &str,
    title: &str,
    summary: Option<&str>,
    default_open: bool,
    body: impl FnOnce(&mut egui::Ui),
) {
    let p = palette(ui);
    let upper = title.to_ascii_uppercase();
    let id = ui.make_persistent_id(id_salt);
    let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
        ui.ctx(),
        id,
        default_open,
    );

    egui::Frame::new()
        .fill(p.bg_card)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_LG)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let open = state.is_open();
            let header_w = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(Vec2::new(header_w, 20.0), Sense::hover());
            let hovered = ui.rect_contains_pointer(rect);
            let title_color = if hovered { p.fg_primary } else { p.fg_muted };

            let mut header_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            header_ui.spacing_mut().item_spacing.x = 6.0;
            let (chev_rect, _) = header_ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
            let c = chev_rect.center();
            let pts = if open {
                vec![
                    egui::pos2(c.x - 4.0, c.y - 2.0),
                    egui::pos2(c.x + 4.0, c.y - 2.0),
                    egui::pos2(c.x, c.y + 3.0),
                ]
            } else {
                vec![
                    egui::pos2(c.x - 2.0, c.y - 4.0),
                    egui::pos2(c.x + 3.0, c.y),
                    egui::pos2(c.x - 2.0, c.y + 4.0),
                ]
            };
            header_ui
                .painter()
                .add(egui::Shape::convex_polygon(pts, title_color, Stroke::NONE));
            header_ui.add(
                egui::Label::new(
                    semibold(&upper)
                        .size(11.0)
                        .color(title_color)
                        .extra_letter_spacing(0.5),
                )
                .selectable(false),
            );
            if let Some(s) = summary
                && !s.is_empty()
            {
                header_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(s)
                                .monospace()
                                .size(11.0)
                                .color(p.fg_muted),
                        )
                        .selectable(false),
                    );
                });
            }
            let resp = ui.interact(rect, id.with("header_toggle"), Sense::click());
            if resp.clicked() {
                state.toggle(ui);
            }
            let _ = resp.on_hover_cursor(egui::CursorIcon::PointingHand);

            if state.is_open() {
                ui.add_space(12.0);
                body(ui);
            }
            state.store(ui.ctx());
        });
}

/// Unified 2-column form row primitive guaranteeing identical left-rail alignment,
/// vertical label centering on the first control line, and predictable vertical height.
pub fn form_row(
    ui: &mut egui::Ui,
    label_w: f32,
    col_gap: f32,
    label: &str,
    help: Option<&str>,
    body: impl FnOnce(&mut egui::Ui, f32),
) {
    let p = palette(ui);
    let row_h = ui.spacing().interact_size.y;
    let orig_item_spacing_x = ui.spacing().item_spacing.x;
    let total_w = ui.available_width();
    let ctrl_w = (total_w - label_w - col_gap).max(160.0);

    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let (label_rect, _) = ui.allocate_exact_size(Vec2::new(label_w, row_h), Sense::hover());
        let mut label_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(label_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        label_ui.spacing_mut().item_spacing.x = 6.0;
        label_ui.label(egui::RichText::new(label).color(p.fg_secondary));
        if let Some(tip) = help {
            help_badge(&mut label_ui, tip);
        }

        ui.add_space(col_gap);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.x = orig_item_spacing_x;
            ui.set_width(ctrl_w);
            ui.set_max_width(ctrl_w);
            ui.set_min_height(row_h);
            body(ui, ctrl_w);
        });
    });
}

/// Standalone tinted banner card with a crisp left accent stripe for contextual guidance.
pub fn banner_callout(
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
        if dark { 20 } else { 14 },
    );
    let stroke_color = Color32::from_rgba_unmultiplied(
        accent.r(),
        accent.g(),
        accent.b(),
        if dark { 72 } else { 64 },
    );
    let frame_resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke_color))
        .corner_radius(ROUND_LG)
        .inner_margin(Margin {
            left: 18,
            right: 16,
            top: 13,
            bottom: 13,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(semibold(title).size(13.0).color(accent)).wrap());
            ui.add_space(4.0);
            body(ui);
        });

    // Paint a clean rounded vertical accent bar inside the left edge of the banner.
    let r = frame_resp.response.rect;
    let stripe = egui::Rect::from_min_max(
        egui::pos2(r.min.x + 5.0, r.min.y + 8.0),
        egui::pos2(r.min.x + 8.5, r.max.y - 8.0),
    );
    ui.painter()
        .rect_filled(stripe, CornerRadius::same(2), accent);
}

pub const KPI_GAP: f32 = 8.0;

#[derive(Default)]
pub struct KpiTile<'a> {
    pub label: &'a str,
    pub help: Option<&'a str>,
    pub marker: Option<Color32>,
    pub subtitle: Option<&'a str>,
    pub header_height: f32,
}

/// Shared value typography for Audio and Diagnostics KPI cards.
pub fn kpi_value(text: impl Into<String>, color: Color32) -> egui::RichText {
    egui::RichText::new(text)
        .monospace()
        .strong()
        .size(12.5)
        .color(color)
}

/// Recessed KPI tile with shared baselines and an optional, fully collapsible subtitle row.
pub fn kpi_tile(
    ui: &mut egui::Ui,
    width: f32,
    tile: KpiTile<'_>,
    header_extra: impl FnOnce(&mut egui::Ui),
    value: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let p = palette(ui);
    // Shared 8px horizontal / 7px vertical padding, plus the 1px frame stroke.
    let inner_w = (width - 18.0).max(60.0);
    let subtitle = tile.subtitle.filter(|text| !text.trim().is_empty());
    let header_height = tile.header_height.max(16.0);
    let inner_h = header_height + 2.0 + 20.0 + if subtitle.is_some() { 16.0 } else { 0.0 };
    egui::Frame::new()
        .fill(p.bg_elevated)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_MD)
        .inner_margin(Margin::symmetric(8, 7))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, inner_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.spacing_mut().item_spacing.y = 2.0;

                    // Line 1: fixed-height header row (label + optional help + optional action)
                    kpi_row(ui, inner_w, header_height, |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.spacing_mut().interact_size.y = 16.0;
                        ui.spacing_mut().button_padding = Vec2::new(4.0, 0.0);
                        if let Some(color) = tile.marker {
                            let (dot, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.5, color);
                        }
                        ui.add(
                            egui::Label::new(semibold(tile.label).size(10.0).color(p.fg_muted))
                                .wrap(),
                        );
                        if let Some(tip) = tile.help {
                            help_badge(ui, tip);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            header_extra(ui);
                        });
                    });

                    // Line 2: fixed-height primary value row
                    kpi_row(ui, inner_w, 20.0, value);

                    // Line 3: fixed-height muted subtitle row
                    if let Some(subtitle) = subtitle {
                        kpi_row(ui, inner_w, 14.0, |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(subtitle)
                                        .monospace()
                                        .size(11.0)
                                        .color(p.fg_muted),
                                )
                                .truncate(),
                            );
                        });
                    }
                },
            );
        })
        .response
}

fn kpi_row(ui: &mut egui::Ui, width: f32, height: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    let (_, rect) = ui.allocate_space(Vec2::new(width, height));
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    add_contents(&mut row_ui);
}

/// Soft tinted status pill (dot + label) for the pinned top bar.
pub fn status_pill(ui: &mut egui::Ui, text: &str, color: Color32, tooltip: Option<&str>) {
    let dark = ui.visuals().dark_mode;
    let fill = Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        if dark { 32 } else { 22 },
    );
    let stroke = Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        if dark { 52 } else { 44 },
    );

    let max_pill_w = ui.available_width().max(48.0);
    let pad_x = 10.0;
    let dot_r = 3.2;
    let dot_w = 7.0;
    let gap = 6.0;
    let max_text_w = (max_pill_w - pad_x * 2.0 - dot_w - gap).max(24.0);

    let font_id = FontId::new(12.0, semibold_family());
    let mut job = egui::text::LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat::simple(font_id, color),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: max_text_w,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.fonts_mut(|f| f.layout_job(job));

    let pill_w = (pad_x * 2.0 + dot_w + gap + galley.size().x).min(max_pill_w);
    let pill_h = (galley.size().y + 8.0).max(24.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(pill_w, pill_h), Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            ROUND_PILL,
            fill,
            Stroke::new(1.0, stroke),
            egui::StrokeKind::Inside,
        );
        let dot_center = egui::pos2(rect.min.x + pad_x + dot_w * 0.5, rect.center().y);
        painter.circle_filled(dot_center, dot_r, color);
        let text_pos = egui::pos2(
            rect.min.x + pad_x + dot_w + gap,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, color);
    }

    if let Some(tip) = tooltip {
        resp.on_hover_text(tip);
    }
}

/// Warm primary action button.
pub fn primary_button(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    let p = palette(ui);
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        if enabled {
            for (state, bg, border) in [
                (&mut w.inactive, p.accent, p.accent),
                (&mut w.hovered, p.accent_hover, p.accent_hover),
                (&mut w.active, p.accent_active, p.accent_active),
            ] {
                state.bg_fill = bg;
                state.weak_bg_fill = bg;
                state.bg_stroke = Stroke::new(1.0, border);
                state.fg_stroke = Stroke::new(1.0, Color32::WHITE);
            }
        }
        let text_color = if enabled { Color32::WHITE } else { p.fg_muted };
        ui.add_enabled(
            enabled,
            egui::Button::new(semibold(label).size(13.0).color(text_color))
                .corner_radius(ROUND_MD)
                .min_size(Vec2::new(118.0, 30.0)),
        )
    })
    .inner
}

/// Clean secondary button matching the primary button's height.
pub fn secondary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let p = palette(ui);
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(13.0).color(p.fg_primary))
            .corner_radius(ROUND_MD)
            .min_size(Vec2::new(0.0, 30.0)),
    )
}

/// Clean compact pill/track segmented control with generous click targets.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let mut changed = false;
    egui::Frame::new()
        .fill(p.bg_track)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(ROUND_MD)
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                for &(value, label) in options {
                    let selected = *current == value;
                    let clicked = ui
                        .scope(|ui| {
                            ui.spacing_mut().button_padding = Vec2::new(12.0, 4.0);
                            let w = &mut ui.style_mut().visuals.widgets;
                            let active_bg = if dark { p.bg_input_active } else { p.bg_card };
                            let active_border = if dark { p.border_hover } else { p.border };
                            let (bg, hover, stroke, fg) = if selected {
                                (
                                    active_bg,
                                    active_bg,
                                    Stroke::new(1.0, active_border),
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
                            let text = if selected {
                                semibold(label).size(12.5).color(fg)
                            } else {
                                egui::RichText::new(label).size(12.5).color(fg)
                            };
                            ui.add(egui::Button::new(text).corner_radius(ROUND_SM))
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

#[cfg(test)]
mod kpi_tests {
    use super::*;

    #[test]
    fn cards_collapse_missing_subtitles_and_allow_wrapped_headers() {
        let ctx = egui::Context::default();
        install(&ctx);
        for _ in 0..3 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                for (label, subtitle, marker, header_height, expected_height) in [
                    ("MODE", Some("48000 Hz"), None, 16.0, 70.0),
                    ("ENGINE", None, Some(DARK.info), 16.0, 54.0),
                    ("BUFFER", Some(""), None, 16.0, 54.0),
                    ("TOTAL OUTPUT", Some("  "), None, 16.0, 54.0),
                    ("INPUT SYNC BUFFER", None, Some(DARK.warning), 28.0, 66.0),
                ] {
                    let response = kpi_tile(
                        ui,
                        112.0,
                        KpiTile {
                            label,
                            subtitle,
                            marker,
                            header_height,
                            help: None,
                        },
                        |_| {},
                        |ui| {
                            ui.label(kpi_value("3.00 ms", DARK.fg_primary));
                        },
                    );
                    assert!(
                        (response.rect.width() - 112.0).abs() <= 0.5,
                        "{label}: {:?}",
                        response.rect
                    );
                    assert!(
                        (response.rect.height() - expected_height).abs() <= 0.5,
                        "{label}: {:?}",
                        response.rect
                    );
                }
            });
            output.textures_delta.clear();
        }
    }
}
