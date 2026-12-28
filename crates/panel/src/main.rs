#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod meters;
mod theme;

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
            .with_inner_size([580.0, 620.0])
            .with_min_inner_size([480.0, 380.0])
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
        theme::install(&ctx);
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

        let p = theme::palette(ui);

        // --- Pinned Footer (always visible) ---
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
                    .truncate(),
                );
            });

        let frame = egui::Frame::new()
            .fill(p.bg_canvas)
            .inner_margin(egui::Margin::same(14));

        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // --- Header ---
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

                    ui.add_space(10.0);

                    // --- Telemetry & Meters ---
                    theme::section(ui, "Telemetry", |ui| {
                        ui.horizontal(|ui| {
                            if let Some(status) = &self.status {
                                let rt_ms = status.input_latency_ms + status.output_latency_ms;
                                let mode_str = match status.negotiated_mode {
                                    AudioMode::Shared => "Shared",
                                    AudioMode::Exclusive => "Exclusive",
                                };
                                ui.weak("Mode:");
                                ui.strong(mode_str);
                                ui.separator();

                                ui.weak("In:");
                                ui.strong(format!("{:.2} ms", status.input_latency_ms));
                                ui.separator();

                                ui.weak("Out:");
                                ui.strong(format!("{:.2} ms", status.output_latency_ms));
                                ui.separator();

                                ui.weak("Round-Trip:");
                                ui.strong(format!("{rt_ms:.2} ms"));
                                ui.separator();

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
                                ui.weak(
                                    "Activates automatically when a DAW/host loads Ferric Audio.",
                                );
                            }
                        });

                        ui.add_space(8.0);
                        let connected = self.status.is_some();
                        let has_input = self.config.input_device_id.is_some();
                        draw_peak_meter(ui, "Out", &self.meter_out, connected);
                        ui.add_space(4.0);
                        draw_peak_meter(ui, "In", &self.meter_in, connected && has_input);
                    });

                    ui.add_space(10.0);

                    // --- Audio Settings ---
                    theme::section(ui, "Configuration", |ui| {
                        egui::Grid::new("ferric_settings_grid")
                            .num_columns(2)
                            .spacing([14.0, 8.0])
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("WASAPI Mode").color(p.fg_secondary));
                                if theme::segmented(
                                    ui,
                                    &mut self.config.mode,
                                    &[
                                        (AudioMode::Shared, "Shared (IAudioClient3)"),
                                        (AudioMode::Exclusive, "Exclusive (Bit-Perfect)"),
                                    ],
                                ) {
                                    self.dirty = true;
                                }
                                ui.end_row();

                                ui.label(
                                    egui::RichText::new("Output Device").color(p.fg_secondary),
                                );
                                ui.horizontal(|ui| {
                                    let out_label = self.selected_device_label(
                                        EndpointDirection::Output,
                                        self.config.output_device_id.as_deref(),
                                    );
                                    egui::ComboBox::from_id_salt("output_device")
                                        .width(290.0)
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
                                            for ep in self.devices.iter().filter(|d| {
                                                d.direction == EndpointDirection::Output
                                            }) {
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

                                ui.label(egui::RichText::new("Input Device").color(p.fg_secondary));
                                let in_label = self.selected_device_label(
                                    EndpointDirection::Input,
                                    self.config.input_device_id.as_deref(),
                                );
                                egui::ComboBox::from_id_salt("input_device")
                                    .width(290.0)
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

                                ui.label(egui::RichText::new("Sample Rate").color(p.fg_secondary));
                                ui.horizontal(|ui| {
                                    egui::ComboBox::from_id_salt("sample_rate")
                                        .width(130.0)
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
                                        ui.weak("Uses Windows mix rate");
                                    }
                                });
                                ui.end_row();

                                ui.label(egui::RichText::new("Buffer Size").color(p.fg_secondary));
                                ui.horizontal(|ui| {
                                    egui::ComboBox::from_id_salt("buffer_frames")
                                        .width(130.0)
                                        .selected_text(format!(
                                            "{} frames",
                                            self.config.buffer_frames
                                        ))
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
                                        let ms = (actual as f32) * 1000.0
                                            / (status.sample_rate.max(1) as f32);
                                        let note = if actual != self.config.buffer_frames {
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
                                ui.end_row();

                                ui.label(
                                    egui::RichText::new("Sample Format").color(p.fg_secondary),
                                );
                                egui::ComboBox::from_id_salt("sample_type")
                                    .width(130.0)
                                    .selected_text(format!("{:?}", self.config.sample_type))
                                    .show_ui(ui, |ui| {
                                        for st in [
                                            SampleType::Float32,
                                            SampleType::Int24,
                                            SampleType::Int16,
                                        ] {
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

                                ui.label(
                                    egui::RichText::new("Drift Compensation").color(p.fg_secondary),
                                );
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

                                ui.label(
                                    egui::RichText::new("Exclusive Auto-Release")
                                        .color(p.fg_secondary),
                                );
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
                                    ui.label(
                                        egui::RichText::new("Idle Release (ms)")
                                            .color(p.fg_secondary),
                                    );
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(
                                                egui::DragValue::new(
                                                    &mut self.config.auto_release_idle_ms,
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
                                    ui.end_row();
                                }
                            });
                    });
                });
        });
    }
}
