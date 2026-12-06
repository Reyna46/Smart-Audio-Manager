pub mod backend;
pub mod icons;
pub mod policy_compat;

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceFlow {
    Render,
    Capture,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub flow: DeviceFlow,
    pub is_default: bool,
    pub is_default_comm: bool,
    pub volume: f32,
    pub muted: bool,
    pub balance: f32,
    pub balance_supported: bool,
    pub peak: f32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AudioSessionGroup {
    pub key: String,
    pub display_name: String,
    pub process_name: String,
    pub exe_path: Option<String>,
    pub process_ids: Vec<u32>,
    pub session_ids: Vec<String>,
    pub device_id: String,
    pub volume: f32,
    pub muted: bool,
    pub balance: f32,
    pub balance_supported: bool,
    pub peak: f32,
    pub is_system_sounds: bool,
    pub is_active: bool,
    pub icon_rgba: Option<icons::IconRgba>,
}

#[derive(Debug, Clone, Default)]
pub struct AudioCapabilities {
    pub default_switching_supported: bool,
    pub default_switching_note: String,
    pub per_app_routing_supported: bool,
    pub per_app_routing_note: String,
    pub audio_service_connected: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AudioSnapshot {
    pub output_devices: Vec<AudioDeviceInfo>,
    pub input_devices: Vec<AudioDeviceInfo>,
    pub default_output_id: Option<String>,
    pub default_input_id: Option<String>,
    pub master_volume: f32,
    pub master_muted: bool,
    pub master_balance: f32,
    pub master_balance_supported: bool,
    pub master_peak: f32,
    pub mic_volume: f32,
    pub mic_muted: bool,
    pub mic_peak: f32,
    pub sessions: Vec<AudioSessionGroup>,
    pub communication_active: bool,
    pub capabilities: AudioCapabilities,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum AudioEvent {
    SnapshotUpdated,
    DeviceConnected {
        device_id: String,
        name: String,
        flow: DeviceFlow,
    },
    DeviceDisconnected {
        device_id: String,
    },
    DefaultDeviceChanged {
        device_id: String,
        flow: DeviceFlow,
    },
    SessionCreated {
        app_key: String,
        process_name: String,
        pid: u32,
    },
    CommunicationChanged {
        active: bool,
    },
    AudioServiceRestarted,
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum AudioCommand {
    RefreshAll,
    SetMetersActive(bool),
    SetMasterVolume(f32),
    AdjustMasterVolume(f32),
    SetMasterMute(bool),
    ToggleMasterMute,
    SetMasterBalance(f32),
    SetMicVolume(f32),
    SetMicMute(bool),
    ToggleMicMute,
    SetDeviceVolume {
        device_id: String,
        volume: f32,
    },
    SetDeviceMute {
        device_id: String,
        muted: bool,
    },
    SetDefaultDevice {
        device_id: String,
        flow: DeviceFlow,
    },
    CycleDefaultOutput,
    SetAppVolume {
        app_key: String,
        volume: f32,
    },
    SetAppMute {
        app_key: String,
        muted: bool,
    },
    SetAppBalance {
        app_key: String,
        balance: f32,
    },
    RouteAppToDevice {
        app_key: String,
        device_id: Option<String>,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct AudioController {
    tx: Sender<AudioCommand>,
    snapshot: Arc<RwLock<AudioSnapshot>>,
}

impl AudioController {
    pub fn start() -> (Self, Receiver<AudioEvent>, JoinHandle<()>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
        let (evt_tx, evt_rx) = mpsc::channel::<AudioEvent>();
        let snapshot = Arc::new(RwLock::new(AudioSnapshot::default()));
        let snap_clone = Arc::clone(&snapshot);

        let handle = thread::Builder::new()
            .name("audio-core-worker".to_string())
            .spawn(move || {
                backend::run_audio_thread(cmd_rx, evt_tx, snap_clone);
            })
            .expect("Failed to spawn Core Audio worker thread");

        (
            Self {
                tx: cmd_tx,
                snapshot,
            },
            evt_rx,
            handle,
        )
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        self.snapshot.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn send(&self, cmd: AudioCommand) {
        let _ = self.tx.send(cmd);
    }
}
