#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod advisor;
mod backend;
mod meters;
mod theme;

use std::time::Duration;

use eframe::egui;
use ferric_common::config::{config_path, load_config};
use ferric_common::constants::SUPPORTED_SAMPLE_RATES;
use ferric_common::{
    AudioMode, DRIVER_NAME, DriverConfig, DriverStatus, EndpointDirection, EndpointInfo,
    HostProfileOverride, PANEL_WINDOW_TITLE, SampleType, TelemetrySample,
};

use crate::advisor::{AdviceSeverity, evaluate_latency_advice, open_windows_sound_settings};
use crate::backend::{PanelBackend, PanelCommand, PanelEvent};
use crate::meters::{MeterState, draw_peak_meter};

const BUFFER_PRESETS: &[u32] = &[32, 48, 64, 96, 128, 192, 256, 384, 512, 1024];

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([600.0, 560.0])
            .with_min_inner_size([500.0, 380.0])
            .with_title(PANEL_WINDOW_TITLE),
        ..Default::default()
    };

    eframe::run_native(
        PANEL_WINDOW_TITLE,
        options,
        Box::new(|cc| Ok(Box::new(FerricPanelApp::new(cc.egui_ctx.clone())))),
    )
}

struct FerricPanelApp {
    backend: PanelBackend,
    /// Full persisted config including `host_profiles`.
    stored_config: DriverConfig,
    /// Currently selected profile scope (`None` = Global Defaults, `Some(exe)` = per-host profile).
    editing_profile: Option<String>,
    /// Effective settings currently shown in the UI controls for `editing_profile`.
    editor: DriverConfig,
    /// Text field in Advanced -> Per-Host Profiles for creating a new profile offline.
    new_profile_name: String,
    status: Option<DriverStatus>,
    devices: Vec<EndpointInfo>,
    telemetry: TelemetrySample,
    meter_in: MeterState,
    meter_out: MeterState,
    status_message: String,
    status_is_error: bool,
    dirty: bool,
    advanced_default_open: bool,
}

impl FerricPanelApp {
    fn new(ctx: egui::Context) -> Self {
        theme::install(&ctx);
        let stored_config = load_config();
        let editor = stored_config.global_only();
        Self {
            backend: PanelBackend::spawn(ctx),
            stored_config,
            editing_profile: None,
            editor,
            new_profile_name: String::new(),
            status: None,
            devices: Vec::new(),
            telemetry: TelemetrySample::default(),
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            status_message: format!("Config: {}", config_path().display()),
            status_is_error: false,
            dirty: false,
            advanced_default_open: false,
        }
    }

    /// Commits current `self.editor` values into `self.stored_config` for the active scope.
    fn commit_editor_to_stored(&mut self) {
        match &self.editing_profile {
            None => {
                self.stored_config.apply_global_settings(&self.editor);
            }
            Some(profile_key) => {
                let global = self.stored_config.global_only();
                let existing = self.stored_config.host_profiles.get(profile_key);
                let updated = HostProfileOverride::from_effective(&global, existing, &self.editor);
                self.stored_config
                    .host_profiles
                    .insert(profile_key.clone(), updated);
            }
        }
    }

    /// Switches which scope (`None` = Global, `Some(key)` = host profile) is loaded in `self.editor`,
    /// preserving any unsaved changes made in the previous scope.
    fn select_profile_scope(&mut self, next_scope: Option<String>) {
        if self.editing_profile == next_scope {
            return;
        }
        if self.dirty {
            self.commit_editor_to_stored();
        }
        self.editing_profile = next_scope.clone();
        self.editor = self.stored_config.resolve_for_host(next_scope.as_deref()).0;
    }

    /// Creates (or selects an existing) per-host profile for `raw_name`.
    /// If the user already made unsaved edits while on Global Defaults, those edits are captured
    /// into the new profile without modifying Global Defaults.
    fn create_or_select_profile(&mut self, raw_name: &str) {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some((existing_key, _)) = self.stored_config.find_host_profile(trimmed) {
            let key = existing_key.to_string();
            self.select_profile_scope(Some(key));
            return;
        }

        let global = self.stored_config.global_only();
        let initial = if self.dirty && self.editing_profile.is_none() {
            let core = HostProfileOverride::from_core_settings(&self.editor);
            HostProfileOverride::from_effective(&global, Some(&core), &self.editor)
        } else {
            if self.dirty {
                self.commit_editor_to_stored();
            }
            HostProfileOverride::from_core_settings(&global)
        };
        let key = trimmed.to_string();
        self.stored_config.host_profiles.insert(key.clone(), initial);
        self.editing_profile = Some(key.clone());
        self.editor = self.stored_config.resolve_for_host(Some(&key)).0;
        self.dirty = false;
        self.status_message = format!("Saving profile for {key}...");
        self.status_is_error = false;
        self.backend
            .send(PanelCommand::ApplyConfig(self.stored_config.clone()));
    }

    fn delete_profile(&mut self, key: &str) {
        if self.stored_config.remove_host_profile(key) {
            if self
                .editing_profile
                .as_deref()
                .is_some_and(|cur| cur.eq_ignore_ascii_case(key))
            {
                self.editing_profile = None;
                self.editor = self.stored_config.global_only();
            }
            self.dirty = false;
            self.status_message = format!("Removing profile for {key}...");
            self.status_is_error = false;
            self.backend
                .send(PanelCommand::ApplyConfig(self.stored_config.clone()));
        }
    }

    fn drain_events(&mut self) {
        while let Some(event) = self.backend.try_recv() {
            match event {
                PanelEvent::Connected {
                    status,
                    config,
                    devices,
                } => {
                    let host = status
                        .active_host
                        .clone()
                        .unwrap_or_else(|| "ASIO Host".to_string());
                    let active_profile = status.active_profile.clone();
                    self.status = Some(status);
                    if !self.dirty {
                        self.stored_config = config;
                        self.editing_profile = active_profile.clone();
                        self.editor = self
                            .stored_config
                            .resolve_for_host(active_profile.as_deref())
                            .0;
                    }
                    self.devices = devices;
                    self.status_message = format!("Connected to {host} via Named Pipe IPC.");
                    self.status_is_error = false;
                }
                PanelEvent::Disconnected => {
                    self.status = None;
                    self.telemetry = TelemetrySample::default();
                    self.status_message =
                        format!("Driver offline — editing {}", config_path().display());
                    self.status_is_error = false;
                }
                PanelEvent::StatusUpdated(status) => self.status = Some(status),
                PanelEvent::DevicesUpdated(devices) => self.devices = devices,
                PanelEvent::TelemetryUpdated(sample) => self.telemetry = sample,
                PanelEvent::ApplyResult(Ok(msg)) => {
                    self.dirty = false;
                    self.status_message = msg;
                    self.status_is_error = false;
                }
                PanelEvent::ApplyResult(Err(err)) => {
                    self.status_message = err;
                    self.status_is_error = true;
                }
            }
        }
    }

    fn selected_device_label(&self, dir: EndpointDirection, id: Option<&str>) -> String {
        match id {
            None => match dir {
                EndpointDirection::Output => {
                    if let Some(def) = self
                        .devices
                        .iter()
                        .find(|d| d.direction == dir && d.is_default)
                    {
                        format!("System Default ({})", def.name)
                    } else {
                        "System Default".to_string()
                    }
                }
                EndpointDirection::Input => "Disabled (Output Only)".to_string(),
            },
            Some(sel_id) => self
                .devices
                .iter()
                .find(|d| d.direction == dir && d.id == sel_id)
                .map(format_endpoint_label)
                .unwrap_or_else(|| format!("Saved Device ({sel_id})")),
        }
    }

    fn selected_output_endpoint(&self) -> Option<&EndpointInfo> {
        match self.editor.output_device_id.as_deref() {
            Some(id) => self
                .devices
                .iter()
                .find(|d| d.direction == EndpointDirection::Output && d.id == id),
            None => self
                .devices
                .iter()
                .find(|d| d.direction == EndpointDirection::Output && d.is_default),
        }
    }

    /// True if `self.status` belongs to the exact scope currently shown in `self.editor`.
    fn status_matches_editing_scope(&self) -> Option<&DriverStatus> {
        let st = self.status.as_ref()?;
        match (&self.editing_profile, &st.active_profile) {
            (None, None) => Some(st),
            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => Some(st),
            _ => None,
        }
    }

    fn render_footer(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let footer_frame = egui::Frame::new()
            .fill(p.bg_card)
            .inner_margin(egui::Margin::symmetric(14, 10));

        egui::Panel::bottom("ferric_footer")
            .frame(footer_frame)
            .resizable(false)
            .show_separator_line(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let apply_label = if self.status.is_some() {
                        "Apply & Save"
                    } else {
                        "Save Configuration"
                    };
                    if theme::primary_button(ui, self.dirty, apply_label).clicked() {
                        self.commit_editor_to_stored();
                        self.backend
                            .send(PanelCommand::ApplyConfig(self.stored_config.clone()));
                    }

                    let reset_label = if self.editing_profile.is_some() {
                        "Reset to Global"
                    } else {
                        "Reset Defaults"
                    };
                    if ui.button(reset_label).clicked() {
                        if let Some(key) = self.editing_profile.clone() {
                            self.editor = self.stored_config.global_only();
                            self.stored_config
                                .host_profiles
                                .insert(key.clone(), HostProfileOverride::default());
                            self.status_message =
                                format!("Profile '{key}' reset to Global Defaults (unsaved)");
                        } else {
                            self.editor = DriverConfig::default();
                            self.status_message = "Global defaults restored (unsaved)".to_string();
                        }
                        self.dirty = true;
                        self.status_is_error = false;
                    }
                });

                ui.add_space(4.0);
                let msg_color = if self.status_is_error {
                    p.error
                } else {
                    p.fg_muted
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&self.status_message)
                            .small()
                            .color(msg_color),
                    )
                    .wrap(),
                );
            });
    }

    fn render_header(&self, ui: &mut egui::Ui, p: &theme::Palette) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.heading(DRIVER_NAME);
                ui.label(
                    egui::RichText::new("Direct WASAPI low-latency ASIO driver")
                        .small()
                        .color(p.fg_muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(status) = &self.status {
                    let host = status.active_host.as_deref().unwrap_or("ASIO Host");
                    let (text, color) = if status.exclusive_released_for_idle {
                        (format!("Standby • {host}"), p.warning)
                    } else if status.fallback_reason.is_some() {
                        (format!("Fallback • {host}"), p.warning)
                    } else if status.streaming {
                        (format!("Streaming • {host}"), p.success)
                    } else {
                        (format!("Connected • {host}"), p.info)
                    };
                    theme::status_indicator(ui, &text, color);
                } else {
                    theme::status_indicator(ui, "Offline", p.fg_muted);
                }
            });
        });
    }

    fn render_telemetry_section(&self, ui: &mut egui::Ui, p: &theme::Palette) {
        let has_input = self.editor.input_device_id.is_some()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        theme::section(ui, "Telemetry", |ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some(status) = &self.status {
                    let mode_str = match status.negotiated_mode {
                        AudioMode::Shared => "Shared",
                        AudioMode::Exclusive => "Exclusive",
                    };
                    ui.weak("Mode:");
                    if status.fallback_reason.is_some() {
                        ui.colored_label(
                            p.warning,
                            egui::RichText::new(format!("{mode_str} (fallback)")).strong(),
                        );
                    } else {
                        ui.strong(mode_str);
                    }
                    ui.weak("·");

                    if has_input {
                        let rt_ms = status.input_latency_ms + status.output_latency_ms;
                        ui.weak("In:");
                        ui.strong(format!("{:.2} ms", status.input_latency_ms));
                        ui.weak("·");

                        ui.weak("Out:");
                        ui.strong(format!("{:.2} ms", status.output_latency_ms));
                        ui.weak("·");

                        ui.weak("RT:");
                        ui.strong(format!("{rt_ms:.2} ms"));
                        ui.weak("·");
                    } else {
                        ui.weak("Out:");
                        ui.strong(format!("{:.2} ms", status.output_latency_ms));
                        ui.weak("·");
                    }

                    ui.weak("Xruns:");
                    let xrun_color = if status.xruns == 0 {
                        p.success
                    } else {
                        p.error
                    };
                    ui.colored_label(
                        xrun_color,
                        egui::RichText::new(status.xruns.to_string()).strong(),
                    );
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Activates automatically when an ASIO host loads Ferric Audio.",
                            )
                            .color(p.fg_muted),
                        )
                        .wrap(),
                    );
                }
            });

            ui.add_space(8.0);
            let connected = self.status.is_some();
            draw_peak_meter(ui, "Out", &self.meter_out, connected);
            if has_input {
                ui.add_space(4.0);
                draw_peak_meter(ui, "In", &self.meter_in, connected);
            }
        });
    }

    fn render_profile_bar(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let connected_host = self.status.as_ref().and_then(|s| s.active_host.clone());
        let has_profiles = !self.stored_config.host_profiles.is_empty();

        // Progressive disclosure: stay hidden when offline with no custom profiles yet.
        if connected_host.is_none() && !has_profiles {
            return;
        }

        let host_has_profile = connected_host
            .as_deref()
            .is_some_and(|h| self.stored_config.find_host_profile(h).is_some());

        ui.horizontal_wrapped(|ui| {
            if !has_profiles && let Some(host) = &connected_host {
                ui.label(
                    egui::RichText::new(format!("Using Global Defaults for {host}"))
                        .small()
                        .color(p.fg_muted),
                );
                if ui
                    .small_button("+ Custom Profile")
                    .on_hover_text(format!("Create dedicated audio profile for {host}"))
                    .clicked()
                {
                    self.create_or_select_profile(host);
                }
                return;
            }

            ui.label(egui::RichText::new("Profile").small().color(p.fg_muted));
            let selected_label = self
                .editing_profile
                .as_deref()
                .unwrap_or("Global Defaults")
                .to_string();
            let mut next_scope = self.editing_profile.clone();
            let profile_keys: Vec<String> =
                self.stored_config.host_profiles.keys().cloned().collect();

            egui::ComboBox::from_id_salt("profile_scope_selector")
                .width(190.0)
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut next_scope, None, "Global Defaults");
                    for key in &profile_keys {
                        let active_tag = connected_host
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(key));
                        let label = if active_tag {
                            format!("{key} (Active)")
                        } else {
                            key.clone()
                        };
                        ui.selectable_value(&mut next_scope, Some(key.clone()), label);
                    }
                });

            if next_scope != self.editing_profile {
                self.select_profile_scope(next_scope);
            }

            if let Some(current_key) = self.editing_profile.clone() {
                if ui.small_button("Remove").clicked() {
                    self.delete_profile(&current_key);
                }
            } else if let Some(host) = &connected_host
                && !host_has_profile
                && ui
                    .small_button("+ Create Profile")
                    .on_hover_text(format!("Create dedicated audio profile for {host}"))
                    .clicked()
            {
                self.create_or_select_profile(host);
            }
        });
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
    }

    fn render_configuration_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        theme::section(ui, "Audio", |ui| {
            self.render_profile_bar(ui, p);

            let scope_status = self.status_matches_editing_scope().cloned();
            let content_w = ui.available_width();
            const LABEL_COL_W: f32 = 96.0;
            const GRID_COL_GAP: f32 = 12.0;
            const REFRESH_BTN_W: f32 = 68.0;
            let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(180.0);
            let output_combo_w = (ctrl_w - REFRESH_BTN_W - 8.0).max(140.0);

            egui::Grid::new("ferric_settings_grid")
                .num_columns(2)
                .min_col_width(LABEL_COL_W)
                .spacing([GRID_COL_GAP, 8.0])
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("WASAPI Mode").color(p.fg_secondary));
                    if theme::segmented(
                        ui,
                        &mut self.editor.mode,
                        &[
                            (AudioMode::Shared, "Shared (IAudioClient3)"),
                            (AudioMode::Exclusive, "Exclusive (Bit-Perfect)"),
                        ],
                    ) {
                        self.dirty = true;
                    }
                    ui.end_row();

                    let row_h = ui.spacing().interact_size.y;

                    ui.label(egui::RichText::new("Output Device").color(p.fg_secondary));
                    ui.allocate_ui_with_layout(
                        egui::vec2(ctrl_w, row_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let out_label = self.selected_device_label(
                                EndpointDirection::Output,
                                self.editor.output_device_id.as_deref(),
                            );
                            ui.allocate_ui(egui::vec2(output_combo_w, row_h), |ui| {
                                ui.set_max_width(output_combo_w);
                                egui::ComboBox::from_id_salt("output_device")
                                    .width(output_combo_w)
                                    .truncate()
                                    .selected_text(&out_label)
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_value(
                                                &mut self.editor.output_device_id,
                                                None,
                                                "System Default",
                                            )
                                            .changed()
                                        {
                                            self.dirty = true;
                                        }
                                        for ep in self
                                            .devices
                                            .iter()
                                            .filter(|d| d.direction == EndpointDirection::Output)
                                        {
                                            if ui
                                                .selectable_value(
                                                    &mut self.editor.output_device_id,
                                                    Some(ep.id.clone()),
                                                    format_endpoint_label(ep),
                                                )
                                                .changed()
                                            {
                                                self.dirty = true;
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text(&out_label);
                            });
                            if ui.button("Refresh").clicked() {
                                self.backend.send(PanelCommand::RefreshDevices);
                            }
                        },
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("Input Device").color(p.fg_secondary));
                    let in_label = self.selected_device_label(
                        EndpointDirection::Input,
                        self.editor.input_device_id.as_deref(),
                    );
                    ui.allocate_ui(egui::vec2(ctrl_w, row_h), |ui| {
                        ui.set_max_width(ctrl_w);
                        egui::ComboBox::from_id_salt("input_device")
                            .width(ctrl_w)
                            .truncate()
                            .selected_text(&in_label)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_value(
                                        &mut self.editor.input_device_id,
                                        None,
                                        "Disabled (Output Only)",
                                    )
                                    .changed()
                                {
                                    self.dirty = true;
                                }
                                for ep in self
                                    .devices
                                    .iter()
                                    .filter(|d| d.direction == EndpointDirection::Input)
                                {
                                    if ui
                                        .selectable_value(
                                            &mut self.editor.input_device_id,
                                            Some(ep.id.clone()),
                                            format_endpoint_label(ep),
                                        )
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            })
                            .response
                            .on_hover_text(&in_label);
                    });
                    ui.end_row();

                    ui.label(egui::RichText::new("Buffer Size").color(p.fg_secondary));
                    ui.allocate_ui_with_layout(
                        egui::vec2(ctrl_w, row_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                egui::ComboBox::from_id_salt("buffer_frames")
                                    .width(124.0)
                                    .selected_text(format!("{} frames", self.editor.buffer_frames))
                                    .show_ui(ui, |ui| {
                                        for &frames in BUFFER_PRESETS {
                                            if ui
                                                .selectable_value(
                                                    &mut self.editor.buffer_frames,
                                                    frames,
                                                    format!("{frames} frames"),
                                                )
                                                .changed()
                                            {
                                                self.dirty = true;
                                            }
                                        }
                                    });
                                if let Some(status) = &scope_status {
                                    let actual = status.actual_period_frames;
                                    let ms = (actual as f32) * 1000.0
                                        / (status.sample_rate.max(1) as f32);
                                    let note = if actual != self.editor.buffer_frames {
                                        format!("Negotiated: {actual}f ({ms:.2} ms)")
                                    } else {
                                        format!("Actual: {actual}f ({ms:.2} ms)")
                                    };
                                    ui.weak(note);
                                } else if let Some(ep) = self.selected_output_endpoint()
                                    && let (Some(min_p), Some(max_p)) =
                                        (ep.min_period_frames, ep.max_period_frames)
                                {
                                    ui.weak(format!("Shared range: {min_p}–{max_p}f"));
                                }
                            });
                        },
                    );
                    ui.end_row();
                });

            // Conditional Inline Latency Advisor (hidden completely when latency is optimal).
            let advice = evaluate_latency_advice(
                &self.editor,
                scope_status.as_ref(),
                self.selected_output_endpoint(),
            );
            if let Some(advice) = advice {
                ui.add_space(10.0);
                let accent = match advice.severity {
                    AdviceSeverity::Warning => p.warning,
                    AdviceSeverity::Info => p.info,
                };
                theme::callout(ui, accent, &advice.title, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&advice.message)
                                .small()
                                .color(p.fg_secondary),
                        )
                        .wrap(),
                    );
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let settings_label = if advice.open_classic_sound_cpl {
                            "Open Sound Control Panel"
                        } else {
                            "Windows Sound Settings"
                        };
                        if ui.small_button(settings_label).clicked()
                            && let Err(err) =
                                open_windows_sound_settings(advice.open_classic_sound_cpl)
                        {
                            self.status_message = err;
                            self.status_is_error = true;
                        }
                        if advice.suggest_exclusive
                            && ui.small_button("Switch to Exclusive").clicked()
                        {
                            self.editor.mode = AudioMode::Exclusive;
                            self.dirty = true;
                        }
                    });
                });
            }
        });
    }

    fn render_advanced_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let mut parts = vec![
            format!("{} Hz", self.editor.sample_rate),
            format!("{:?}", self.editor.sample_type),
        ];
        if self.editor.mode == AudioMode::Exclusive {
            if self.editor.exclusive_fallback_to_shared {
                parts.push("Fallback".to_string());
            }
            if self.editor.auto_release_exclusive {
                parts.push("Auto-Release".to_string());
            }
        }
        let summary = parts.join(", ");
        let scope_status = self.status_matches_editing_scope().cloned();
        let is_exclusive = self.editor.mode == AudioMode::Exclusive;
        let has_input = self.editor.input_device_id.is_some();

        theme::collapsible_section(
            ui,
            "ferric_advanced",
            "Advanced",
            Some(&summary),
            self.advanced_default_open,
            |ui| {
            let content_w = ui.available_width();
            const LABEL_COL_W: f32 = 96.0;
            const GRID_COL_GAP: f32 = 12.0;
            let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(180.0);

            egui::Grid::new("ferric_advanced_grid")
                .num_columns(2)
                .min_col_width(LABEL_COL_W)
                .spacing([GRID_COL_GAP, 8.0])
                .show(ui, |ui| {
                    let row_h = ui.spacing().interact_size.y;
                    ui.label(egui::RichText::new("Sample Rate").color(p.fg_secondary));
                    ui.allocate_ui_with_layout(
                        egui::vec2(ctrl_w, row_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                egui::ComboBox::from_id_salt("sample_rate")
                                    .width(124.0)
                                    .selected_text(format!("{} Hz", self.editor.sample_rate))
                                    .show_ui(ui, |ui| {
                                        for &rate in SUPPORTED_SAMPLE_RATES {
                                            if ui
                                                .selectable_value(
                                                    &mut self.editor.sample_rate,
                                                    rate,
                                                    format!("{rate} Hz"),
                                                )
                                                .changed()
                                            {
                                                self.dirty = true;
                                            }
                                        }
                                    });
                                if let Some(status) = &scope_status {
                                    ui.weak(format!("Active: {} Hz", status.sample_rate));
                                } else if self.editor.mode == AudioMode::Shared {
                                    ui.weak("Uses Windows mix rate");
                                }
                            });
                        },
                    );
                    ui.end_row();

                    ui.label(egui::RichText::new("Sample Format").color(p.fg_secondary));
                    egui::ComboBox::from_id_salt("sample_type")
                        .width(124.0)
                        .selected_text(format!("{:?}", self.editor.sample_type))
                        .show_ui(ui, |ui| {
                            for st in [SampleType::Float32, SampleType::Int24, SampleType::Int16] {
                                if ui
                                    .selectable_value(
                                        &mut self.editor.sample_type,
                                        st,
                                        format!("{st:?}"),
                                    )
                                    .changed()
                                {
                                    self.dirty = true;
                                }
                            }
                        });
                    ui.end_row();
                });

            if is_exclusive || has_input {
                ui.add_space(6.0);
            }

            // Full-width wrapping checkboxes (outside Grid so text wraps cleanly without clipping).
            ui.scope(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                if is_exclusive {
                    if ui
                        .checkbox(
                            &mut self.editor.exclusive_fallback_to_shared,
                            "Fall back to Shared mode if Exclusive is busy or blocked",
                        )
                        .changed()
                    {
                        self.dirty = true;
                    }

                    if ui
                        .checkbox(
                            &mut self.editor.auto_release_exclusive,
                            "Auto-release Exclusive lock when host stops or idles",
                        )
                        .changed()
                    {
                        self.dirty = true;
                    }

                    if self.editor.auto_release_exclusive {
                        ui.indent("exclusive_idle_indent", |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new("Idle timeout:").color(p.fg_secondary),
                                );
                                if ui
                                    .add(
                                        egui::DragValue::new(
                                            &mut self.editor.auto_release_idle_ms,
                                        )
                                        .range(0..=60_000)
                                        .speed(250)
                                        .suffix(" ms"),
                                    )
                                    .changed()
                                {
                                    self.dirty = true;
                                }
                                ui.weak("(0 = release on stop only)");
                            });
                        });
                    }
                }

                if has_input
                    && ui
                        .checkbox(
                            &mut self.editor.drift_compensation,
                            "Compensate clock drift between separate input & output devices",
                        )
                        .changed()
                {
                    self.dirty = true;
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // Per-Host Profiles management (always reachable here even when offline).
            ui.label(
                egui::RichText::new("Per-Host Profiles")
                    .size(11.5)
                    .strong()
                    .color(p.fg_muted),
            );
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Override mode, buffer size, or input per executable (e.g. FL64.exe, reaper.exe, Ableton Live.exe).",
                    )
                    .small()
                    .color(p.fg_muted),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let text_w = (content_w - 108.0).clamp(160.0, 260.0);
                let text_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.new_profile_name)
                        .desired_width(text_w)
                        .hint_text("Executable name (e.g. FL64.exe)"),
                );
                let can_add = !self.new_profile_name.trim().is_empty();
                let enter_pressed = text_resp.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.add_enabled(can_add, egui::Button::new("Add Profile")).clicked()
                    || (can_add && enter_pressed)
                {
                    let name = std::mem::take(&mut self.new_profile_name);
                    self.create_or_select_profile(&name);
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // Diagnostics / quick Windows Sound links.
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("System Audio:").small().color(p.fg_muted));
                if ui.small_button("Windows Sound Settings").clicked()
                    && let Err(err) = open_windows_sound_settings(false)
                {
                    self.status_message = err;
                    self.status_is_error = true;
                }
                if ui.small_button("Sound Control Panel").clicked()
                    && let Err(err) = open_windows_sound_settings(true)
                {
                    self.status_message = err;
                    self.status_is_error = true;
                }
            });
        });
    }
    fn render_ui(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui);
        self.render_footer(ui, p);

        // Keep CentralPanel flush so the ScrollArea's vertical scrollbar sits cleanly at the
        // window's right edge, with the 14px content padding applied inside the scroll viewport.
        let panel_frame = egui::Frame::new()
            .fill(p.bg_canvas)
            .inner_margin(egui::Margin::ZERO);

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .inner_margin(egui::Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                self.render_header(ui, p);
                                ui.add_space(10.0);
                                self.render_telemetry_section(ui, p);
                                ui.add_space(10.0);
                                self.render_configuration_section(ui, p);
                                ui.add_space(10.0);
                                self.render_advanced_section(ui, p);
                            });
                    });
            });
    }
}

fn format_endpoint_label(ep: &EndpointInfo) -> String {
    let default_tag = if ep.is_default { " [Default]" } else { "" };
    match (ep.min_period_frames, ep.max_period_frames) {
        (Some(min_p), Some(max_p)) => {
            format!(
                "{} ({} ch, {}-{}f){}",
                ep.name, ep.channels, min_p, max_p, default_tag
            )
        }
        _ => format!("{} ({} ch){}", ep.name, ep.channels, default_tag),
    }
}

impl eframe::App for FerricPanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.meter_in.update(self.telemetry.peak_in);
        self.meter_out.update(self.telemetry.peak_out);

        if self.meter_in.is_animating() || self.meter_out.is_animating() {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }

        self.render_ui(ui);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use ferric_common::ExclusiveFallbackReason;

    fn collect_layout_issues(
        shapes: &[egui::epaint::ClippedShape],
        viewport_right: f32,
    ) -> (usize, Vec<String>) {
        let mut text_count = 0usize;
        let mut issues = Vec::new();
        for clipped in shapes {
            inspect_shape(
                &clipped.shape,
                clipped.clip_rect,
                viewport_right,
                &mut text_count,
                &mut issues,
            );
        }
        (text_count, issues)
    }

    fn inspect_shape(
        shape: &egui::Shape,
        clip_rect: egui::Rect,
        viewport_right: f32,
        text_count: &mut usize,
        issues: &mut Vec<String>,
    ) {
        match shape {
            egui::Shape::Text(text) => {
                *text_count += 1;
                let text_left = text.pos.x + text.galley.rect.min.x;
                let text_right = text.pos.x + text.galley.rect.max.x;
                let effective_limit = clip_rect.max.x.min(viewport_right);
                if text_left < clip_rect.min.x - 1.5 {
                    issues.push(format!(
                        "TEXT LEFT CLIP: {:?} left={text_left:.1} < clip_min={:.1}",
                        text.galley.text(),
                        clip_rect.min.x
                    ));
                }
                if text_right > effective_limit + 1.5 {
                    issues.push(format!(
                        "TEXT RIGHT CLIP: {:?} pos_x={:.1} right={text_right:.1} > limit={effective_limit:.1}",
                        text.galley.text(),
                        text.pos.x
                    ));
                }
                // Check for unexpected ellipsis truncation on labels (allow ComboBox device labels).
                if text.galley.elided
                    && !text.galley.text().contains("Speakers")
                    && !text.galley.text().contains("Microphone")
                {
                    issues.push(format!(
                        "TEXT ELIDED: {:?} (right={text_right:.1}, limit={effective_limit:.1})",
                        text.galley.text()
                    ));
                }
            }
            egui::Shape::Rect(rect_shape) => {
                if rect_shape.rect.max.x > viewport_right + 1.5 {
                    issues.push(format!(
                        "RECT OVERFLOW: max_x={:.1} > viewport={viewport_right:.1} (rect={:?})",
                        rect_shape.rect.max.x, rect_shape.rect
                    ));
                }
            }
            egui::Shape::Vec(children) => {
                for child in children {
                    inspect_shape(child, clip_rect, viewport_right, text_count, issues);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn no_text_clips_horizontally_at_min_width_with_all_sections_expanded() {
        let ctx = egui::Context::default();
        theme::install(&ctx);

        let (backend, _cmd_rx) = PanelBackend::dummy();
        let mut app = FerricPanelApp {
            backend,
            stored_config: DriverConfig::default(),
            editing_profile: Some("Ableton Live 12 Suite.exe".to_string()),
            editor: DriverConfig {
                mode: AudioMode::Exclusive,
                input_device_id: Some("mic-1".to_string()),
                output_device_id: Some("dac-1".to_string()),
                sample_rate: 48_000,
                buffer_frames: 128,
                sample_type: SampleType::Float32,
                drift_compensation: true,
                auto_release_exclusive: true,
                auto_release_idle_ms: 15_000,
                exclusive_fallback_to_shared: true,
                ..Default::default()
            },
            new_profile_name: String::new(),
            status: Some(DriverStatus {
                active_host: Some("Ableton Live 12 Suite.exe".to_string()),
                streaming: true,
                negotiated_mode: AudioMode::Shared,
                sample_rate: 48_000,
                actual_period_frames: 480,
                input_latency_ms: 12.5,
                output_latency_ms: 12.5,
                xruns: 3,
                exclusive_released_for_idle: false,
                fallback_reason: Some(ExclusiveFallbackReason::ExclusiveNotAllowed),
                active_profile: Some("Ableton Live 12 Suite.exe".to_string()),
            }),
            devices: vec![
                EndpointInfo {
                    id: "dac-1".to_string(),
                    name: "Speakers (Realtek High Definition Audio USB DAC)".to_string(),
                    direction: EndpointDirection::Output,
                    is_default: true,
                    channels: 2,
                    sample_rate: Some(48_000),
                    min_period_frames: Some(480),
                    default_period_frames: Some(480),
                    max_period_frames: Some(480),
                },
                EndpointInfo {
                    id: "mic-1".to_string(),
                    name: "Microphone Array (Focusrite Scarlett 2i2 USB)".to_string(),
                    direction: EndpointDirection::Input,
                    is_default: true,
                    channels: 2,
                    sample_rate: Some(48_000),
                    min_period_frames: Some(128),
                    default_period_frames: Some(480),
                    max_period_frames: Some(480),
                },
            ],
            telemetry: TelemetrySample {
                peak_in: 0.5,
                peak_out: 0.75,
                ring_fill_ratio: 0.5,
            },
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            status_message: "Saved to C:\\Users\\example\\AppData\\Roaming\\ferric-audio\\config.toml (takes effect on next DAW launch).".to_string(),
            status_is_error: false,
            dirty: true,
            advanced_default_open: true,
        };
        app.stored_config.host_profiles.insert(
            "Ableton Live 12 Suite.exe".to_string(),
            HostProfileOverride::from_core_settings(&app.editor),
        );

        // Test both tall (no scrollbar) and short (scrollbar active) viewports at minimum width.
        for height in [900.0_f32, 420.0_f32] {
            let width = 500.0;
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..Default::default()
            };

            let mut last_shapes = Vec::new();
            for _ in 0..3 {
                let mut output = ctx.run_ui(raw_input.clone(), |ui| {
                    app.render_ui(ui);
                });
                output.textures_delta.clear();
                last_shapes = output.shapes;
            }

            let (text_count, issues) = collect_layout_issues(&last_shapes, width);
            assert!(
                text_count >= 25,
                "Expected full expanded UI to render >= 25 text runs, got {text_count}"
            );
            assert!(
                issues.is_empty(),
                "Found horizontal layout issues at {width}x{height}px:\n{}",
                issues.join("\n")
            );
        }
    }

    #[test]
    fn creating_profile_from_unsaved_tweaks_preserves_global_defaults() {
        let global = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 256,
            ..Default::default()
        };
        let (backend, cmd_rx) = PanelBackend::dummy();
        let mut app = FerricPanelApp {
            backend,
            stored_config: global.clone(),
            editing_profile: None,
            editor: global.global_only(),
            new_profile_name: String::new(),
            status: None,
            devices: Vec::new(),
            telemetry: TelemetrySample::default(),
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            status_message: String::new(),
            status_is_error: false,
            dirty: false,
            advanced_default_open: false,
        };

        // User tweaks settings first, then clicks "+ Custom Profile" for Melodics.exe.
        app.editor.mode = AudioMode::Exclusive;
        app.editor.buffer_frames = 64;
        app.dirty = true;

        app.create_or_select_profile("Melodics.exe");

        // Global defaults must remain untouched.
        assert_eq!(app.stored_config.mode, AudioMode::Shared);
        assert_eq!(app.stored_config.buffer_frames, 256);

        // New Melodics.exe profile captures the tweaks and is persisted immediately.
        assert_eq!(app.editing_profile.as_deref(), Some("Melodics.exe"));
        assert_eq!(app.editor.mode, AudioMode::Exclusive);
        assert_eq!(app.editor.buffer_frames, 64);
        assert!(!app.dirty);

        let (resolved, matched) = app.stored_config.resolve_for_host(Some("Melodics.exe"));
        assert_eq!(matched.as_deref(), Some("Melodics.exe"));
        assert_eq!(resolved.mode, AudioMode::Exclusive);
        assert_eq!(resolved.buffer_frames, 64);

        // Verify creating a profile immediately dispatches ApplyConfig to persist it.
        match cmd_rx.try_recv() {
            Ok(PanelCommand::ApplyConfig(saved)) => {
                assert!(saved.find_host_profile("Melodics.exe").is_some());
            }
            _ => panic!("expected create_or_select_profile to immediately send ApplyConfig"),
        }
    }
}
