pub mod config;
pub mod constants;
#[cfg(windows)]
pub mod endpoints;
pub mod ipc;
#[cfg(windows)]
pub mod pipe_client;
#[cfg(windows)]
pub mod win_com;

pub use config::{AudioMode, DriverConfig, HostProfileOverride, SampleType};
pub use constants::{
    CONFIG_DIR_NAME, CONFIG_FILE_NAME, DRIVER_CLSID_PARTS, DRIVER_CLSID_STR, DRIVER_NAME,
    DRIVER_VERSION, PANEL_EXE_NAME, PANEL_WINDOW_TITLE, PIPE_NAME,
};
#[cfg(windows)]
pub use endpoints::enumerate_endpoints;
pub use ipc::{
    DriverStatus, EndpointDirection, EndpointInfo, ExclusiveFallbackReason, IpcRequest,
    IpcResponse, TelemetrySample,
};
#[cfg(windows)]
pub use pipe_client::IpcClient;
