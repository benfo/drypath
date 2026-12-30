#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Binary name `DryPathPanel` uses PascalCase so Cargo emits `DryPathPanel.exe` directly on Windows.
#![allow(non_snake_case)]

mod advisor;
mod backend;
mod icon;
mod meters;
mod test_tone;
mod theme;
mod tray;

use std::time::Duration;

use drypath_common::config::{config_path, load_config};
use drypath_common::constants::SUPPORTED_SAMPLE_RATES;
use drypath_common::{
    AudioMode, DriverConfig, DriverStatus, EndpointDirection, EndpointInfo,
    ExclusiveFallbackReason, HostProfileOverride, InputSource, LOOPBACK_DEFAULT_ID,
    PANEL_WINDOW_TITLE, SampleType, TelemetrySample, format_loopback_input_id, parse_input_source,
};
use eframe::egui;

use crate::advisor::{
    AdviceSeverity, evaluate_latency_advice, evaluate_loopback_hint, open_config_folder,
    open_windows_sound_settings,
};
use crate::backend::{PanelBackend, PanelCommand, PanelEvent};
use crate::meters::{
    MeterState, draw_latency_breakdown_bar, draw_meter_scale, draw_peak_meter, draw_ring_fill_gauge,
};
use crate::test_tone::{TestToneChannel, TestTonePlayer, TestToneSettings};

const BUFFER_PRESETS: &[u32] = &[32, 48, 64, 96, 128, 192, 256, 384, 512, 1024];

const DEFAULT_WINDOW_SIZE: [f32; 2] = [660.0, 740.0];
const MIN_WINDOW_SIZE: [f32; 2] = [560.0, 480.0];

const LABEL_COL_W: f32 = 118.0;
const GRID_COL_GAP: f32 = 12.0;
const GRID_ROW_GAP: f32 = 8.0;
const SECTION_GAP: f32 = 12.0;

const OFFLINE_STATUS_MSG: &str = "No audio app connected — saved settings apply on next launch.";

const HELP_PROFILE: &str = "Save separate audio settings for individual apps (e.g. reaper.exe). Profiles apply automatically when that app loads DryPath.";
const HELP_AUDIO_MODE: &str = "Shared lets other Windows apps play sound at the same time. Exclusive gives your audio app direct access for the lowest latency, muting other apps while active.";
const HELP_INPUT_DEVICE: &str = "Choose a microphone or audio interface to record, or pick Desktop Audio (Loopback) to capture sound playing from other Windows apps.";
const HELP_BUFFER_SIZE: &str = "Smaller buffers reduce audio delay (latency), but too small can cause clicks or crackles. Increase Buffer Size if you hear dropouts.";
const HELP_DROPOUTS: &str = "Audio dropouts (also called xruns) happen when your PC misses an audio deadline, causing clicks or crackles. Increase Buffer Size if this rises.";
const HELP_SAMPLE_RATE: &str = "Audio samples per second. 48000 Hz is standard for Windows and video; 44100 Hz is standard for music/CDs. In Shared Mode, Windows chooses the sample rate.";
const HELP_SAMPLE_FORMAT: &str = "Bit depth sent between your audio app and the driver. 32-bit Float is recommended for most modern DAWs.";
const HELP_EXCLUSIVE_FALLBACK: &str = "If another app holds the device or Windows blocks Exclusive Mode, automatically switch to Shared Mode instead of failing.";
const HELP_EXCLUSIVE_AUTO_RELEASE: &str = "Frees your audio device when playback stops or goes silent so browsers, games, and other Windows apps can play sound again.";
const HELP_DRIFT_COMP: &str = "Smoothly compensates for tiny clock-speed differences when your input and output are separate hardware devices, preventing crackles.";
const HELP_LATENCY_BREAKDOWN: &str = "Shows where your total audio delay comes from: Windows Engine overhead, your Buffer Size, and the input Sync Buffer. Lowering Buffer Size or using Exclusive Mode reduces delay.";
const HELP_CLOCK_DRIFT: &str = "Speed difference between separate input and output device clocks, in parts per million (ppm). Within ±250 ppm is normal and corrected automatically.";
const HELP_INPUT_BUFFER: &str = "Shows how full the sync buffer between your input and output devices is. Staying near the vertical target mark is healthy; hitting Empty or Full causes dropouts.";

fn format_sample_type(st: SampleType) -> &'static str {
    match st {
        SampleType::Float32 => "32-bit Float",
        SampleType::Int24 => "24-bit",
        SampleType::Int16 => "16-bit",
    }
}

fn format_endpoint_label(ep: &EndpointInfo) -> String {
    if ep.is_default {
        format!("{} · Default", ep.name)
    } else {
        ep.name.clone()
    }
}

fn format_endpoint_tooltip(ep: &EndpointInfo) -> String {
    let mut parts = vec![ep.name.clone()];
    let mut details = vec![format!("{} ch", ep.channels)];
    if let Some(rate) = ep.sample_rate {
        details.push(format!("{rate} Hz"));
    }
    if let (Some(min_p), Some(max_p)) = (ep.min_period_frames, ep.max_period_frames) {
        if min_p == max_p {
            details.push(format!("Shared min: {min_p} frames"));
        } else {
            details.push(format!("Shared buffer: {min_p}–{max_p} frames"));
        }
    }
    parts.push(details.join(" · "));
    parts.join("\n")
}

fn frames_to_ms(frames: u32, sample_rate: u32) -> f32 {
    (frames as f32) * 1000.0 / (sample_rate.max(1) as f32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Audio,
    Diagnostics,
}

fn focus_existing_instance() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    use windows_core::PCWSTR;

    let title_w: Vec<u16> = PANEL_WINDOW_TITLE
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title_w.as_ptr())) }) else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

fn main() -> eframe::Result {
    if std::env::args().nth(1).as_deref() == Some("--tray-host") {
        if let Some(pid) = std::env::args().nth(2).and_then(|pid| pid.parse().ok()) {
            return tray::run(pid).map_err(|err| eframe::Error::AppCreation(Box::new(err)));
        }
        return Ok(());
    }
    if focus_existing_instance() {
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(DEFAULT_WINDOW_SIZE)
            .with_min_inner_size(MIN_WINDOW_SIZE)
            .with_icon(icon::window_icon())
            .with_title(PANEL_WINDOW_TITLE),
        ..Default::default()
    };

    eframe::run_native(
        PANEL_WINDOW_TITLE,
        options,
        Box::new(|cc| Ok(Box::new(DryPathPanelApp::new(cc.egui_ctx.clone())))),
    )
}

struct DryPathPanelApp {
    backend: PanelBackend,
    active_tab: PanelTab,
    /// Full persisted config including `host_profiles`.
    stored_config: DriverConfig,
    /// Currently selected profile scope (`None` = Global Defaults, `Some(exe)` = per-host profile).
    editing_profile: Option<String>,
    /// Effective settings currently shown in the UI controls for `editing_profile`.
    editor: DriverConfig,
    /// Whether the inline "New Profile" input row is expanded inside the Profile strip.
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

impl DryPathPanelApp {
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
            status_message: OFFLINE_STATUS_MSG.to_string(),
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
        self.stored_config
            .host_profiles
            .insert(key.clone(), initial);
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
                    self.status_message = format!("Connected to {host}.");
                    self.status_is_error = false;
                }
                PanelEvent::Disconnected => {
                    self.status = None;
                    self.telemetry = TelemetrySample::default();
                    self.status_message = OFFLINE_STATUS_MSG.to_string();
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

    fn render_top_bar(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let header_frame = egui::Frame::new()
            .fill(p.bg_chrome)
            .inner_margin(egui::Margin::symmetric(20, 12));

        egui::Panel::top("drypath_header")
            .frame(header_frame)
            .resizable(false)
            .show_separator_line(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    theme::segmented(
                        ui,
                        &mut self.active_tab,
                        &[
                            (PanelTab::Audio, "Audio"),
                            (PanelTab::Diagnostics, "Diagnostics"),
                        ],
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(status) = &self.status {
                            let host = status.active_host.as_deref().unwrap_or("Audio App");
                            let (text, color, tip) = if status.exclusive_released_for_idle {
                                (
                                    format!("Standby · {host}"),
                                    p.warning,
                                    "Exclusive access is temporarily paused while idle so other Windows apps can play sound.",
                                )
                            } else if status.fallback_reason.is_some() {
                                (
                                    format!("Fallback · {host}"),
                                    p.warning,
                                    "Fell back to Shared Mode — see the notice below Setup for details.",
                                )
                            } else if status.streaming {
                                (
                                    format!("Streaming · {host}"),
                                    p.success,
                                    "Actively playing or recording audio.",
                                )
                            } else {
                                (
                                    format!("Connected · {host}"),
                                    p.info,
                                    "Connected to this audio app and ready to play.",
                                )
                            };
                            theme::status_pill(ui, &text, color, Some(tip));
                        } else {
                            theme::status_pill(
                                ui,
                                "Offline",
                                p.fg_muted,
                                Some("Waiting for a music app or DAW to select DryPath."),
                            );
                        }

                        if self.test_tone.is_running() && self.active_tab != PanelTab::Diagnostics {
                            theme::status_pill(
                                ui,
                                "Tone",
                                p.success,
                                Some("The built-in 440 Hz test tone is playing from Diagnostics."),
                            );
                        }
                    });
                });
            });
    }

    fn render_footer(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let footer_frame = egui::Frame::new()
            .fill(p.bg_chrome)
            .inner_margin(egui::Margin::symmetric(20, 12));

        egui::Panel::bottom("drypath_footer")
            .frame(footer_frame)
            .resizable(false)
            .show_separator_line(true)
            .show(ui, |ui| {
                // Place actions on the right first so they never shrink or clip, leaving the
                // remaining space on the left for the cleanly truncated status message.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;

                    let apply_label = if self.status.is_some() {
                        "Apply & Save"
                    } else {
                        "Save Settings"
                    };
                    if theme::primary_button(ui, self.dirty, apply_label).clicked() {
                        self.commit_editor_to_stored();
                        self.backend
                            .send(PanelCommand::ApplyConfig(self.stored_config.clone()));
                    }

                    let reset_label = if self.editing_profile.is_some() {
                        "Reset to Global"
                    } else {
                        "Reset to Defaults"
                    };
                    if theme::secondary_button(ui, reset_label).clicked() {
                        if let Some(key) = self.editing_profile.clone() {
                            self.editor = self.stored_config.global_only();
                            self.stored_config
                                .host_profiles
                                .insert(key.clone(), HostProfileOverride::default());
                            self.status_message =
                                format!("Profile '{key}' reset to Global Defaults (unsaved).");
                        } else {
                            self.editor = DriverConfig::default();
                            self.status_message = "Global defaults restored (unsaved).".to_string();
                        }
                        self.dirty = true;
                        self.status_is_error = false;
                    }

                    let status_w = ui.available_width().max(40.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(status_w, 32.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_max_width(status_w);
                            ui.spacing_mut().item_spacing.x = 7.0;
                            if self.dirty {
                                let (dot, resp) = ui.allocate_exact_size(
                                    egui::vec2(8.0, 8.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(dot.center(), 3.5, p.accent);
                                resp.on_hover_text("Unsaved changes");
                            }
                            let msg_color = if self.status_is_error {
                                p.error
                            } else if self.dirty {
                                p.fg_secondary
                            } else {
                                p.fg_muted
                            };
                            let display_msg = if self.dirty
                                && !self.status_is_error
                                && self.status_message == OFFLINE_STATUS_MSG
                            {
                                "Unsaved changes"
                            } else {
                                self.status_message.as_str()
                            };
                            let hover_tip = format!(
                                "{}\nSettings file: {}",
                                self.status_message,
                                config_path().display()
                            );
                            let label_w = ui.available_width().max(24.0);
                            ui.scope(|ui| {
                                ui.set_max_width(label_w);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(display_msg)
                                            .size(12.0)
                                            .color(msg_color),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(hover_tip);
                            });
                        },
                    );
                });
            });
    }

    fn render_profile_controls(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let connected_host = self.status.as_ref().and_then(|s| s.active_host.clone());

        let host_has_profile = connected_host
            .as_deref()
            .is_some_and(|h| self.stored_config.find_host_profile(h).is_some());

        // Scope stays beside the settings it edits; infrequent actions live in Manage.
        theme::form_row(
            ui,
            LABEL_COL_W,
            GRID_COL_GAP,
            "Profile",
            Some(HELP_PROFILE),
            |ui, ctrl_w| {
                ui.horizontal(|ui| {
                    let selected_label = self
                        .editing_profile
                        .as_deref()
                        .unwrap_or("Global Defaults")
                        .to_string();
                    let mut next_scope = self.editing_profile.clone();
                    let profile_keys: Vec<String> =
                        self.stored_config.host_profiles.keys().cloned().collect();
                    egui::ComboBox::from_id_salt("profile_scope_selector")
                        .width((ctrl_w - 90.0).max(160.0))
                        .truncate()
                        .selected_text(&selected_label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut next_scope, None, "Global Defaults");
                            for key in &profile_keys {
                                let active = connected_host
                                    .as_deref()
                                    .is_some_and(|h| h.eq_ignore_ascii_case(key));
                                let label = if active {
                                    format!("{key} (Active)")
                                } else {
                                    key.clone()
                                };
                                ui.selectable_value(&mut next_scope, Some(key.clone()), label);
                            }
                        })
                        .response
                        .on_hover_text(&selected_label);
                    if next_scope != self.editing_profile {
                        self.select_profile_scope(next_scope);
                    }
                    ui.menu_button("Manage", |ui| {
                        if ui.button("New Profile").clicked() {
                            self.adding_profile = true;
                            self.confirm_delete_profile = None;
                            ui.close();
                        }
                        if let Some(host) = &connected_host
                            && !host_has_profile
                            && ui.button(format!("Create for {host}")).clicked()
                        {
                            self.create_or_select_profile(host);
                            ui.close();
                        }
                        if let Some(key) = self.editing_profile.clone()
                            && ui.button("Remove Profile").clicked()
                        {
                            self.adding_profile = false;
                            self.confirm_delete_profile = Some(key);
                            ui.close();
                        }
                    });
                });
            },
        );
        if let Some(key) = self.confirm_delete_profile.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    theme::semibold(format!("Remove {key}?"))
                        .size(12.5)
                        .color(p.error),
                );
                if ui.button("Confirm").clicked() {
                    self.delete_profile(&key);
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_delete_profile = None;
                }
            });
        }
        if self.adding_profile {
            ui.add_space(10.0);
            let content_w = ui.available_width();
            ui.horizontal_wrapped(|ui| {
                let text_w = (content_w - 160.0).clamp(150.0, 280.0);
                let text_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.new_profile_name)
                        .desired_width(text_w)
                        .hint_text("App executable (e.g. reaper.exe)"),
                );
                let can_add = !self.new_profile_name.trim().is_empty();
                let enter_pressed =
                    text_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui
                    .add_enabled(can_add, egui::Button::new("Create"))
                    .clicked()
                    || (can_add && enter_pressed)
                {
                    let name = std::mem::take(&mut self.new_profile_name);
                    self.adding_profile = false;
                    self.create_or_select_profile(&name);
                }
                if ui.button("Cancel").clicked() {
                    self.new_profile_name.clear();
                    self.adding_profile = false;
                }
            });
        }
    }

    fn render_telemetry_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        let live_meta = self
            .status
            .as_ref()
            .map(|s| format!("{} Hz · {} frames", s.sample_rate, s.actual_period_frames));

        theme::section_with_meta(ui, "Live Status", live_meta.as_deref(), None, |ui| {
            if let Some(status) = self.status.clone() {
                use theme::KPI_GAP;
                let avail_w = ui.available_width();
                let tile_w = ((avail_w - KPI_GAP * 2.0) / 3.0).floor().max(116.0);
                let last_tile_w = (avail_w - KPI_GAP * 2.0 - tile_w * 2.0).max(tile_w);

                let mode_str = match status.negotiated_mode {
                    AudioMode::Shared => "Shared",
                    AudioMode::Exclusive => "Exclusive",
                };
                let mode_val = if status.fallback_reason.is_some() {
                    format!("{mode_str} (Fallback)")
                } else {
                    mode_str.to_string()
                };
                let mode_size = if status.fallback_reason.is_some() {
                    11.5
                } else {
                    12.5
                };
                let mode_color = if status.fallback_reason.is_some() {
                    p.warning
                } else {
                    p.fg_primary
                };
                let mode_sub = format!("{} Hz", status.sample_rate);

                let (lat_title, lat_val, lat_sub) = if has_input {
                    let rt_ms = status.input_latency_ms + status.output_latency_ms;
                    (
                        "ROUND-TRIP",
                        format!("{rt_ms:.2} ms"),
                        format!(
                            "In {:.1} · Out {:.1}",
                            status.input_latency_ms, status.output_latency_ms
                        ),
                    )
                } else {
                    (
                        "OUTPUT LATENCY",
                        format!("{:.2} ms", status.output_latency_ms),
                        format!("{} frames", status.actual_period_frames),
                    )
                };

                let xrun_color = if status.xruns == 0 {
                    p.success
                } else {
                    p.error
                };
                let xrun_sub = if status.xruns == 0 {
                    "Clean stream"
                } else {
                    "Raise buffer size"
                };

                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.x = KPI_GAP;

                    theme::kpi_tile(
                        ui,
                        tile_w,
                        theme::KpiTile {
                            label: "MODE",
                            subtitle: Some(&mode_sub),
                            ..Default::default()
                        },
                        |_| {},
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    theme::kpi_value(&mode_val, mode_color)
                                        .size(mode_size)
                                        .color(mode_color),
                                )
                                .truncate(),
                            );
                        },
                    );

                    theme::kpi_tile(
                        ui,
                        tile_w,
                        theme::KpiTile {
                            label: lat_title,
                            subtitle: Some(&lat_sub),
                            ..Default::default()
                        },
                        |_| {},
                        |ui| {
                            ui.add(
                                egui::Label::new(theme::kpi_value(&lat_val, p.fg_primary))
                                    .truncate(),
                            );
                        },
                    );

                    theme::kpi_tile(
                        ui,
                        last_tile_w,
                        theme::KpiTile {
                            label: "DROPOUTS",
                            help: Some(HELP_DROPOUTS),
                            subtitle: Some(xrun_sub),
                            ..Default::default()
                        },
                        |ui| {
                            if status.xruns > 0
                                && ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Reset")
                                                .size(10.5)
                                                .color(p.fg_secondary),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Reset dropout counter to 0")
                                    .clicked()
                            {
                                self.backend.send(PanelCommand::ResetXruns);
                            }
                        },
                        |ui| {
                            ui.label(theme::kpi_value(status.xruns.to_string(), xrun_color));
                        },
                    );
                });
            } else {
                egui::Frame::new()
                    .fill(p.bg_elevated)
                    .stroke(egui::Stroke::new(1.0, p.border_subtle))
                    .corner_radius(theme::ROUND_MD)
                    .inner_margin(egui::Margin::symmetric(14, 11))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "Waiting for a music app or DAW to select DryPath.",
                                )
                                .size(13.0)
                                .color(p.fg_muted),
                            )
                            .wrap(),
                        );
                    });
            }

            ui.add_space(8.0);
            let connected = self.status.is_some();
            let out_active = connected || self.test_tone.is_running();
            draw_peak_meter(ui, "Out", &self.meter_out, out_active);
            if has_input {
                draw_peak_meter(ui, "In", &self.meter_in, connected);
            }
            draw_meter_scale(ui);
        });
    }

    fn render_configuration_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        theme::section_with_meta(ui, "Setup", None, None, |ui| {
            self.render_profile_controls(ui, p);
            ui.add_space(GRID_ROW_GAP);
            // Profile selection can change the editor during this frame.
            let scope_status = self.status_matches_editing_scope().cloned();
            const REFRESH_BTN_W: f32 = 82.0;
            let row_h = ui.spacing().interact_size.y;

            // Row 1: Audio Mode
            theme::form_row(
                ui,
                LABEL_COL_W,
                GRID_COL_GAP,
                "Audio Mode",
                Some(HELP_AUDIO_MODE),
                |ui, _ctrl_w| {
                    if theme::segmented(
                        ui,
                        &mut self.editor.mode,
                        &[
                            (AudioMode::Shared, "Shared"),
                            (AudioMode::Exclusive, "Exclusive"),
                        ],
                    ) {
                        self.dirty = true;
                    }
                },
            );
            ui.add_space(GRID_ROW_GAP);

            // Row 2: Output Device + Refresh
            theme::form_row(
                ui,
                LABEL_COL_W,
                GRID_COL_GAP,
                "Output Device",
                None,
                |ui, ctrl_w| {
                    let output_combo_w = (ctrl_w - REFRESH_BTN_W - 10.0).max(150.0);
                    let out_label = self.selected_device_label(
                        EndpointDirection::Output,
                        self.editor.output_device_id.as_deref(),
                    );
                    let out_hover = self
                        .selected_output_endpoint()
                        .map(format_endpoint_tooltip)
                        .unwrap_or_else(|| out_label.clone());
                    ui.allocate_ui_with_layout(
                        egui::vec2(ctrl_w, row_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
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
                                            .on_hover_text(
                                                "Automatically follows your current Windows default playback device.",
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
                                                .on_hover_text(format_endpoint_tooltip(ep))
                                                .changed()
                                            {
                                                self.dirty = true;
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text(out_hover);
                            });
                            if ui
                                .add_sized([REFRESH_BTN_W, row_h], egui::Button::new("Refresh"))
                                .clicked()
                            {
                                self.backend.send(PanelCommand::RefreshDevices);
                            }
                        },
                    );
                },
            );
            ui.add_space(GRID_ROW_GAP);

            // Row 3: Input Device
            let in_label = self.selected_device_label(
                EndpointDirection::Input,
                self.editor.input_device_id.as_deref(),
            );
            theme::form_row(
                ui,
                LABEL_COL_W,
                GRID_COL_GAP,
                "Input Device",
                Some(HELP_INPUT_DEVICE),
                |ui, ctrl_w| {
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
                                    theme::semibold("Microphones & Line Inputs")
                                        .size(11.5)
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
                                        .on_hover_text(format_endpoint_tooltip(ep))
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            }

                            ui.separator();
                            ui.label(
                                theme::semibold("Desktop Audio (Loopback)")
                                    .size(11.5)
                                    .color(p.fg_muted),
                            );
                            if ui
                                .selectable_value(
                                    &mut self.editor.input_device_id,
                                    Some(LOOPBACK_DEFAULT_ID.to_string()),
                                    "System Default Playback (Loopback)",
                                )
                                .on_hover_text(
                                    "Records Windows audio playing through your default speakers or headphones.",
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
                                    .on_hover_text(format!(
                                        "Records Windows audio playing through {}.\n{}",
                                        ep.name,
                                        format_endpoint_tooltip(ep)
                                    ))
                                    .changed()
                                {
                                    self.dirty = true;
                                }
                            }
                        })
                        .response
                        .on_hover_text(&in_label);
                },
            );
            ui.add_space(GRID_ROW_GAP);

            // Row 4: Buffer Size
            let display_rate = scope_status
                .as_ref()
                .map(|s| s.sample_rate)
                .or_else(|| {
                    if self.editor.mode == AudioMode::Shared {
                        self.selected_output_endpoint().and_then(|e| e.sample_rate)
                    } else {
                        None
                    }
                })
                .unwrap_or(self.editor.sample_rate)
                .max(1);
            let shared_min = if self.editor.mode == AudioMode::Shared {
                self.selected_output_endpoint()
                    .and_then(|e| e.min_period_frames)
            } else {
                None
            };
            let selected_buf_ms = frames_to_ms(self.editor.buffer_frames, display_rate);
            let selected_buf_text = format!(
                "{} frames ({selected_buf_ms:.1} ms)",
                self.editor.buffer_frames
            );
            theme::form_row(
                ui,
                LABEL_COL_W,
                GRID_COL_GAP,
                "Buffer Size",
                Some(HELP_BUFFER_SIZE),
                |ui, ctrl_w| {
                    ui.horizontal(|ui| {
                        ui.set_max_width(ctrl_w);
                        egui::ComboBox::from_id_salt("buffer_frames")
                            .width(180.0)
                            .selected_text(selected_buf_text)
                            .show_ui(ui, |ui| {
                                for &frames in BUFFER_PRESETS {
                                    let ms = frames_to_ms(frames, display_rate);
                                    let label = if shared_min.is_some_and(|m| frames < m) {
                                        format!("{frames} frames ({ms:.1} ms) · below Shared min")
                                    } else {
                                        format!("{frames} frames ({ms:.1} ms)")
                                    };
                                    if ui
                                        .selectable_value(
                                            &mut self.editor.buffer_frames,
                                            frames,
                                            label,
                                        )
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            });
                        let note = if let Some(status) = &scope_status {
                            let actual = status.actual_period_frames;
                            let ms = frames_to_ms(actual, status.sample_rate);
                            (actual != self.editor.buffer_frames)
                                .then(|| format!("Using {actual} frames ({ms:.1} ms)"))
                        } else if self.editor.mode == AudioMode::Shared
                            && let Some(ep) = self.selected_output_endpoint()
                            && let (Some(min_p), Some(max_p)) =
                                (ep.min_period_frames, ep.max_period_frames)
                        {
                            Some(if min_p == max_p {
                                let min_ms = frames_to_ms(min_p, display_rate);
                                format!("Shared min: {min_p} frames ({min_ms:.1} ms)")
                            } else {
                                format!("Shared range: {min_p}–{max_p} frames")
                            })
                        } else {
                            None
                        };
                        if let Some(note) = note {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(note).size(12.0).color(p.fg_muted),
                                )
                                .wrap(),
                            );
                        }
                    });
                },
            );
        });

        // Standalone contextual banners below Setup (stays completely hidden when optimal).
        let scope_status = self.status_matches_editing_scope().cloned();
        let advice = evaluate_latency_advice(
            &self.editor,
            scope_status.as_ref(),
            self.selected_output_endpoint(),
        );
        let loopback_fallback_shown = scope_status.as_ref().and_then(|s| s.fallback_reason)
            == Some(ExclusiveFallbackReason::LoopbackRequiresShared);

        if let Some(advice) = advice {
            ui.add_space(SECTION_GAP);
            let accent = match advice.severity {
                AdviceSeverity::Warning => p.warning,
                AdviceSeverity::Info => p.info,
            };
            theme::banner_callout(ui, accent, &advice.title, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&advice.message)
                            .size(12.5)
                            .color(p.fg_secondary),
                    )
                    .wrap(),
                );
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if advice.suggest_exclusive && ui.button("Switch to Exclusive").clicked() {
                        self.editor.mode = AudioMode::Exclusive;
                        self.dirty = true;
                    }
                    if !loopback_fallback_shown {
                        let (settings_label, settings_tip) = if advice.open_classic_sound_cpl {
                            (
                                "Classic Sound Control Panel",
                                "Double-click your output device -> Advanced tab -> check \"Allow applications to take exclusive control of this device\".",
                            )
                        } else {
                            (
                                "Windows Sound Settings",
                                "Opens Settings -> System -> Sound. Click your output device, then set Audio enhancements and Spatial audio to Off.",
                            )
                        };
                        if ui
                            .button(settings_label)
                            .on_hover_text(settings_tip)
                            .clicked()
                            && let Err(err) =
                                open_windows_sound_settings(advice.open_classic_sound_cpl)
                        {
                            self.status_message = err;
                            self.status_is_error = true;
                        }
                    } else if ui.button("Switch to Shared").clicked() {
                        self.editor.mode = AudioMode::Shared;
                        self.dirty = true;
                    }
                });
            });
        }

        if !loopback_fallback_shown
            && let Some(hint) = evaluate_loopback_hint(&self.editor, &self.devices)
        {
            ui.add_space(SECTION_GAP);
            let accent = match hint.severity {
                AdviceSeverity::Warning => p.warning,
                AdviceSeverity::Info => p.info,
            };
            theme::banner_callout(ui, accent, &hint.title, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&hint.message)
                            .size(12.5)
                            .color(p.fg_secondary),
                    )
                    .wrap(),
                );
                if hint.suggest_shared {
                    ui.add_space(8.0);
                    if ui.button("Switch to Shared").clicked() {
                        self.editor.mode = AudioMode::Shared;
                        self.dirty = true;
                    }
                }
            });
        }
    }

    fn render_engine_tuning_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let summary = format!(
            "{} Hz · {}",
            self.editor.sample_rate,
            format_sample_type(self.editor.sample_type)
        );
        let scope_status = self.status_matches_editing_scope().cloned();
        let is_exclusive = self.editor.mode == AudioMode::Exclusive;
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled();

        theme::collapsible_section(
            ui,
            "drypath_engine_tuning",
            "Advanced Settings",
            Some(&summary),
            self.tuning_default_open,
            |ui| {
                theme::form_row(
                    ui,
                    LABEL_COL_W,
                    GRID_COL_GAP,
                    "Sample Rate",
                    Some(HELP_SAMPLE_RATE),
                    |ui, ctrl_w| {
                        ui.horizontal(|ui| {
                            ui.set_max_width(ctrl_w);
                            egui::ComboBox::from_id_salt("sample_rate")
                                .width(140.0)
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
                            let note = if let Some(status) = &scope_status {
                                Some(format!("Active: {} Hz", status.sample_rate))
                            } else if self.editor.mode == AudioMode::Shared {
                                Some("Controlled by Windows in Shared Mode".to_string())
                            } else {
                                None
                            };
                            if let Some(note) = note {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(note).size(12.0).color(p.fg_muted),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                    },
                );
                ui.add_space(GRID_ROW_GAP);

                theme::form_row(
                    ui,
                    LABEL_COL_W,
                    GRID_COL_GAP,
                    "Sample Format",
                    Some(HELP_SAMPLE_FORMAT),
                    |ui, _ctrl_w| {
                        egui::ComboBox::from_id_salt("sample_type")
                            .width(140.0)
                            .selected_text(format_sample_type(self.editor.sample_type))
                            .show_ui(ui, |ui| {
                                for st in
                                    [SampleType::Float32, SampleType::Int24, SampleType::Int16]
                                {
                                    if ui
                                        .selectable_value(
                                            &mut self.editor.sample_type,
                                            st,
                                            format_sample_type(st),
                                        )
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            });
                    },
                );

                if is_exclusive || has_input {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);
                }

                // Full-width wrapping checkboxes (outside Grid so text wraps cleanly without clipping).
                ui.scope(|ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    ui.spacing_mut().item_spacing.y = 10.0;
                    if is_exclusive {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut self.editor.exclusive_fallback_to_shared,
                                    "Fall back to Shared Mode if Exclusive is busy or blocked",
                                )
                                .changed()
                            {
                                self.dirty = true;
                            }
                            theme::help_badge(ui, HELP_EXCLUSIVE_FALLBACK);
                        });

                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut self.editor.auto_release_exclusive,
                                    "Release Exclusive access when idle or stopped",
                                )
                                .changed()
                            {
                                self.dirty = true;
                            }
                            theme::help_badge(ui, HELP_EXCLUSIVE_AUTO_RELEASE);
                        });

                        if self.editor.auto_release_exclusive {
                            ui.indent("exclusive_idle_indent", |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new("Idle timeout:").color(p.fg_secondary),
                                    );
                                    let mut idle_secs =
                                        self.editor.auto_release_idle_ms.div_ceil(1000).min(60);
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut idle_secs)
                                                .range(0..=60)
                                                .speed(0.2)
                                                .suffix(" s"),
                                        )
                                        .changed()
                                    {
                                        self.editor.auto_release_idle_ms = idle_secs * 1000;
                                        self.dirty = true;
                                    }
                                    ui.label(
                                        egui::RichText::new("(0 s = release immediately on stop)")
                                            .size(12.0)
                                            .color(p.fg_muted),
                                    );
                                });
                            });
                        }
                    }

                    if has_input {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut self.editor.drift_compensation,
                                    "Keep separate input and output devices in sync",
                                )
                                .changed()
                            {
                                self.dirty = true;
                            }
                            theme::help_badge(ui, HELP_DRIFT_COMP);
                        });
                    }
                });
            },
        );
    }

    fn diagnostics_report(&self) -> String {
        let status = self.status.as_ref();
        // Read saved settings so unsaved edits or another profile's editor values
        // aren't reported as the connected host's requested settings.
        let saved = load_config();
        let scope = match status {
            Some(s) => s.active_host.as_deref().or(s.active_profile.as_deref()),
            None => self.editing_profile.as_deref(),
        };
        let (config, profile) = saved.resolve_for_host(scope);
        let host = match status {
            Some(s) => s.active_host.as_deref().unwrap_or("Unknown"),
            None => "Not connected",
        };
        let input = self.selected_device_label(
            EndpointDirection::Input,
            config.input_device_id.as_deref(),
        );
        let output = self.selected_device_label(
            EndpointDirection::Output,
            config.output_device_id.as_deref(),
        );
        let mut report = format!(
            "DryPath diagnostics\nPanel version: {}\nASIO host: {host}\n\n\
             Saved settings ({})\nInput: {input}\nOutput: {output}\n\
             Requested mode: {:?}\nRequested sample rate: {} Hz\nRequested buffer: {} frames\n",
            env!("CARGO_PKG_VERSION"),
            profile.as_deref().unwrap_or("Global defaults"),
            config.mode,
            config.sample_rate,
            config.buffer_frames,
        );

        if let Some(s) = status {
            let stream = if s.exclusive_released_for_idle {
                "Idle (exclusive device released)"
            } else if s.streaming {
                "Streaming"
            } else {
                "Stopped"
            };
            let fallback = match s.fallback_reason {
                Some(ExclusiveFallbackReason::DeviceInUse) => "Output device in use",
                Some(ExclusiveFallbackReason::ExclusiveNotAllowed) => {
                    "Exclusive mode disabled in Windows"
                }
                Some(ExclusiveFallbackReason::LoopbackRequiresShared) => {
                    "Loopback on the output device requires Shared mode"
                }
                None => "None",
            };
            report.push_str(&format!(
                "\nDriver status\nStream: {stream}\nNegotiated mode: {:?}\nSample rate: {} Hz\n\
                 Buffer period: {} frames\nInput latency: {:.2} ms\nOutput latency: {:.2} ms\n\
                 Dropouts: {}\nFallback: {fallback}\n",
                s.negotiated_mode,
                s.sample_rate,
                s.actual_period_frames,
                s.input_latency_ms,
                s.output_latency_ms,
                s.xruns,
            ));
        } else {
            report.push_str("\nDriver status unavailable while offline.\n");
        }
        report
    }

    fn render_diagnostics_tab(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        if theme::secondary_button(ui, "Copy diagnostics")
            .on_hover_text("Copy saved audio settings and available driver status to the clipboard")
            .clicked()
        {
            ui.ctx().copy_text(self.diagnostics_report());
            self.status_message = "Diagnostics copied to clipboard.".to_string();
            self.status_is_error = false;
        }
        ui.add_space(SECTION_GAP);

        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        // Card 1: Latency Breakdown
        let lat_meta = self.status.as_ref().map(|s| {
            let total = if has_input {
                s.input_latency_ms + s.output_latency_ms
            } else {
                s.output_latency_ms
            };
            format!("{total:.2} ms total")
        });
        theme::section_with_meta(
            ui,
            "Latency Breakdown",
            lat_meta.as_deref(),
            Some(HELP_LATENCY_BREAKDOWN),
            |ui| {
                if let Some(status) = self.status.clone() {
                    draw_latency_breakdown_bar(ui, &status, has_input);
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Open a music app using DryPath to inspect how your total latency is split.",
                            )
                            .size(12.5)
                            .color(p.fg_muted),
                        )
                        .wrap(),
                    );
                }
            },
        );

        ui.add_space(SECTION_GAP);

        // Card 2: Clock & Buffer Health
        let health_meta = self.status.as_ref().map(|s| {
            if !s.streaming {
                "Connected".to_string()
            } else if s.xruns == 0 {
                "Healthy".to_string()
            } else {
                format!("{} dropouts", s.xruns)
            }
        });
        theme::section_with_meta(
            ui,
            "Clock & Buffer Health",
            health_meta.as_deref(),
            None,
            |ui| {
                let row_h = ui.spacing().interact_size.y;

                if let Some(status) = self.status.clone() {
                    theme::form_row(
                        ui,
                        LABEL_COL_W,
                        GRID_COL_GAP,
                        "Dropouts",
                        Some(HELP_DROPOUTS),
                        |ui, ctrl_w| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(ctrl_w, row_h),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let xrun_color = if status.xruns == 0 {
                                        p.success
                                    } else {
                                        p.error
                                    };
                                    ui.label(
                                        egui::RichText::new(status.xruns.to_string())
                                            .monospace()
                                            .size(13.5)
                                            .color(xrun_color),
                                    );
                                    if ui
                                        .add_enabled(
                                            status.xruns > 0,
                                            egui::Button::new("Reset").small(),
                                        )
                                        .on_hover_text("Reset dropout counter to 0")
                                        .clicked()
                                    {
                                        self.backend.send(PanelCommand::ResetXruns);
                                    }
                                },
                            );
                        },
                    );

                    if has_input {
                        ui.add_space(GRID_ROW_GAP);
                        theme::form_row(
                            ui,
                            LABEL_COL_W,
                            GRID_COL_GAP,
                            "Clock Drift",
                            Some(HELP_CLOCK_DRIFT),
                            |ui, ctrl_w| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ctrl_w, row_h),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        if !status.streaming {
                                            ui.label(
                                                egui::RichText::new(
                                                    "Idle (play or record to measure)",
                                                )
                                                .size(12.5)
                                                .color(p.fg_muted),
                                            );
                                        } else if !status.drift_compensation_active {
                                            ui.label(
                                                egui::RichText::new("Off (clock sync disabled)")
                                                    .size(12.5)
                                                    .color(p.fg_muted),
                                            );
                                        } else {
                                            let ppm = self.telemetry.drift_ppm;
                                            let (ppm_health, ppm_color) = if ppm.abs() < 250.0 {
                                                ("Normal", p.success)
                                            } else if ppm.abs() < 1_000.0 {
                                                ("Elevated", p.warning)
                                            } else {
                                                ("High", p.error)
                                            };
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{ppm:+.1} ppm ({ppm_health})"
                                                ))
                                                .monospace()
                                                .size(13.0)
                                                .color(ppm_color),
                                            );
                                        }
                                    },
                                );
                            },
                        );

                        ui.add_space(GRID_ROW_GAP);
                        theme::form_row(
                            ui,
                            LABEL_COL_W,
                            GRID_COL_GAP,
                            "Input Buffer",
                            Some(HELP_INPUT_BUFFER),
                            |ui, ctrl_w| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ctrl_w, row_h),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_max_width(ctrl_w);
                                        draw_ring_fill_gauge(
                                            ui,
                                            self.telemetry.ring_fill_ratio,
                                            self.telemetry.ring_target_ratio,
                                            status.streaming,
                                        );
                                    },
                                );
                            },
                        );
                    }
                } else {
                    ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Live dropout count, clock drift, and input buffer health appear while an audio app is connected.",
                        )
                        .size(12.5)
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
                }
            },
        );

        ui.add_space(SECTION_GAP);

        // Card 3: Built-in Test Tone
        theme::section_with_meta(ui, "Test Tone", Some("440 Hz · -18 dBFS"), None, |ui| {
            let host_streaming = self.host_is_actively_streaming();
            let tone_running = self.test_tone.is_running();

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let clicked = if tone_running {
                    theme::secondary_button(ui, "Stop Test Tone").clicked()
                } else {
                    theme::primary_button(ui, !host_streaming, "Play Test Tone").clicked()
                };
                if clicked {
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

            ui.add_space(8.0);
            let out_active = self.status.is_some() || tone_running;
            draw_peak_meter(ui, "Out", &self.meter_out, out_active);
            ui.add_space(2.0);
            draw_meter_scale(ui);

            if host_streaming {
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Disabled while an audio app is actively playing or recording.",
                        )
                        .size(12.0)
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
            } else if let Some(info) = self.test_tone.info() {
                ui.add_space(8.0);
                let color = if info.fallback_reason.is_some() {
                    p.warning
                } else {
                    p.success
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(info.summary_line())
                            .size(12.0)
                            .color(color),
                    )
                    .wrap(),
                );
            } else if let Some(err) = &self.test_tone_error {
                ui.add_space(8.0);
                ui.add(egui::Label::new(egui::RichText::new(err).size(12.0).color(p.error)).wrap());
            }
        });

        ui.add_space(SECTION_GAP);

        // Card 4: System Audio & Settings File
        theme::section(ui, "System Audio", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if theme::secondary_button(ui, "Windows Sound Settings")
                    .on_hover_text(
                        "Opens Settings -> System -> Sound. Click your output device, then set Audio enhancements and Spatial audio to Off.",
                    )
                    .clicked()
                    && let Err(err) = open_windows_sound_settings(false)
                {
                    self.status_message = err;
                    self.status_is_error = true;
                }
                if theme::secondary_button(ui, "Classic Sound Control Panel")
                    .on_hover_text(
                        "Open the classic Windows Sound dialog to enable Exclusive Mode permissions or change your device's default sample rate.",
                    )
                    .clicked()
                    && let Err(err) = open_windows_sound_settings(true)
                {
                    self.status_message = err;
                    self.status_is_error = true;
                }
            });

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);

            let cfg_path = config_path();
            let cfg_str = cfg_path.display().to_string();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if ui
                    .button("Open Folder")
                    .on_hover_text("Open the configuration folder in Windows Explorer")
                    .clicked()
                    && let Err(err) = open_config_folder(&cfg_path)
                {
                    self.status_message = err;
                    self.status_is_error = true;
                }
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&cfg_str)
                            .monospace()
                            .size(11.5)
                            .color(p.fg_muted),
                    )
                    .truncate(),
                )
                .on_hover_text(&cfg_str);
            });

            ui.add_space(10.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "DryPath v{} · GPL-3.0-or-later",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .size(11.5)
                    .color(p.fg_muted),
                )
                .wrap(),
            );
        });
    }

    fn render_ui(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui);
        self.render_top_bar(ui, p);
        self.render_footer(ui, p);

        // Keep CentralPanel flush so the ScrollArea's vertical scrollbar sits cleanly at the
        // window's right edge, with generous content margins inside the scroll viewport.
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
                            .inner_margin(egui::Margin::symmetric(18, 12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                match self.active_tab {
                                    PanelTab::Audio => {
                                        self.render_telemetry_section(ui, p);
                                        ui.add_space(SECTION_GAP);
                                        self.render_configuration_section(ui, p);
                                        ui.add_space(SECTION_GAP);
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

impl eframe::App for DryPathPanelApp {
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
    use drypath_common::ExclusiveFallbackReason;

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
                // Check for unexpected ellipsis truncation on static labels (allow intentional
                // truncation on long device names, long host exe names, and long footer paths).
                let t = text.galley.text();
                let allowed_elide = t.contains("Speakers")
                    || t.contains("Microphone")
                    || t.contains("Desktop Audio:")
                    || t.contains("Ableton")
                    || t.contains("Saved to ")
                    || t.contains("config.toml");
                if text.galley.elided && !allowed_elide {
                    issues.push(format!(
                        "TEXT ELIDED: {t:?} (right={text_right:.1}, limit={effective_limit:.1})"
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
        let mut app = DryPathPanelApp {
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
            status_message: "Saved to C:\\Users\\example\\AppData\\Roaming\\drypath\\config.toml (takes effect on next DAW launch).".to_string(),
            status_is_error: false,
            dirty: true,
            tuning_default_open: true,
        };
        app.stored_config.host_profiles.insert(
            "Ableton Live 12 Suite.exe".to_string(),
            HostProfileOverride::from_core_settings(&app.editor),
        );

        let min_w = MIN_WINDOW_SIZE[0];
        // Test both tabs across tall (no scrollbar) and short (scrollbar active) viewports at minimum width.
        for tab in [PanelTab::Audio, PanelTab::Diagnostics] {
            app.active_tab = tab;
            for height in [900.0_f32, MIN_WINDOW_SIZE[1]] {
                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(min_w, height),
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

                let (text_count, issues) = collect_layout_issues(&last_shapes, min_w);
                assert!(
                    text_count >= 15,
                    "Expected tab {tab:?} to render >= 15 text runs, got {text_count}"
                );
                assert!(
                    issues.is_empty(),
                    "Found horizontal layout issues on {tab:?} at {min_w}x{height}px:\n{}",
                    issues.join("\n")
                );
            }
        }

        // Also verify offline Shared Mode (triggers "Will use 480 frames..." advisor + Shared min note)
        // at minimum width with zero horizontal clipping.
        app.active_tab = PanelTab::Audio;
        app.status = None;
        app.editor.mode = AudioMode::Shared;
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(min_w, 900.0),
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
        let (_, offline_issues) = collect_layout_issues(&last_shapes, min_w);
        assert!(
            offline_issues.is_empty(),
            "Found horizontal layout issues in offline Shared Mode at {min_w}px:\n{}",
            offline_issues.join("\n")
        );
    }

    #[test]
    fn layout_invariants_enforce_alignment_equal_kpi_tiles_and_row_spacing() {
        let ctx = egui::Context::default();
        theme::install(&ctx);

        let (backend, _cmd_rx) = PanelBackend::dummy();
        let mut app = DryPathPanelApp {
            backend,
            active_tab: PanelTab::Audio,
            stored_config: DriverConfig::default(),
            editing_profile: None,
            editor: DriverConfig {
                mode: AudioMode::Shared,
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
            adding_profile: false,
            confirm_delete_profile: None,
            new_profile_name: String::new(),
            status: Some(DriverStatus {
                active_host: Some("reaper.exe".to_string()),
                streaming: true,
                negotiated_mode: AudioMode::Shared,
                sample_rate: 48_000,
                actual_period_frames: 480,
                input_latency_ms: 10.0,
                output_latency_ms: 10.0,
                xruns: 3,
                exclusive_released_for_idle: false,
                fallback_reason: None,
                active_profile: None,
                output_engine_latency_ms: 2.0,
                output_buffer_latency_ms: 8.0,
                input_engine_latency_ms: 2.0,
                input_buffer_latency_ms: 4.0,
                drift_ring_latency_ms: 4.0,
                drift_compensation_active: true,
            }),
            devices: vec![
                EndpointInfo {
                    id: "dac-1".to_string(),
                    name: "Headphones (Realtek Audio)".to_string(),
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
                    name: "Microphone Array (Realtek Audio)".to_string(),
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
                peak_in: 0.4,
                peak_out: 0.7,
                ring_fill_ratio: 0.5,
                drift_ppm: 4.2,
                ring_target_ratio: 0.5,
            },
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            test_tone: TestTonePlayer::new(),
            test_tone_error: None,
            status_message: "Connected to reaper.exe".to_string(),
            status_is_error: false,
            dirty: false,
            tuning_default_open: true,
        };

        struct PaintedPrimitives {
            texts: Vec<(String, egui::Rect)>,
            rects: Vec<egui::Rect>,
            circles: Vec<(egui::Pos2, f32)>,
        }

        fn collect_primitives(shapes: &[egui::epaint::ClippedShape]) -> PaintedPrimitives {
            fn walk(shape: &egui::Shape, out: &mut PaintedPrimitives) {
                match shape {
                    egui::Shape::Text(t) => {
                        let r = t.galley.rect.translate(t.pos.to_vec2());
                        out.texts.push((t.galley.text().to_string(), r));
                    }
                    egui::Shape::Rect(r) => out.rects.push(r.rect),
                    egui::Shape::Circle(c) => out.circles.push((c.center, c.radius)),
                    egui::Shape::Vec(v) => {
                        for child in v {
                            walk(child, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = PaintedPrimitives {
                texts: Vec::new(),
                rects: Vec::new(),
                circles: Vec::new(),
            };
            for cs in shapes {
                walk(&cs.shape, &mut out);
            }
            out
        }

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(DEFAULT_WINDOW_SIZE[0], 1400.0),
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

        let PaintedPrimitives {
            texts,
            rects,
            circles,
        } = collect_primitives(&last_shapes);
        let find_text = |exact: &str| -> egui::Rect {
            texts
                .iter()
                .find(|(t, _)| t == exact)
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("expected text {exact:?} to be rendered"))
        };
        let smallest_enclosing_rect = |inner: egui::Rect, min_h: f32, max_h: f32| -> egui::Rect {
            rects
                .iter()
                .copied()
                .filter(|r| {
                    r.contains_rect(inner.shrink(0.5)) && r.height() >= min_h && r.height() <= max_h
                })
                .min_by(|a, b| a.area().total_cmp(&b.area()))
                .unwrap_or_else(|| panic!("expected enclosing rect for {inner:?}"))
        };

        // 1. All 3 KPI tiles must share identical top & bottom edges, equal heights,
        // and aligned internal text rows (header, value, subtitle).
        let kpi_tiles: Vec<egui::Rect> = ["MODE", "ROUND-TRIP", "DROPOUTS"]
            .into_iter()
            .map(|lbl| smallest_enclosing_rect(find_text(lbl), 60.0, 95.0))
            .collect();
        for w in kpi_tiles.windows(2) {
            assert!(
                (w[0].min.y - w[1].min.y).abs() <= 0.5,
                "KPI tile top edges misaligned: {:?} vs {:?}",
                w[0],
                w[1]
            );
            assert!(
                (w[0].max.y - w[1].max.y).abs() <= 0.5,
                "KPI tile bottom edges misaligned: {:?} vs {:?}",
                w[0],
                w[1]
            );
        }
        for row_labels in [
            ["MODE", "ROUND-TRIP", "DROPOUTS"],
            ["Shared", "20.00 ms", "3"],
            ["48000 Hz", "In 10.0 · Out 10.0", "Raise buffer size"],
        ] {
            let row_rects: Vec<egui::Rect> = row_labels.into_iter().map(find_text).collect();
            for w in row_rects.windows(2) {
                assert!(
                    (w[0].center().y - w[1].center().y).abs() <= 0.5,
                    "KPI row {:?} vertically misaligned: {:?} vs {:?}",
                    row_labels,
                    w[0],
                    w[1]
                );
            }
        }

        // 2. Every form label across Setup AND expanded Advanced Settings must share the exact same left rail.
        let form_labels = [
            "Audio Mode",
            "Output Device",
            "Input Device",
            "Buffer Size",
            "Sample Rate",
            "Sample Format",
        ];
        let label_rects: Vec<(&str, egui::Rect)> = form_labels
            .into_iter()
            .map(|name| (name, find_text(name)))
            .collect();
        let rail_x = label_rects[0].1.min.x;
        for (name, r) in &label_rects {
            assert!(
                (r.min.x - rail_x).abs() <= 1.0,
                "Form label {name:?} drifted off left rail: x={:.1} vs expected {rail_x:.1}",
                r.min.x
            );
        }

        // 3. Right-column controls across Setup & Advanced Settings must align on the same left rail,
        //    keep >= 10px vertical gap, and center vertically with their labels.
        let sr_label = find_text("Sample Rate");
        let sf_label = find_text("Sample Format");
        let sr_val = texts
            .iter()
            .find(|(t, r)| t == "48000 Hz" && r.min.x > rail_x + LABEL_COL_W)
            .map(|(_, r)| *r)
            .expect("expected Sample Rate ComboBox text '48000 Hz'");
        let sf_val = texts
            .iter()
            .find(|(t, r)| t == "32-bit Float" && r.min.x > rail_x + LABEL_COL_W)
            .map(|(_, r)| *r)
            .expect("expected Sample Format ComboBox text '32-bit Float'");
        let buf_val = texts
            .iter()
            .find(|(t, r)| t.starts_with("128 frames") && r.min.x > rail_x + LABEL_COL_W)
            .map(|(_, r)| *r)
            .expect("expected Buffer Size ComboBox text");
        let sr_combo = smallest_enclosing_rect(sr_val, 22.0, 40.0);
        let sf_combo = smallest_enclosing_rect(sf_val, 22.0, 40.0);
        let buf_combo = smallest_enclosing_rect(buf_val, 22.0, 40.0);

        for (name, rect) in [("Sample Rate", sr_combo), ("Sample Format", sf_combo)] {
            assert!(
                (rect.min.x - buf_combo.min.x).abs() <= 1.0,
                "{name} dropdown misaligned with Buffer Size column: x={:.1} vs {:.1}",
                rect.min.x,
                buf_combo.min.x
            );
        }

        let vertical_gap = sf_combo.min.y - sr_combo.max.y;
        assert!(
            vertical_gap >= 10.0,
            "Sample Rate and Sample Format controls are squished together: gap={vertical_gap:.1}px (sr={sr_combo:?}, sf={sf_combo:?})"
        );
        assert!(
            (sr_label.center().y - sr_combo.center().y).abs() <= 3.0,
            "Sample Rate label not vertically centered with dropdown: label_y={:.1} vs combo_y={:.1}",
            sr_label.center().y,
            sr_combo.center().y
        );
        assert!(
            (sf_label.center().y - sf_combo.center().y).abs() <= 3.0,
            "Sample Format label not vertically centered with dropdown: label_y={:.1} vs combo_y={:.1}",
            sf_label.center().y,
            sf_combo.center().y
        );

        // 4. Status pill dot in the top bar must sit strictly to the left of the status label.
        let pill_text = texts
            .iter()
            .find(|(t, _)| t.starts_with("Streaming"))
            .map(|(_, r)| *r)
            .expect("expected Streaming status pill text");
        let pill_dot = circles
            .iter()
            .copied()
            .find(|(center, radius)| {
                *radius >= 2.5 && *radius <= 4.5 && (center.y - pill_text.center().y).abs() <= 4.0
            })
            .expect("expected status pill dot in top bar");
        assert!(
            pill_dot.0.x < pill_text.min.x,
            "Status pill dot must be left of text: dot_x={:.1}, text_left={:.1}",
            pill_dot.0.x,
            pill_text.min.x
        );
        let pill_rect = smallest_enclosing_rect(pill_text, 18.0, 40.0);
        assert!(
            pill_rect.width() <= pill_text.width() + 44.0 && pill_rect.height() <= 30.0,
            "Status pill must shrink-wrap tightly around its content: pill_rect={pill_rect:?}, text={pill_text:?}"
        );

        // 5. No two distinct text runs may overlap vertically & horizontally on Audio tab.
        for i in 0..texts.len() {
            for j in (i + 1)..texts.len() {
                let inter = texts[i].1.intersect(texts[j].1);
                assert!(
                    inter.width() <= 0.5 || inter.height() <= 0.5,
                    "Overlapping text runs on Audio tab: {:?} ({:?}) and {:?} ({:?})",
                    texts[i].0,
                    texts[i].1,
                    texts[j].0,
                    texts[j].1
                );
            }
        }

        // 6. Verify Diagnostics tab shares the exact same left label rail and has zero overlapping text.
        app.active_tab = PanelTab::Diagnostics;
        let mut diag_shapes = Vec::new();
        for _ in 0..3 {
            let mut output = ctx.run_ui(raw_input.clone(), |ui| {
                app.render_ui(ui);
            });
            output.textures_delta.clear();
            diag_shapes = output.shapes;
        }
        let diag = collect_primitives(&diag_shapes);
        for name in ["Dropouts", "Clock Drift", "Input Buffer"] {
            let r = diag
                .texts
                .iter()
                .find(|(t, _)| t == name)
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("expected Diagnostics label {name:?}"));
            assert!(
                (r.min.x - rail_x).abs() <= 1.0,
                "Diagnostics label {name:?} drifted off Audio tab left rail: x={:.1} vs {rail_x:.1}",
                r.min.x
            );
        }
        for i in 0..diag.texts.len() {
            for j in (i + 1)..diag.texts.len() {
                let inter = diag.texts[i].1.intersect(diag.texts[j].1);
                assert!(
                    inter.width() <= 0.5 || inter.height() <= 0.5,
                    "Overlapping text runs on Diagnostics tab: {:?} ({:?}) and {:?} ({:?})",
                    diag.texts[i].0,
                    diag.texts[i].1,
                    diag.texts[j].0,
                    diag.texts[j].1
                );
            }
        }
    }

    #[test]
    fn render_visual_previews_to_target_dir() {
        let (backend, _cmd_rx) = PanelBackend::dummy();
        let mut app = DryPathPanelApp {
            backend,
            active_tab: PanelTab::Audio,
            stored_config: DriverConfig::default(),
            editing_profile: Some("reaper.exe".to_string()),
            editor: DriverConfig {
                mode: AudioMode::Exclusive,
                input_device_id: Some("mic-1".to_string()),
                output_device_id: Some("dac-1".to_string()),
                sample_rate: 48_000,
                buffer_frames: 64,
                sample_type: SampleType::Float32,
                drift_compensation: true,
                auto_release_exclusive: true,
                auto_release_idle_ms: 15_000,
                exclusive_fallback_to_shared: false,
                ..Default::default()
            },
            adding_profile: false,
            confirm_delete_profile: None,
            new_profile_name: String::new(),
            status: Some(DriverStatus {
                active_host: Some("reaper.exe".to_string()),
                streaming: true,
                negotiated_mode: AudioMode::Exclusive,
                sample_rate: 48_000,
                actual_period_frames: 64,
                input_latency_ms: 2.7,
                output_latency_ms: 2.7,
                xruns: 0,
                exclusive_released_for_idle: false,
                fallback_reason: None,
                active_profile: Some("reaper.exe".to_string()),
                output_engine_latency_ms: 1.4,
                output_buffer_latency_ms: 1.3,
                input_engine_latency_ms: 1.4,
                input_buffer_latency_ms: 0.7,
                drift_ring_latency_ms: 0.6,
                drift_compensation_active: true,
            }),
            devices: vec![
                EndpointInfo {
                    id: "dac-1".to_string(),
                    name: "Headphones (Realtek Audio)".to_string(),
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
                    name: "USB Audio Interface".to_string(),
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
                peak_in: 0.2,
                peak_out: 0.42,
                ring_fill_ratio: 0.5,
                drift_ppm: 3.2,
                ring_target_ratio: 0.5,
            },
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            test_tone: TestTonePlayer::new(),
            test_tone_error: None,
            status_message: "Connected to reaper.exe".to_string(),
            status_is_error: false,
            dirty: false,
            tuning_default_open: false,
        };
        app.meter_out.update(0.42);
        app.meter_in.update(0.20);
        app.stored_config.host_profiles.insert(
            "reaper.exe".to_string(),
            HostProfileOverride::from_core_settings(&app.editor),
        );

        let out_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target")
            .join("panel_previews");
        std::fs::create_dir_all(&out_dir).unwrap();

        let state = std::cell::RefCell::new(app);
        let theme_installed = std::cell::Cell::new(false);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::Vec2::from(DEFAULT_WINDOW_SIZE))
            .with_theme(egui::Theme::Dark)
            .with_accessibility_check(false)
            .build_ui(|ui| {
                if !theme_installed.replace(true) {
                    theme::install(ui.ctx());
                }
                state.borrow_mut().render_ui(ui);
            });

        harness.run();
        let audio_img = harness.render().expect("wgpu render Audio tab");
        audio_img
            .save(out_dir.join("audio_tab.png"))
            .expect("save audio_tab.png");

        state.borrow_mut().active_tab = PanelTab::Diagnostics;
        harness.run();
        let diag_img = harness.render().expect("wgpu render Diagnostics tab");
        diag_img
            .save(out_dir.join("diagnostics_tab.png"))
            .expect("save diagnostics_tab.png");

        // Use the same seeded state to inspect both themes and the supported minimum size.
        for (name, tab, theme, size) in [
            (
                "audio_light",
                PanelTab::Audio,
                egui::Theme::Light,
                DEFAULT_WINDOW_SIZE,
            ),
            (
                "diagnostics_light",
                PanelTab::Diagnostics,
                egui::Theme::Light,
                DEFAULT_WINDOW_SIZE,
            ),
            (
                "audio_min",
                PanelTab::Audio,
                egui::Theme::Dark,
                MIN_WINDOW_SIZE,
            ),
            (
                "diagnostics_min",
                PanelTab::Diagnostics,
                egui::Theme::Dark,
                MIN_WINDOW_SIZE,
            ),
            (
                "diagnostics_min_light",
                PanelTab::Diagnostics,
                egui::Theme::Light,
                MIN_WINDOW_SIZE,
            ),
            (
                "output_diagnostics",
                PanelTab::Diagnostics,
                egui::Theme::Dark,
                DEFAULT_WINDOW_SIZE,
            ),
            (
                "output_diagnostics_light",
                PanelTab::Diagnostics,
                egui::Theme::Light,
                DEFAULT_WINDOW_SIZE,
            ),
            (
                "output_diagnostics_min",
                PanelTab::Diagnostics,
                egui::Theme::Dark,
                MIN_WINDOW_SIZE,
            ),
            (
                "output_diagnostics_min_light",
                PanelTab::Diagnostics,
                egui::Theme::Light,
                MIN_WINDOW_SIZE,
            ),
        ] {
            state.borrow_mut().active_tab = tab;
            if name.starts_with("output_") {
                let mut app = state.borrow_mut();
                app.editor.input_device_id = None;
                let status = app.status.as_mut().unwrap();
                status.input_latency_ms = 0.0;
                status.input_engine_latency_ms = 0.0;
                status.input_buffer_latency_ms = 0.0;
                status.drift_ring_latency_ms = 0.0;
                status.drift_compensation_active = false;
                status.output_engine_latency_ms = 3.0;
                status.output_buffer_latency_ms = 3.0;
                status.output_latency_ms = 6.0;
            }
            let installed = std::cell::Cell::new(false);
            let mut preview = egui_kittest::Harness::builder()
                .with_size(egui::Vec2::from(size))
                .with_theme(theme)
                .with_accessibility_check(false)
                .build_ui(|ui| {
                    if !installed.replace(true) {
                        theme::install(ui.ctx());
                    }
                    state.borrow_mut().render_ui(ui);
                });
            preview.run();
            preview
                .render()
                .expect("render preview")
                .save(out_dir.join(format!("{name}.png")))
                .expect("save preview");
        }
    }

    #[test]
    fn beginner_friendly_value_formatters_work_as_expected() {
        assert_eq!(format_sample_type(SampleType::Float32), "32-bit Float");
        assert_eq!(format_sample_type(SampleType::Int24), "24-bit");
        assert_eq!(format_sample_type(SampleType::Int16), "16-bit");
        assert!((frames_to_ms(480, 48_000) - 10.0).abs() < 1e-4);

        let ep = EndpointInfo {
            id: "dac-1".to_string(),
            name: "Speakers (Realtek Audio)".to_string(),
            direction: EndpointDirection::Output,
            is_default: true,
            channels: 2,
            sample_rate: Some(48_000),
            min_period_frames: Some(480),
            default_period_frames: Some(480),
            max_period_frames: Some(480),
        };
        assert_eq!(
            format_endpoint_label(&ep),
            "Speakers (Realtek Audio) · Default"
        );
        let tip = format_endpoint_tooltip(&ep);
        assert!(tip.contains("2 ch"));
        assert!(tip.contains("48000 Hz"));
        assert!(tip.contains("Shared min: 480 frames"));
    }

    #[test]
    fn creating_profile_from_unsaved_tweaks_preserves_global_defaults() {
        let global = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 256,
            ..Default::default()
        };
        let (backend, cmd_rx) = PanelBackend::dummy();
        let mut app = DryPathPanelApp {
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
        assert!(
            app.stored_config
                .find_host_profile("Melodics.exe")
                .is_none()
        );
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
