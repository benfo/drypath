//! Background IPC worker for `ferric-panel.exe`.
//!
//! Keeps all Named Pipe I/O and WASAPI endpoint enumeration off the `egui` render thread,
//! automatically reconnects when an ASIO host loads `ferric_audio.dll`, and streams live
//! 30 Hz peak telemetry while connected.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui;
use ferric_common::config::{config_path, load_config, save_config};
use ferric_common::{
    DriverConfig, DriverStatus, EndpointInfo, IpcClient, IpcResponse, TelemetrySample,
    enumerate_endpoints,
};

const RECONNECT_INTERVAL: Duration = Duration::from_millis(1_000);
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(400);
const COMMAND_POLL_SLICE: Duration = Duration::from_millis(100);

pub enum PanelCommand {
    RefreshDevices,
    ApplyConfig(DriverConfig),
    ResetXruns,
    Shutdown,
}

pub enum PanelEvent {
    Connected {
        status: DriverStatus,
        config: DriverConfig,
        devices: Vec<EndpointInfo>,
    },
    Disconnected,
    StatusUpdated(DriverStatus),
    DevicesUpdated(Vec<EndpointInfo>),
    TelemetryUpdated(TelemetrySample),
    ApplyResult(Result<String, String>),
}

pub struct PanelBackend {
    cmd_tx: Sender<PanelCommand>,
    event_rx: Receiver<PanelEvent>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PanelBackend {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("ferric-panel-ipc".to_string())
            .spawn(move || worker_main(cmd_rx, event_tx, worker_stop, ctx))
            .ok();

        Self {
            cmd_tx,
            event_rx,
            stop_flag,
            worker,
        }
    }

    pub fn send(&self, cmd: PanelCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<PanelEvent> {
        self.event_rx.try_recv().ok()
    }

    #[cfg(test)]
    pub fn dummy() -> (Self, Receiver<PanelCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_event_tx, event_rx) = mpsc::channel();
        (
            Self {
                cmd_tx,
                event_rx,
                stop_flag: Arc::new(AtomicBool::new(true)),
                worker: None,
            },
            cmd_rx,
        )
    }
}

impl Drop for PanelBackend {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(PanelCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn emit(tx: &Sender<PanelEvent>, ctx: &egui::Context, event: PanelEvent) {
    let _ = tx.send(event);
    ctx.request_repaint();
}

fn spawn_telemetry_thread(
    event_tx: Sender<PanelEvent>,
    session_stop: Arc<AtomicBool>,
    global_stop: Arc<AtomicBool>,
    ctx: egui::Context,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("ferric-panel-telemetry".to_string())
        .spawn(move || {
            let Ok(mut client) = IpcClient::connect(300) else {
                return;
            };
            if client.subscribe_telemetry(true).is_err() {
                return;
            }
            while !session_stop.load(Ordering::Acquire) && !global_stop.load(Ordering::Acquire) {
                match client.read_response() {
                    Ok(IpcResponse::Telemetry(sample)) => {
                        emit(&event_tx, &ctx, PanelEvent::TelemetryUpdated(sample));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        })
        .ok()
}

fn worker_main(
    cmd_rx: Receiver<PanelCommand>,
    event_tx: Sender<PanelEvent>,
    stop_flag: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    // Load local WASAPI devices immediately so the UI populates even if no DAW is open yet.
    if let Ok(devices) = enumerate_endpoints() {
        emit(&event_tx, &ctx, PanelEvent::DevicesUpdated(devices));
    }

    let mut client: Option<IpcClient> = None;
    let mut telemetry_stop: Option<Arc<AtomicBool>> = None;
    let mut telemetry_thread: Option<JoinHandle<()>> = None;
    let mut last_connect_attempt = Instant::now() - RECONNECT_INTERVAL;
    let mut last_status_poll = Instant::now();

    while !stop_flag.load(Ordering::Acquire) {
        // 1. Try to establish IPC connection when offline.
        if client.is_none() && last_connect_attempt.elapsed() >= RECONNECT_INTERVAL {
            last_connect_attempt = Instant::now();
            if let Ok(mut c) = IpcClient::connect(100) {
                let init_ok = (|| -> Option<(DriverStatus, DriverConfig, Vec<EndpointInfo>)> {
                    let status = c.get_status().ok()?;
                    let mut config = c.get_config().ok()?;
                    // If an older ferric_audio.dll is loaded in the host, it won't know about
                    // `host_profiles`; preserve any saved profiles from config.toml on disk.
                    if config.host_profiles.is_empty() {
                        let disk_cfg = load_config();
                        if !disk_cfg.host_profiles.is_empty() {
                            config.host_profiles = disk_cfg.host_profiles;
                        }
                    }
                    let devices = c
                        .list_devices()
                        .ok()
                        .or_else(|| enumerate_endpoints().ok())
                        .unwrap_or_default();
                    Some((status, config, devices))
                })();

                if let Some((status, config, devices)) = init_ok {
                    let sess_stop = Arc::new(AtomicBool::new(false));
                    telemetry_thread = spawn_telemetry_thread(
                        event_tx.clone(),
                        Arc::clone(&sess_stop),
                        Arc::clone(&stop_flag),
                        ctx.clone(),
                    );
                    telemetry_stop = Some(sess_stop);
                    client = Some(c);
                    last_status_poll = Instant::now();

                    emit(
                        &event_tx,
                        &ctx,
                        PanelEvent::Connected {
                            status,
                            config,
                            devices,
                        },
                    );
                }
            }
        }

        // 2. Process UI commands with a short timeout so polling/reconnecting stays responsive.
        let mut disconnect_now = false;
        match cmd_rx.recv_timeout(COMMAND_POLL_SLICE) {
            Ok(PanelCommand::Shutdown) => break,
            Ok(PanelCommand::RefreshDevices) => {
                if let Some(c) = client.as_mut() {
                    match c.list_devices() {
                        Ok(devices) => emit(&event_tx, &ctx, PanelEvent::DevicesUpdated(devices)),
                        Err(_) => disconnect_now = true,
                    }
                } else if let Ok(devices) = enumerate_endpoints() {
                    emit(&event_tx, &ctx, PanelEvent::DevicesUpdated(devices));
                }
            }
            Ok(PanelCommand::ApplyConfig(cfg)) => {
                if let Some(c) = client.as_mut() {
                    match c.apply_config(cfg.clone()) {
                        Ok(()) => {
                            let driver_preserved = c
                                .get_config()
                                .map(|remote| {
                                    remote.host_profiles == cfg.host_profiles
                                        && remote.exclusive_fallback_to_shared
                                            == cfg.exclusive_fallback_to_shared
                                })
                                .unwrap_or(true);
                            let result = if driver_preserved {
                                Ok("Applied to active driver and saved configuration.".to_string())
                            } else {
                                // An older ferric_audio.dll in the host dropped newer fields when
                                // saving; rewrite config.toml from the panel so profiles aren't lost.
                                match save_config(&cfg) {
                                    Ok(()) => Err(
                                        "Saved profiles to config.toml, but the running driver DLL is an older build — rebuild release & restart the host app.".to_string()
                                    ),
                                    Err(err) => Err(format!(
                                        "Running driver DLL is outdated and fallback save failed: {err}"
                                    )),
                                }
                            };
                            emit(&event_tx, &ctx, PanelEvent::ApplyResult(result));
                            if let Ok(status) = c.get_status() {
                                emit(&event_tx, &ctx, PanelEvent::StatusUpdated(status));
                            }
                        }
                        Err(err) => {
                            emit(
                                &event_tx,
                                &ctx,
                                PanelEvent::ApplyResult(Err(format!(
                                    "Driver rejected configuration: {err}"
                                ))),
                            );
                            // Check if the pipe broke vs logical error.
                            if c.get_status().is_err() {
                                disconnect_now = true;
                            }
                        }
                    }
                } else {
                    match save_config(&cfg) {
                        Ok(()) => emit(
                            &event_tx,
                            &ctx,
                            PanelEvent::ApplyResult(Ok(format!(
                                "Saved to {} (takes effect on next DAW launch).",
                                config_path().display()
                            ))),
                        ),
                        Err(err) => emit(
                            &event_tx,
                            &ctx,
                            PanelEvent::ApplyResult(Err(format!("Failed to save config: {err}"))),
                        ),
                    }
                }
            }
            Ok(PanelCommand::ResetXruns) => {
                if let Some(c) = client.as_mut() {
                    match c.reset_xruns() {
                        Ok(()) => {
                            if let Ok(status) = c.get_status() {
                                emit(&event_tx, &ctx, PanelEvent::StatusUpdated(status));
                            }
                        }
                        Err(err) => {
                            if c.get_status().is_err() {
                                disconnect_now = true;
                            } else {
                                emit(
                                    &event_tx,
                                    &ctx,
                                    PanelEvent::ApplyResult(Err(format!(
                                        "Could not reset xruns (driver DLL may need rebuild): {err}"
                                    ))),
                                );
                            }
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // 3. Periodically poll `GetStatus` while connected.
        if !disconnect_now
            && let Some(c) = client.as_mut()
            && last_status_poll.elapsed() >= STATUS_POLL_INTERVAL
        {
            last_status_poll = Instant::now();
            match c.get_status() {
                Ok(status) => emit(&event_tx, &ctx, PanelEvent::StatusUpdated(status)),
                Err(_) => disconnect_now = true,
            }
        }

        if disconnect_now {
            client = None;
            if let Some(flag) = telemetry_stop.take() {
                flag.store(true, Ordering::Release);
            }
            // Detach or let telemetry thread exit quickly on broken pipe; zero out meters.
            let _ = telemetry_thread.take();
            emit(
                &event_tx,
                &ctx,
                PanelEvent::TelemetryUpdated(TelemetrySample::default()),
            );
            emit(&event_tx, &ctx, PanelEvent::Disconnected);
            last_connect_attempt = Instant::now();
        }
    }

    if let Some(flag) = telemetry_stop.take() {
        flag.store(true, Ordering::Release);
    }
    drop(client);
    // Note: telemetry thread may be blocked on read_response() if driver is still running;
    // don't block app exit waiting for a remote server push.
    let _ = telemetry_thread.take();
}
