#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod meters;

use std::time::Duration;

use eframe::egui;
use ferric_common::config::{config_path, load_config};
use ferric_common::constants::SUPPORTED_SAMPLE_RATES;
use ferric_common::{
    AudioMode, DRIVER_NAME, DriverConfig, DriverStatus, EndpointDirection, EndpointInfo,
    PANEL_WINDOW_TITLE, SampleType, TelemetrySample,
};

use crate::backend::{PanelBackend, PanelCommand, PanelEvent};
use crate::meters::{MeterState, draw_peak_meter};

const BUFFER_PRESETS: &[u32] = &[32, 48, 64, 96, 128, 192, 256, 384, 512, 1024];

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([580.0, 650.0])
            .with_min_inner_size([520.0, 560.0])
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
    config: DriverConfig,
    status: Option<DriverStatus>,
    devices: Vec<EndpointInfo>,
    telemetry: TelemetrySample,
    meter_in: MeterState,
    meter_out: MeterState,
    status_message: String,
    status_is_error: bool,
    dirty: bool,
}

impl FerricPanelApp {
    fn new(ctx: egui::Context) -> Self {
        Self {
            backend: PanelBackend::spawn(ctx),
            config: load_config(),
            status: None,
            devices: Vec::new(),
            telemetry: TelemetrySample {
                peak_in: 0.0,
                peak_out: 0.0,
                ring_fill_ratio: 0.0,
            },
            meter_in: MeterState::default(),
            meter_out: MeterState::default(),
            status_message: format!("Config: {}", config_path().display()),
            status_is_error: false,
            dirty: false,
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
                    self.status = Some(status);
                    if !self.dirty {
                        self.config = config;
                    }
                    self.devices = devices;
                    self.status_message = format!("Connected to {host} via Named Pipe IPC.");
                    self.status_is_error = false;
                }
                PanelEvent::Disconnected => {
                    self.status = None;
                    self.telemetry = TelemetrySample {
                        peak_in: 0.0,
                        peak_out: 0.0,
                        ring_fill_ratio: 0.0,
                    };
                    self.status_message =
                        format!("Driver offline — editing {}", config_path().display());
                    self.status_is_error = false;
                }
                PanelEvent::StatusUpdated(status) => {
                    self.status = Some(status);
                }
                PanelEvent::DevicesUpdated(devices) => {
                    self.devices = devices;
                }
                PanelEvent::TelemetryUpdated(sample) => {
                    self.telemetry = sample;
                }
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
        match self.config.output_device_id.as_deref() {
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
}

fn format_endpoint_label(ep: &EndpointInfo) -> String {
    let default_tag = if ep.is_default { " [Default]" } else { "" };
    match (ep.min_period_frames, ep.max_period_frames) {
        (Some(min_p), Some(max_p)) => {
            format!("{} ({} ch, {}-{}f){}", ep.name, ep.channels, min_p, max_p, default_tag)
        }
        _ => format!("{} ({} ch){}", ep.name, ep.channels, default_tag),
    }
}

impl eframe::App for FerricPanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.meter_in.update(self.telemetry.peak_in);
        self.meter_out.update(self.telemetry.peak_out);

        // Keep smooth meter decay animating at ~30 fps only while bars are non-silent.
        if self.meter_in.is_animating() || self.meter_out.is_animating() {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }

        egui::CentralPanel::default().show(ui, |ui| {
            // --- Header & Live Connection Badge ---
            ui.horizontal(|ui| {
                ui.heading(DRIVER_NAME);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(status) = &self.status {
                        let host = status.active_host.as_deref().unwrap_or("ASIO Host");
                        let (badge_text, color) = if status.exclusive_released_for_idle {
                            (
                                format!("Standby (Released) • {host}"),
                                egui::Color32::from_rgb(230, 170, 50),
                            )
                        } else if status.streaming {
                            (
                                format!("Streaming • {host}"),
                                egui::Color32::from_rgb(70, 200, 110),
                            )
                        } else {
                            (
                                format!("Connected • {host}"),
                                egui::Color32::from_rgb(90, 175, 240),
                            )
                        };
                        ui.colored_label(color, egui::RichText::new(badge_text).strong());
                    } else {
                        ui.colored_label(
                            egui::Color32::from_rgb(160, 160, 170),
                            "Offline (No active ASIO host)",
                        );
                    }
                });
            });
            ui.label("Direct WASAPI low-latency audio driver (IAudioClient3 & Exclusive Mode)");
            ui.add_space(6.0);

            // --- Live Telemetry & Latency Card ---
            egui::Frame::group(ui.style())
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(status) = &self.status {
                            let rt_ms = status.input_latency_ms + status.output_latency_ms;
                            let mode_str = match status.negotiated_mode {
                                AudioMode::Shared => "Shared",
                                AudioMode::Exclusive => "Exclusive",
                            };
                            ui.label(egui::RichText::new("Mode:").weak());
                            ui.strong(mode_str);
                            ui.separator();

                            ui.label(egui::RichText::new("In:").weak());
                            ui.strong(format!("{:.2} ms", status.input_latency_ms));
                            ui.separator();

                            ui.label(egui::RichText::new("Out:").weak());
                            ui.strong(format!("{:.2} ms", status.output_latency_ms));
                            ui.separator();

                            ui.label(egui::RichText::new("Round-Trip:").weak());
                            ui.strong(format!("{rt_ms:.2} ms"));
                            ui.separator();

                            ui.label(egui::RichText::new("Xruns:").weak());
                            let xrun_color = if status.xruns == 0 {
                                egui::Color32::from_rgb(70, 200, 110)
                            } else {
                                egui::Color32::from_rgb(235, 95, 95)
                            };
                            ui.colored_label(
                                xrun_color,
                                egui::RichText::new(status.xruns.to_string()).strong(),
                            );
                        } else {
                            ui.weak("Live telemetry activates automatically when a DAW/host loads Ferric Audio.");
                        }
                    });

                    ui.add_space(8.0);
                    let connected = self.status.is_some();
                    let has_input = self.config.input_device_id.is_some();
                    draw_peak_meter(ui, "Out", &self.meter_out, connected);
                    ui.add_space(4.0);
                    draw_peak_meter(ui, "In", &self.meter_in, connected && has_input);
                });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // --- Audio Settings Grid ---
            egui::Grid::new("ferric_settings_grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .show(ui, |ui| {
                    ui.label("WASAPI Mode:");
                    ui.horizontal(|ui| {
                        if ui
                            .radio_value(
                                &mut self.config.mode,
                                AudioMode::Shared,
                                "Shared (IAudioClient3)",
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                        if ui
                            .radio_value(
                                &mut self.config.mode,
                                AudioMode::Exclusive,
                                "Exclusive (Bit-Perfect)",
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                    ui.end_row();

                    // Output Device
                    ui.label("Output Device:");
                    ui.horizontal(|ui| {
                        let out_label = self.selected_device_label(
                            EndpointDirection::Output,
                            self.config.output_device_id.as_deref(),
                        );
                        egui::ComboBox::from_id_salt("output_device")
                            .width(300.0)
                            .selected_text(out_label)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_value(
                                        &mut self.config.output_device_id,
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
                                            &mut self.config.output_device_id,
                                            Some(ep.id.clone()),
                                            format_endpoint_label(ep),
                                        )
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            });
                        if ui.button("Refresh").clicked() {
                            self.backend.send(PanelCommand::RefreshDevices);
                        }
                    });
                    ui.end_row();

                    // Input Device
                    ui.label("Input Device:");
                    let in_label = self.selected_device_label(
                        EndpointDirection::Input,
                        self.config.input_device_id.as_deref(),
                    );
                    egui::ComboBox::from_id_salt("input_device")
                        .width(300.0)
                        .selected_text(in_label)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(
                                    &mut self.config.input_device_id,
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
                                        &mut self.config.input_device_id,
                                        Some(ep.id.clone()),
                                        format_endpoint_label(ep),
                                    )
                                    .changed()
                                {
                                    self.dirty = true;
                                }
                            }
                        });
                    ui.end_row();

                    // Sample Rate
                    ui.label("Sample Rate:");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("sample_rate")
                            .selected_text(format!("{} Hz", self.config.sample_rate))
                            .show_ui(ui, |ui| {
                                for &rate in SUPPORTED_SAMPLE_RATES {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.sample_rate,
                                            rate,
                                            format!("{rate} Hz"),
                                        )
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            });
                        if let Some(status) = &self.status {
                            ui.weak(format!("Active: {} Hz", status.sample_rate));
                        } else if self.config.mode == AudioMode::Shared {
                            ui.weak("(Shared mode uses Windows mix rate)");
                        }
                    });
                    ui.end_row();

                    // Buffer Size
                    ui.label("Buffer Size:");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("buffer_frames")
                            .selected_text(format!("{} frames", self.config.buffer_frames))
                            .show_ui(ui, |ui| {
                                for &frames in BUFFER_PRESETS {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.buffer_frames,
                                            frames,
                                            format!("{frames} frames"),
                                        )
                                        .changed()
                                    {
                                        self.dirty = true;
                                    }
                                }
                            });
                        if let Some(status) = &self.status {
                            let actual = status.actual_period_frames;
                            let ms = (actual as f32) * 1000.0 / (status.sample_rate.max(1) as f32);
                            let note = if actual != self.config.buffer_frames {
                                format!("Negotiated: {actual} frames ({ms:.2} ms)")
                            } else {
                                format!("Actual: {actual} frames ({ms:.2} ms)")
                            };
                            ui.weak(note);
                        } else if let Some(ep) = self.selected_output_endpoint()
                            && let (Some(min_p), Some(max_p)) =
                                (ep.min_period_frames, ep.max_period_frames)
                        {
                            ui.weak(format!("Shared range: {min_p}–{max_p} frames"));
                        }
                    });
                    ui.end_row();

                    // Sample Format
                    ui.label("Sample Format:");
                    egui::ComboBox::from_id_salt("sample_type")
                        .selected_text(format!("{:?}", self.config.sample_type))
                        .show_ui(ui, |ui| {
                            for st in [SampleType::Float32, SampleType::Int24, SampleType::Int16] {
                                if ui
                                    .selectable_value(
                                        &mut self.config.sample_type,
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

                    // Drift Compensation
                    ui.label("Drift Compensation:");
                    if ui
                        .checkbox(
                            &mut self.config.drift_compensation,
                            "Compensate clock drift between separate I/O devices",
                        )
                        .changed()
                    {
                        self.dirty = true;
                    }
                    ui.end_row();

                    // Auto-Release Exclusive
                    ui.label("Exclusive Auto-Release:");
                    if ui
                        .checkbox(
                            &mut self.config.auto_release_exclusive,
                            "Release Exclusive lock when host stops/idles",
                        )
                        .changed()
                    {
                        self.dirty = true;
                    }
                    ui.end_row();

                    if self.config.auto_release_exclusive {
                        ui.label("Auto-Release Idle (ms):");
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::DragValue::new(&mut self.config.auto_release_idle_ms)
                                        .range(0..=60_000)
                                        .speed(250),
                                )
                                .changed()
                            {
                                self.dirty = true;
                            }
                            ui.weak("(0 = release on stop only)");
                        });
                        ui.end_row();
                    }
                });

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(6.0);

            // --- Action Buttons ---
            ui.horizontal(|ui| {
                let apply_label = if self.status.is_some() {
                    "Apply & Save"
                } else {
                    "Save Configuration"
                };
                if ui
                    .add_enabled(self.dirty, egui::Button::new(apply_label))
                    .clicked()
                {
                    self.backend
                        .send(PanelCommand::ApplyConfig(self.config.clone()));
                }
                if ui.button("Reset Defaults").clicked() {
                    self.config = DriverConfig::default();
                    self.dirty = true;
                    self.status_message = "Defaults restored (unsaved)".to_string();
                    self.status_is_error = false;
                }
            });

            ui.add_space(6.0);
            if self.status_is_error {
                ui.colored_label(
                    egui::Color32::from_rgb(235, 95, 95),
                    egui::RichText::new(&self.status_message).small(),
                );
            } else {
                ui.small(&self.status_message);
            }
        });
    }
}
