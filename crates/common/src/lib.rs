pub mod config;
pub mod constants;
#[cfg(windows)]
pub mod endpoints;
pub mod ipc;
#[cfg(windows)]
pub mod pipe_client;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod win_com;

pub use config::{
    AudioMode, DriverConfig, HostProfileOverride, InputSource, LOOPBACK_DEFAULT_ID,
    LOOPBACK_PREFIX, SampleType, format_loopback_input_id, parse_input_source,
};
pub use constants::{
    CONFIG_DIR_NAME, CONFIG_FILE_NAME, DRIVER_CLSID_PARTS, DRIVER_CLSID_STR, DRIVER_NAME,
    DRIVER_VERSION, PANEL_EXE_NAME, PANEL_WINDOW_TITLE, PIPE_NAME, TEST_TONE_RELEASED_EVENT_NAME,
    TEST_TONE_STOP_EVENT_NAME,
};
#[cfg(windows)]
pub use endpoints::enumerate_endpoints;
pub use ipc::{
    DriverStatus, EndpointDirection, EndpointInfo, ExclusiveFallbackReason, IpcRequest,
    IpcResponse, TelemetrySample,
};
#[cfg(windows)]
pub use pipe_client::IpcClient;
