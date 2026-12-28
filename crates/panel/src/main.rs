#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod advisor;
mod backend;
mod meters;
mod test_tone;
mod theme;

use std::time::Duration;

use eframe::egui;
use ferric_common::config::{config_path, load_config};
use ferric_common::constants::SUPPORTED_SAMPLE_RATES;
use ferric_common::{
    AudioMode, DRIVER_NAME, DriverConfig, DriverStatus, EndpointDirection, EndpointInfo,
    ExclusiveFallbackReason, HostProfileOverride, InputSource, LOOPBACK_DEFAULT_ID,
    PANEL_WINDOW_TITLE, SampleType, TelemetrySample, format_loopback_input_id, parse_input_source,
};

use crate::advisor::{
    AdviceSeverity, evaluate_latency_advice, evaluate_loopback_hint, open_windows_sound_settings,
};
use crate::backend::{PanelBackend, PanelCommand, PanelEvent};
use crate::meters::{
    MeterState, draw_latency_breakdown_bar, draw_peak_meter, draw_ring_fill_gauge,
};
use crate::test_tone::{TestToneChannel, TestTonePlayer, TestToneSettings};

const BUFFER_PRESETS: &[u32] = &[32, 48, 64, 96, 128, 192, 256, 384, 512, 1024];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Audio,
    Diagnostics,
}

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
    active_tab: PanelTab,
    /// Full persisted config including `host_profiles`.
    stored_config: DriverConfig,
    /// Currently selected profile scope (`None` = Global Defaults, `Some(exe)` = per-host profile).
    editing_profile: Option<String>,
    /// Effective settings currently shown in the UI controls for `editing_profile`.
    editor: DriverConfig,
    /// Whether the inline "New Profile" input row is expanded inside the Profile bar.
    adding_profile: bool,
    /// Profile key currently awaiting inline delete confirmation (`Remove` -> `Confirm / Cancel`).
    confirm_delete_profile: Option<String>,
    /// Text field for creating a new per-host profile by executable name.
    new_profile_name: String,
    status: Option<DriverStatus>,
    devices: Vec<EndpointInfo>,
    telemetry: TelemetrySample,
    meter_in: MeterState,
    meter_out: MeterState,
    test_tone: TestTonePlayer,
    test_tone_error: Option<String>,
    status_message: String,
    status_is_error: bool,
    dirty: bool,
    tuning_default_open: bool,
}

impl FerricPanelApp {
    fn new(ctx: egui::Context) -> Self {
        theme::install(&ctx);
        let stored_config = load_config();
        let editor = stored_config.global_only();
        Self {
            backend: PanelBackend::spawn(ctx),
            active_tab: PanelTab::Audio,
            stored_config,
            editing_profile: None,
            editor,
            adding_profile: false,
            confirm_delete_profile: None,
            new_profile_name: String::new(),
            status: None,
            devices: Vec::new(),
            telemetry: TelemetrySample::default(),
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            test_tone: TestTonePlayer::new(),
            test_tone_error: None,
            status_message: format!("Config: {}", config_path().display()),
            status_is_error: false,
            dirty: false,
            tuning_default_open: false,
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
        self.confirm_delete_profile = None;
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
            self.confirm_delete_profile = None;
            self.dirty = false;
            self.status_message = format!("Removed profile '{key}'.");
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

    fn host_is_actively_streaming(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|s| s.streaming && !s.exclusive_released_for_idle)
    }

    fn selected_device_label(&self, dir: EndpointDirection, id: Option<&str>) -> String {
        if dir == EndpointDirection::Input {
            return match parse_input_source(id) {
                InputSource::Disabled => "Disabled (Output Only)".to_string(),
                InputSource::Capture(sel_id) => self
                    .devices
                    .iter()
                    .find(|d| d.direction == EndpointDirection::Input && d.id == sel_id)
                    .map(format_endpoint_label)
                    .unwrap_or_else(|| format!("Saved Device ({sel_id})")),
                InputSource::LoopbackDefault => {
                    if let Some(def) = self
                        .devices
                        .iter()
                        .find(|d| d.direction == EndpointDirection::Output && d.is_default)
                    {
                        format!("Desktop Audio: System Default ({})", def.name)
                    } else {
                        "Desktop Audio: System Default".to_string()
                    }
                }
                InputSource::LoopbackDevice(sel_id) => self
                    .devices
                    .iter()
                    .find(|d| d.direction == EndpointDirection::Output && d.id == sel_id)
                    .map(|ep| format!("Desktop Audio: {}", ep.name))
                    .unwrap_or_else(|| format!("Desktop Audio ({sel_id})")),
            };
        }

        match id {
            None => {
                if let Some(def) = self
                    .devices
                    .iter()
                    .find(|d| d.direction == EndpointDirection::Output && d.is_default)
                {
                    format!("System Default ({})", def.name)
                } else {
                    "System Default".to_string()
                }
            }
            Some(sel_id) => self
                .devices
                .iter()
                .find(|d| d.direction == EndpointDirection::Output && d.id == sel_id)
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

    fn render_header(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        ui.horizontal(|ui| {
            ui.heading(DRIVER_NAME);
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

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            theme::segmented(
                ui,
                &mut self.active_tab,
                &[
                    (PanelTab::Audio, "Audio"),
                    (PanelTab::Diagnostics, "Diagnostics"),
                ],
            );
            if self.test_tone.is_running() && self.active_tab != PanelTab::Diagnostics {
                ui.add_space(4.0);
                theme::status_indicator(ui, "Test tone active", p.success);
            }
        });
    }

    fn render_telemetry_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        theme::section(ui, "Live Status", |ui| {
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
                    if status.xruns > 0
                        && ui
                            .small_button("Reset")
                            .on_hover_text("Reset driver xrun counter to 0")
                            .clicked()
                    {
                        self.backend.send(PanelCommand::ResetXruns);
                    }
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
            let out_active = connected || self.test_tone.is_running();
            draw_peak_meter(ui, "Out", &self.meter_out, out_active);
            if has_input {
                ui.add_space(4.0);
                draw_peak_meter(ui, "In", &self.meter_in, connected);
            }
        });
    }

    fn render_profile_bar(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let connected_host = self.status.as_ref().and_then(|s| s.active_host.clone());
        let has_profiles = !self.stored_config.host_profiles.is_empty();
        let host_has_profile = connected_host
            .as_deref()
            .is_some_and(|h| self.stored_config.find_host_profile(h).is_some());

        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Profile").small().color(p.fg_muted));

            if has_profiles {
                let selected_label = self
                    .editing_profile
                    .as_deref()
                    .unwrap_or("Global Defaults")
                    .to_string();
                let mut next_scope = self.editing_profile.clone();
                let profile_keys: Vec<String> =
                    self.stored_config.host_profiles.keys().cloned().collect();

                egui::ComboBox::from_id_salt("profile_scope_selector")
                    .width(180.0)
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
            } else {
                ui.label(
                    egui::RichText::new("Global Defaults")
                        .small()
                        .strong()
                        .color(p.fg_secondary),
                );
            }

            if let Some(current_key) = self.editing_profile.clone() {
                let confirming = self
                    .confirm_delete_profile
                    .as_deref()
                    .is_some_and(|k| k.eq_ignore_ascii_case(&current_key));
                if confirming {
                    ui.label(
                        egui::RichText::new("Delete?")
                            .small()
                            .strong()
                            .color(p.error),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Confirm").small().color(p.error),
                            )
                            .small(),
                        )
                        .clicked()
                    {
                        self.delete_profile(&current_key);
                    }
                    if ui.small_button("Cancel").clicked() {
                        self.confirm_delete_profile = None;
                    }
                } else if ui.small_button("Remove").clicked() {
                    self.adding_profile = false;
                    self.confirm_delete_profile = Some(current_key);
                }
            } else if let Some(host) = &connected_host
                && !host_has_profile
                && ui
                    .small_button(format!("+ {host}"))
                    .on_hover_text(format!("Create dedicated audio profile for {host}"))
                    .clicked()
            {
                self.create_or_select_profile(host);
            }

            if !self.adding_profile
                && self.confirm_delete_profile.is_none()
                && ui
                    .small_button("+ New")
                    .on_hover_text("Create a per-app profile (e.g. FL64.exe, reaper.exe)")
                    .clicked()
            {
                self.adding_profile = true;
            }
        });

        if self.adding_profile {
            ui.add_space(6.0);
            let content_w = ui.available_width();
            ui.horizontal_wrapped(|ui| {
                let text_w = (content_w - 132.0).clamp(140.0, 240.0);
                let text_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.new_profile_name)
                        .desired_width(text_w)
                        .hint_text("App executable (e.g. reaper.exe)"),
                );
                let can_add = !self.new_profile_name.trim().is_empty();
                let enter_pressed =
                    text_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui
                    .add_enabled(can_add, egui::Button::new("Create").small())
                    .clicked()
                    || (can_add && enter_pressed)
                {
                    let name = std::mem::take(&mut self.new_profile_name);
                    self.adding_profile = false;
                    self.create_or_select_profile(&name);
                }
                if ui.small_button("Cancel").clicked() {
                    self.new_profile_name.clear();
                    self.adding_profile = false;
                }
            });
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
    }

    fn render_configuration_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        theme::section(ui, "Setup", |ui| {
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

                                let has_capture_devs = self
                                    .devices
                                    .iter()
                                    .any(|d| d.direction == EndpointDirection::Input);
                                if has_capture_devs {
                                    ui.separator();
                                    ui.label(
                                        egui::RichText::new("Capture Devices")
                                            .small()
                                            .strong()
                                            .color(p.fg_muted),
                                    );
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
                                }

                                ui.separator();
                                ui.label(
                                    egui::RichText::new("Desktop Audio (Loopback)")
                                        .small()
                                        .strong()
                                        .color(p.fg_muted),
                                );
                                if ui
                                    .selectable_value(
                                        &mut self.editor.input_device_id,
                                        Some(LOOPBACK_DEFAULT_ID.to_string()),
                                        "System Default Playback (Loopback)",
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
                                    let lb_id = format_loopback_input_id(Some(&ep.id));
                                    let lb_label = format!("{} (Loopback)", ep.name);
                                    if ui
                                        .selectable_value(
                                            &mut self.editor.input_device_id,
                                            Some(lb_id),
                                            lb_label,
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
            let loopback_fallback_shown = scope_status
                .as_ref()
                .and_then(|s| s.fallback_reason)
                == Some(ExclusiveFallbackReason::LoopbackRequiresShared);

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
                        if !loopback_fallback_shown {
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
                        } else if ui.small_button("Switch to Shared").clicked() {
                            self.editor.mode = AudioMode::Shared;
                            self.dirty = true;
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

            // Contextual Loopback guidance (hidden unless a loopback input is selected, and
            // suppressed when the live LoopbackRequiresShared warning is already shown above).
            if !loopback_fallback_shown
                && let Some(hint) = evaluate_loopback_hint(&self.editor, &self.devices)
            {
                ui.add_space(10.0);
                let accent = match hint.severity {
                    AdviceSeverity::Warning => p.warning,
                    AdviceSeverity::Info => p.info,
                };
                theme::callout(ui, accent, &hint.title, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&hint.message)
                                .small()
                                .color(p.fg_secondary),
                        )
                        .wrap(),
                    );
                    if hint.suggest_shared {
                        ui.add_space(6.0);
                        if ui.small_button("Switch to Shared").clicked() {
                            self.editor.mode = AudioMode::Shared;
                            self.dirty = true;
                        }
                    }
                });
            }
        });
    }

    fn render_engine_tuning_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let summary = format!("{} Hz · {:?}", self.editor.sample_rate, self.editor.sample_type);
        let scope_status = self.status_matches_editing_scope().cloned();
        let is_exclusive = self.editor.mode == AudioMode::Exclusive;
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled();

        theme::collapsible_section(
            ui,
            "ferric_engine_tuning",
            "Engine Tuning",
            Some(&summary),
            self.tuning_default_open,
            |ui| {
                let content_w = ui.available_width();
                const LABEL_COL_W: f32 = 96.0;
                const GRID_COL_GAP: f32 = 12.0;
                let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(180.0);

                egui::Grid::new("ferric_tuning_grid")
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
                                for st in
                                    [SampleType::Float32, SampleType::Int24, SampleType::Int16]
                                {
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
            },
        );
    }

    fn render_diagnostics_tab(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        // Card 1: Latency Breakdown
        theme::section(ui, "Latency Breakdown", |ui| {
            if let Some(status) = self.status.clone() {
                draw_latency_breakdown_bar(ui, &status, has_input);
            } else {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Connect an ASIO host to inspect WASAPI engine, buffer, and drift-ring latency.",
                        )
                        .small()
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
            }
        });

        ui.add_space(10.0);

        // Card 2: Clock & Buffer Health
        theme::section(ui, "Clock & Buffer Health", |ui| {
            let content_w = ui.available_width();
            const LABEL_COL_W: f32 = 96.0;
            const GRID_COL_GAP: f32 = 12.0;
            let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(180.0);

            if let Some(status) = self.status.clone() {
                egui::Grid::new("ferric_health_grid")
                    .num_columns(2)
                    .min_col_width(LABEL_COL_W)
                    .spacing([GRID_COL_GAP, 8.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Xruns").color(p.fg_secondary));
                        ui.horizontal_wrapped(|ui| {
                            let xrun_color = if status.xruns == 0 {
                                p.success
                            } else {
                                p.error
                            };
                            ui.label(
                                egui::RichText::new(status.xruns.to_string())
                                    .monospace()
                                    .strong()
                                    .color(xrun_color),
                            );
                            if ui
                                .add_enabled(
                                    status.xruns > 0,
                                    egui::Button::new("Reset").small(),
                                )
                                .clicked()
                            {
                                self.backend.send(PanelCommand::ResetXruns);
                            }
                        });
                        ui.end_row();

                        if has_input {
                            ui.label(egui::RichText::new("Clock Drift").color(p.fg_secondary));
                            if !status.streaming {
                                ui.weak("Idle (play or record to measure)");
                            } else if !status.drift_compensation_active {
                                ui.weak("Bypassed (drift compensation off)");
                            } else {
                                let ppm = self.telemetry.drift_ppm;
                                let ppm_color = if ppm.abs() < 250.0 {
                                    p.success
                                } else if ppm.abs() < 1_000.0 {
                                    p.warning
                                } else {
                                    p.error
                                };
                                ui.label(
                                    egui::RichText::new(format!("{ppm:+.1} ppm"))
                                        .monospace()
                                        .strong()
                                        .color(ppm_color),
                                );
                            }
                            ui.end_row();

                            ui.label(egui::RichText::new("Capture Ring").color(p.fg_secondary));
                            ui.allocate_ui(egui::vec2(ctrl_w, 16.0), |ui| {
                                ui.set_max_width(ctrl_w);
                                draw_ring_fill_gauge(
                                    ui,
                                    self.telemetry.ring_fill_ratio,
                                    self.telemetry.ring_target_ratio,
                                    status.streaming,
                                );
                            });
                            ui.end_row();
                        }
                    });
            } else {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Live xrun counter, clock drift, and capture ring fill appear while a host is connected.",
                        )
                        .small()
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
            }
        });

        ui.add_space(10.0);

        // Card 3: Built-in Test Tone
        theme::section(ui, "Test Tone", |ui| {
            let host_streaming = self.host_is_actively_streaming();
            let tone_running = self.test_tone.is_running();

            ui.horizontal_wrapped(|ui| {
                let btn_label = if tone_running {
                    "Stop Test Tone"
                } else {
                    "Play Test Tone"
                };
                if ui
                    .add_enabled(!host_streaming || tone_running, egui::Button::new(btn_label))
                    .clicked()
                {
                    if tone_running {
                        self.test_tone.stop();
                        self.test_tone_error = None;
                    } else {
                        let settings = TestToneSettings::from_config(&self.editor);
                        match self.test_tone.start(settings) {
                            Ok(_) => self.test_tone_error = None,
                            Err(err) => self.test_tone_error = Some(err),
                        }
                    }
                }

                let mut ch = self.test_tone.channel();
                if theme::segmented(
                    ui,
                    &mut ch,
                    &[
                        (TestToneChannel::Both, "Both"),
                        (TestToneChannel::Left, "L"),
                        (TestToneChannel::Right, "R"),
                    ],
                ) {
                    self.test_tone.set_channel(ch);
                }
            });

            ui.add_space(6.0);
            let out_active = self.status.is_some() || tone_running;
            draw_peak_meter(ui, "Out", &self.meter_out, out_active);

            ui.add_space(4.0);
            if host_streaming {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new("Disabled while an ASIO host is actively streaming.")
                            .small()
                            .color(p.fg_muted),
                    )
                    .wrap(),
                );
            } else if let Some(info) = self.test_tone.info() {
                let color = if info.fallback_reason.is_some() {
                    p.warning
                } else {
                    p.success
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(info.summary_line()).small().color(color))
                        .wrap(),
                );
            } else if let Some(err) = &self.test_tone_error {
                ui.add(egui::Label::new(egui::RichText::new(err).small().color(p.error)).wrap());
            } else {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Plays a 440 Hz (-18 dBFS) sine directly to your selected Output Device & Mode.",
                        )
                        .small()
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
            }
        });

        ui.add_space(10.0);

        // Card 4: System Audio shortcuts
        theme::section(ui, "System Audio", |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Windows Sound Settings").clicked()
                    && let Err(err) = open_windows_sound_settings(false)
                {
                    self.status_message = err;
                    self.status_is_error = true;
                }
                if ui.button("Sound Control Panel (mmsys.cpl)").clicked()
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
                                match self.active_tab {
                                    PanelTab::Audio => {
                                        self.render_telemetry_section(ui, p);
                                        ui.add_space(10.0);
                                        self.render_configuration_section(ui, p);
                                        ui.add_space(10.0);
                                        self.render_engine_tuning_section(ui, p);
                                    }
                                    PanelTab::Diagnostics => {
                                        self.render_diagnostics_tab(ui, p);
                                    }
                                }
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

        // Automatically stop the in-panel test tone if an ASIO host starts streaming or
        // if the user changes output audio settings while it's running.
        if let Some(err) = self.test_tone.poll_runtime_error() {
            self.test_tone_error = Some(err);
        }
        if self.test_tone.is_running() {
            let current_settings = TestToneSettings::from_config(&self.editor);
            let settings_changed = self
                .test_tone
                .active_settings()
                .is_some_and(|active| *active != current_settings);
            if self.host_is_actively_streaming() || settings_changed {
                self.test_tone.stop();
            }
        }

        let effective_peak_out = if self.test_tone.is_running() {
            self.telemetry.peak_out.max(self.test_tone.peak_out())
        } else {
            self.telemetry.peak_out
        };
        self.meter_in.update(self.telemetry.peak_in);
        self.meter_out.update(effective_peak_out);

        if self.meter_in.is_animating()
            || self.meter_out.is_animating()
            || self.test_tone.is_running()
        {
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
            active_tab: PanelTab::Audio,
            stored_config: DriverConfig::default(),
            editing_profile: Some("Ableton Live 12 Suite.exe".to_string()),
            editor: DriverConfig {
                mode: AudioMode::Exclusive,
                input_device_id: Some(LOOPBACK_DEFAULT_ID.to_string()),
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
            adding_profile: true,
            confirm_delete_profile: Some("Ableton Live 12 Suite.exe".to_string()),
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
                output_engine_latency_ms: 2.5,
                output_buffer_latency_ms: 10.0,
                input_engine_latency_ms: 2.5,
                input_buffer_latency_ms: 5.0,
                drift_ring_latency_ms: 5.0,
                drift_compensation_active: true,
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
                ring_fill_ratio: 0.32,
                drift_ppm: 14.5,
                ring_target_ratio: 0.25,
            },
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            test_tone: TestTonePlayer::new(),
            test_tone_error: None,
            status_message: "Saved to C:\\Users\\example\\AppData\\Roaming\\ferric-audio\\config.toml (takes effect on next DAW launch).".to_string(),
            status_is_error: false,
            dirty: true,
            tuning_default_open: true,
        };
        app.stored_config.host_profiles.insert(
            "Ableton Live 12 Suite.exe".to_string(),
            HostProfileOverride::from_core_settings(&app.editor),
        );

        // Test both tabs across tall (no scrollbar) and short (scrollbar active) viewports at minimum width.
        for tab in [PanelTab::Audio, PanelTab::Diagnostics] {
            app.active_tab = tab;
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
                    text_count >= 15,
                    "Expected tab {tab:?} to render >= 15 text runs, got {text_count}"
                );
                assert!(
                    issues.is_empty(),
                    "Found horizontal layout issues on {tab:?} at {width}x{height}px:\n{}",
                    issues.join("\n")
                );
            }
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
            active_tab: PanelTab::Audio,
            stored_config: global.clone(),
            editing_profile: None,
            editor: global.global_only(),
            adding_profile: false,
            confirm_delete_profile: None,
            new_profile_name: String::new(),
            status: None,
            devices: Vec::new(),
            telemetry: TelemetrySample::default(),
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            test_tone: TestTonePlayer::new(),
            test_tone_error: None,
            status_message: String::new(),
            status_is_error: false,
            dirty: false,
            tuning_default_open: false,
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

        // Deleting the profile clears confirmation state and returns to Global Defaults.
        app.confirm_delete_profile = Some("Melodics.exe".to_string());
        app.delete_profile("Melodics.exe");
        assert!(app.stored_config.find_host_profile("Melodics.exe").is_none());
        assert!(app.editing_profile.is_none());
        assert!(app.confirm_delete_profile.is_none());
        match cmd_rx.try_recv() {
            Ok(PanelCommand::ApplyConfig(after_del)) => {
                assert!(after_del.find_host_profile("Melodics.exe").is_none());
            }
            _ => panic!("expected delete_profile to immediately send ApplyConfig"),
        }
    }
}
