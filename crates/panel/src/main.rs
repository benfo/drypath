#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Binary name `DryPathPanel` uses PascalCase so Cargo emits `DryPathPanel.exe` directly on Windows.
#![allow(non_snake_case)]

mod advisor;
mod backend;
mod icon;
mod meters;
mod test_tone;
mod theme;

use std::time::Duration;

use eframe::egui;
use drypath_common::config::{config_path, load_config};
use drypath_common::constants::SUPPORTED_SAMPLE_RATES;
use drypath_common::{
    AudioMode, DriverConfig, DriverStatus, EndpointDirection, EndpointInfo,
    ExclusiveFallbackReason, HostProfileOverride, InputSource, LOOPBACK_DEFAULT_ID,
    PANEL_WINDOW_TITLE, SampleType, TelemetrySample, format_loopback_input_id, parse_input_source,
};

use crate::advisor::{
    AdviceSeverity, evaluate_latency_advice, evaluate_loopback_hint, open_config_folder,
    open_windows_sound_settings,
};
use crate::backend::{PanelBackend, PanelCommand, PanelEvent};
use crate::meters::{
    MeterState, draw_latency_breakdown_bar, draw_meter_scale, draw_peak_meter,
    draw_ring_fill_gauge,
};
use crate::test_tone::{TestToneChannel, TestTonePlayer, TestToneSettings};

const BUFFER_PRESETS: &[u32] = &[32, 48, 64, 96, 128, 192, 256, 384, 512, 1024];

const DEFAULT_WINDOW_SIZE: [f32; 2] = [680.0, 680.0];
const MIN_WINDOW_SIZE: [f32; 2] = [560.0, 480.0];

const LABEL_COL_W: f32 = 132.0;
const GRID_COL_GAP: f32 = 16.0;
const GRID_ROW_GAP: f32 = 14.0;
const SECTION_GAP: f32 = 14.0;

const OFFLINE_STATUS_MSG: &str = "No audio app connected — saved settings apply on next launch.";

const HELP_PROFILE: &str = "Save separate audio settings for individual apps (e.g. reaper.exe). Profiles apply automatically when that app loads DryPath Audio.";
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
                                Some("Waiting for a music app or DAW to select DryPath Audio."),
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
                        "Reset Defaults"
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
                                let (dot, resp) = ui
                                    .allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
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

    fn render_profile_strip(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let connected_host = self.status.as_ref().and_then(|s| s.active_host.clone());
        let has_profiles = !self.stored_config.host_profiles.is_empty();
        let host_has_profile = connected_host
            .as_deref()
            .is_some_and(|h| self.stored_config.find_host_profile(h).is_some());

        egui::Frame::new()
            .fill(p.bg_card)
            .stroke(egui::Stroke::new(1.0, p.border_subtle))
            .corner_radius(theme::ROUND_LG)
            .inner_margin(egui::Margin::symmetric(16, 11))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(theme::semibold("Profile").size(12.5).color(p.fg_muted));
                        theme::help_badge(ui, HELP_PROFILE);
                    });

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
                            .width(195.0)
                            .truncate()
                            .selected_text(&selected_label)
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
                            })
                            .response
                            .on_hover_text(&selected_label);

                        if next_scope != self.editing_profile {
                            self.select_profile_scope(next_scope);
                        }
                    } else {
                        egui::Frame::new()
                            .fill(p.bg_elevated)
                            .stroke(egui::Stroke::new(1.0, p.border_subtle))
                            .corner_radius(theme::ROUND_SM)
                            .inner_margin(egui::Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    theme::semibold("Global Defaults")
                                        .size(12.5)
                                        .color(p.fg_secondary),
                                );
                            });
                    }

                    if let Some(current_key) = self.editing_profile.clone() {
                        let confirming = self
                            .confirm_delete_profile
                            .as_deref()
                            .is_some_and(|k| k.eq_ignore_ascii_case(&current_key));
                        if confirming {
                            ui.label(theme::semibold("Delete?").size(12.5).color(p.error));
                            if ui
                                .add(egui::Button::new(
                                    theme::semibold("Confirm").size(12.5).color(p.error),
                                ))
                                .clicked()
                            {
                                self.delete_profile(&current_key);
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_delete_profile = None;
                            }
                        } else if ui.button("Remove").clicked() {
                            self.adding_profile = false;
                            self.confirm_delete_profile = Some(current_key);
                        }
                    } else if let Some(host) = &connected_host
                        && !host_has_profile
                        && ui
                            .button(format!("+ {host}"))
                            .on_hover_text(format!("Create dedicated audio profile for {host}"))
                            .clicked()
                    {
                        self.create_or_select_profile(host);
                    }

                    if !self.adding_profile
                        && self.confirm_delete_profile.is_none()
                        && ui
                            .button("+ New")
                            .on_hover_text(
                                "Create a per-app profile (e.g. FL64.exe, reaper.exe)",
                            )
                            .clicked()
                    {
                        self.adding_profile = true;
                    }
                });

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
                        let enter_pressed = text_resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
            });
    }

    fn render_telemetry_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        theme::section(ui, "Live Status", |ui| {
            if let Some(status) = self.status.clone() {
                let gap = 10.0;
                let tile_w = ((ui.available_width() - gap * 2.0) / 3.0).max(116.0);

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;

                    // KPI 1: Negotiated Mode
                    theme::kpi_tile(ui, tile_w, "MODE", |ui| {
                        let mode_str = match status.negotiated_mode {
                            AudioMode::Shared => "Shared",
                            AudioMode::Exclusive => "Exclusive",
                        };
                        if status.fallback_reason.is_some() {
                            ui.label(
                                theme::semibold(format!("{mode_str} (Fallback)"))
                                    .size(14.0)
                                    .color(p.warning),
                            );
                        } else {
                            ui.label(theme::semibold(mode_str).size(14.0).color(p.fg_primary));
                        }
                        ui.label(
                            egui::RichText::new(format!("{} Hz", status.sample_rate))
                                .monospace()
                                .size(11.0)
                                .color(p.fg_muted),
                        );
                    });

                    // KPI 2: Latency / Round-Trip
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
                    theme::kpi_tile(ui, tile_w, lat_title, |ui| {
                        ui.label(
                            egui::RichText::new(lat_val)
                                .monospace()
                                .size(14.0)
                                .color(p.fg_primary),
                        );
                        ui.label(
                            egui::RichText::new(lat_sub)
                                .monospace()
                                .size(11.0)
                                .color(p.fg_muted),
                        );
                    });

                    // KPI 3: Dropouts
                    theme::kpi_tile(ui, tile_w, "DROPOUTS", |ui| {
                        let xrun_color = if status.xruns == 0 {
                            p.success
                        } else {
                            p.error
                        };
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                egui::RichText::new(status.xruns.to_string())
                                    .monospace()
                                    .size(14.0)
                                    .color(xrun_color),
                            );
                            theme::help_badge(ui, HELP_DROPOUTS);
                            if status.xruns > 0
                                && ui
                                    .small_button("Reset")
                                    .on_hover_text("Reset dropout counter to 0")
                                    .clicked()
                            {
                                self.backend.send(PanelCommand::ResetXruns);
                            }
                        });
                        let sub = if status.xruns == 0 {
                            "Clean stream"
                        } else {
                            "Raise buffer size"
                        };
                        ui.label(egui::RichText::new(sub).size(11.0).color(p.fg_muted));
                    });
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
                                    "Waiting for a music app or DAW to select DryPath Audio.",
                                )
                                .size(13.0)
                                .color(p.fg_muted),
                            )
                            .wrap(),
                        );
                    });
            }

            ui.add_space(14.0);
            let connected = self.status.is_some();
            let out_active = connected || self.test_tone.is_running();
            draw_peak_meter(ui, "Out", &self.meter_out, out_active);
            if has_input {
                ui.add_space(6.0);
                draw_peak_meter(ui, "In", &self.meter_in, connected);
            }
            ui.add_space(4.0);
            draw_meter_scale(ui);
        });
    }

    fn render_configuration_section(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let scope_status = self.status_matches_editing_scope().cloned();

        theme::section(ui, "Setup", |ui| {
            let content_w = ui.available_width();
            const REFRESH_BTN_W: f32 = 82.0;
            let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(200.0);
            let output_combo_w = (ctrl_w - REFRESH_BTN_W - 10.0).max(150.0);

            egui::Grid::new("drypath_settings_grid")
                .num_columns(2)
                .min_col_width(LABEL_COL_W)
                .spacing([GRID_COL_GAP, GRID_ROW_GAP])
                .show(ui, |ui| {
                    // Row 1: Audio Mode (concise toggle + subtle 1-line explanation underneath)
                    theme::label_with_help(ui, "Audio Mode", HELP_AUDIO_MODE);
                    ui.allocate_ui(egui::vec2(ctrl_w, 0.0), |ui| {
                        ui.set_max_width(ctrl_w);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 5.0;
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
                            let mode_desc = match self.editor.mode {
                                AudioMode::Shared => {
                                    "Multi-app audio — other Windows apps keep playing."
                                }
                                AudioMode::Exclusive => {
                                    "Lowest latency — direct hardware access while active."
                                }
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(mode_desc).size(12.0).color(p.fg_muted),
                                )
                                .wrap(),
                            );
                        });
                    });
                    ui.end_row();

                    let row_h = ui.spacing().interact_size.y;

                    // Row 2: Output Device + Refresh
                    ui.label(egui::RichText::new("Output Device").color(p.fg_secondary));
                    ui.allocate_ui_with_layout(
                        egui::vec2(ctrl_w, row_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let out_label = self.selected_device_label(
                                EndpointDirection::Output,
                                self.editor.output_device_id.as_deref(),
                            );
                            let out_hover = self
                                .selected_output_endpoint()
                                .map(format_endpoint_tooltip)
                                .unwrap_or_else(|| out_label.clone());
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
                    ui.end_row();

                    // Row 3: Input Device
                    theme::label_with_help(ui, "Input Device", HELP_INPUT_DEVICE);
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
                    });
                    ui.end_row();

                    // Row 4: Buffer Size
                    theme::label_with_help(ui, "Buffer Size", HELP_BUFFER_SIZE);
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
                    ui.allocate_ui(egui::vec2(ctrl_w, 0.0), |ui| {
                        ui.set_max_width(ctrl_w);
                        ui.horizontal_wrapped(|ui| {
                            egui::ComboBox::from_id_salt("buffer_frames")
                                .width(180.0)
                                .selected_text(selected_buf_text)
                                .show_ui(ui, |ui| {
                                    for &frames in BUFFER_PRESETS {
                                        let ms = frames_to_ms(frames, display_rate);
                                        let label = if shared_min.is_some_and(|m| frames < m) {
                                            format!(
                                                "{frames} frames ({ms:.1} ms) · below Shared min"
                                            )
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
                            if let Some(status) = &scope_status {
                                let actual = status.actual_period_frames;
                                let ms = frames_to_ms(actual, status.sample_rate);
                                let note = if actual != self.editor.buffer_frames {
                                    format!("Using {actual} frames ({ms:.1} ms)")
                                } else {
                                    format!("Active: {actual} frames ({ms:.1} ms)")
                                };
                                ui.label(egui::RichText::new(note).size(12.0).color(p.fg_muted));
                            } else if self.editor.mode == AudioMode::Shared
                                && let Some(ep) = self.selected_output_endpoint()
                                && let (Some(min_p), Some(max_p)) =
                                    (ep.min_period_frames, ep.max_period_frames)
                            {
                                let note = if min_p == max_p {
                                    let min_ms = frames_to_ms(min_p, display_rate);
                                    format!("Shared min: {min_p} frames ({min_ms:.1} ms)")
                                } else {
                                    format!("Shared range: {min_p}–{max_p} frames")
                                };
                                ui.label(egui::RichText::new(note).size(12.0).color(p.fg_muted));
                            }
                        });
                    });
                    ui.end_row();
                });
        });

        // Standalone contextual banners below Setup (stays completely hidden when optimal).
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
                let content_w = ui.available_width();
                let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(200.0);

                egui::Grid::new("drypath_tuning_grid")
                    .num_columns(2)
                    .min_col_width(LABEL_COL_W)
                    .spacing([GRID_COL_GAP, GRID_ROW_GAP])
                    .show(ui, |ui| {
                        theme::label_with_help(ui, "Sample Rate", HELP_SAMPLE_RATE);
                        ui.allocate_ui(egui::vec2(ctrl_w, 0.0), |ui| {
                            ui.set_max_width(ctrl_w);
                            ui.horizontal_wrapped(|ui| {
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
                                if let Some(status) = &scope_status {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Active: {} Hz",
                                            status.sample_rate
                                        ))
                                        .size(12.0)
                                        .color(p.fg_muted),
                                    );
                                } else if self.editor.mode == AudioMode::Shared {
                                    ui.label(
                                        egui::RichText::new("Controlled by Windows in Shared Mode")
                                            .size(12.0)
                                            .color(p.fg_muted),
                                    );
                                }
                            });
                        });
                        ui.end_row();

                        theme::label_with_help(ui, "Sample Format", HELP_SAMPLE_FORMAT);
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
                        ui.end_row();
                    });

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

    fn render_diagnostics_tab(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let has_input = parse_input_source(self.editor.input_device_id.as_deref()).is_enabled()
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.input_latency_ms > 0.0);

        // Card 1: Latency Breakdown
        theme::section_with_help(
            ui,
            "Latency Breakdown",
            Some(HELP_LATENCY_BREAKDOWN),
            |ui| {
                if let Some(status) = self.status.clone() {
                    draw_latency_breakdown_bar(ui, &status, has_input);
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Open a music app using DryPath Audio to inspect how your total latency is split.",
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
        theme::section(ui, "Clock & Buffer Health", |ui| {
            let content_w = ui.available_width();
            let ctrl_w = (content_w - LABEL_COL_W - GRID_COL_GAP).max(200.0);

            if let Some(status) = self.status.clone() {
                egui::Grid::new("drypath_health_grid")
                    .num_columns(2)
                    .min_col_width(LABEL_COL_W)
                    .spacing([GRID_COL_GAP, GRID_ROW_GAP])
                    .show(ui, |ui| {
                        theme::label_with_help(ui, "Dropouts", HELP_DROPOUTS);
                        ui.horizontal_wrapped(|ui| {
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
                                .add_enabled(status.xruns > 0, egui::Button::new("Reset").small())
                                .on_hover_text("Reset dropout counter to 0")
                                .clicked()
                            {
                                self.backend.send(PanelCommand::ResetXruns);
                            }
                        });
                        ui.end_row();

                        if has_input {
                            theme::label_with_help(ui, "Clock Drift", HELP_CLOCK_DRIFT);
                            if !status.streaming {
                                ui.label(
                                    egui::RichText::new("Idle (play or record to measure)")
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
                                    egui::RichText::new(format!("{ppm:+.1} ppm ({ppm_health})"))
                                        .monospace()
                                        .size(13.0)
                                        .color(ppm_color),
                                );
                            }
                            ui.end_row();

                            theme::label_with_help(ui, "Input Buffer", HELP_INPUT_BUFFER);
                            ui.allocate_ui(egui::vec2(ctrl_w, 20.0), |ui| {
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
                            "Live dropout count, clock drift, and input buffer health appear while an audio app is connected.",
                        )
                        .size(12.5)
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
            }
        });

        ui.add_space(SECTION_GAP);

        // Card 3: Built-in Test Tone
        theme::section(ui, "Test Tone", |ui| {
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

            ui.add_space(12.0);
            let out_active = self.status.is_some() || tone_running;
            draw_peak_meter(ui, "Out", &self.meter_out, out_active);
            ui.add_space(4.0);
            draw_meter_scale(ui);

            ui.add_space(8.0);
            if host_streaming {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Disabled while an audio app is actively playing or recording.",
                        )
                        .size(12.5)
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
                    egui::Label::new(
                        egui::RichText::new(info.summary_line())
                            .size(12.5)
                            .color(color),
                    )
                    .wrap(),
                );
            } else if let Some(err) = &self.test_tone_error {
                ui.add(egui::Label::new(egui::RichText::new(err).size(12.5).color(p.error)).wrap());
            } else {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Plays a gentle 440 Hz tone (-18 dBFS) directly to your selected Output Device and Audio Mode.",
                        )
                        .size(12.5)
                        .color(p.fg_muted),
                    )
                    .wrap(),
                );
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
            ui.horizontal_wrapped(|ui| {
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
                        egui::RichText::new(cfg_path.display().to_string())
                            .monospace()
                            .size(11.5)
                            .color(p.fg_muted),
                    )
                    .wrap(),
                );
            });

            ui.add_space(10.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "DryPath Audio v{} · GPL-3.0-or-later",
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
                            .inner_margin(egui::Margin::symmetric(20, 16))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                match self.active_tab {
                                    PanelTab::Audio => {
                                        self.render_profile_strip(ui, p);
                                        ui.add_space(SECTION_GAP);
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
                    || t.contains("Saved to ");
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
            status_message: "Saved to C:\\Users\\example\\AppData\\Roaming\\drypath-audio\\config.toml (takes effect on next DAW launch).".to_string(),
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
