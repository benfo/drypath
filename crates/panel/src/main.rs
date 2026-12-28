#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use ferric_common::config::{config_path, load_config, save_config};
use ferric_common::constants::SUPPORTED_SAMPLE_RATES;
use ferric_common::{AudioMode, DRIVER_NAME, DriverConfig, SampleType};

const BUFFER_PRESETS: &[u32] = &[32, 48, 64, 96, 128, 192, 256, 384, 512, 1024];

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 420.0])
            .with_min_inner_size([420.0, 360.0])
            .with_title(format!("{DRIVER_NAME} Control Panel")),
        ..Default::default()
    };

    eframe::run_native(
        &format!("{DRIVER_NAME} Control Panel"),
        options,
        Box::new(|_cc| Ok(Box::new(FerricPanelApp::new()))),
    )
}

struct FerricPanelApp {
    config: DriverConfig,
    status_message: String,
    dirty: bool,
}

impl FerricPanelApp {
    fn new() -> Self {
        Self {
            config: load_config(),
            status_message: format!("Config: {}", config_path().display()),
            dirty: false,
        }
    }
}

impl eframe::App for FerricPanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(format!("{DRIVER_NAME} — Settings"));
            ui.label("Direct WASAPI low-latency audio driver (Milestone 1 Preview)");
            ui.separator();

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
                                "Exclusive",
                            )
                            .changed()
                        {
                            self.dirty = true;
                        }
                    });
                    ui.end_row();

                    ui.label("Sample Rate:");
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
                    ui.end_row();

                    ui.label("Buffer Size:");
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
                    ui.end_row();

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
                        ui.label("Auto-Release Idle (ms, 0 = on stop only):");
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
                        ui.end_row();
                    }
                });

            ui.add_space(14.0);
            ui.separator();

            ui.horizontal(|ui| {
                let save_btn = ui.add_enabled(self.dirty, egui::Button::new("Save Configuration"));
                if save_btn.clicked() {
                    match save_config(&self.config) {
                        Ok(()) => {
                            self.dirty = false;
                            self.status_message = format!("Saved to {}", config_path().display());
                        }
                        Err(err) => {
                            self.status_message = format!("Failed to save config: {err}");
                        }
                    }
                }
                if ui.button("Reset Defaults").clicked() {
                    self.config = DriverConfig::default();
                    self.dirty = true;
                    self.status_message = "Defaults restored (unsaved)".to_string();
                }
            });

            ui.add_space(8.0);
            ui.small(&self.status_message);
        });
    }
}
