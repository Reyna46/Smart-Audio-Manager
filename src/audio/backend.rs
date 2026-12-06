//! Event-driven Windows Core Audio (MMDevice + WASAPI) worker thread.
//!
//! Runs in a dedicated COM Multi-Threaded Apartment (`COINIT_MULTITHREADED`) and subscribes to:
//! - `IMMNotificationClient` (device plug/unplug, Bluetooth switching, default changes)
//! - `IAudioEndpointVolumeCallback` (master output & default microphone volume/mute changes)
//! - `IAudioSessionNotification` (new per-application audio sessions)
//! - `IAudioSessionEvents` (per-app volume/mute/state/AudioSrv disconnect notifications)
//! - `IAudioVolumeDuckNotification` (official Windows Communication session detection)
//! - `IAudioMeterInformation` (queried strictly when `meters_active == true` while UI is visible)

use crate::audio::icons::IconCache;
use crate::audio::policy_compat::PolicyCompat;
use crate::audio::{
    AudioCapabilities, AudioCommand, AudioDeviceInfo, AudioEvent, AudioSessionGroup, AudioSnapshot,
    DeviceFlow,
};
use crate::config::normalize_app_key;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use windows::core::{implement, GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
    IAudioMeterInformation,
};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, AudioSessionDisconnectReason,
    AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired,
    DisconnectReasonServerShutdown, EDataFlow, ERole, IAudioSessionControl, IAudioSessionControl2,
    IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2,
    IAudioSessionNotification, IAudioSessionNotification_Impl, IAudioVolumeDuckNotification,
    IAudioVolumeDuckNotification_Impl, IChannelAudioVolume, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, ISimpleAudioVolume, MMDeviceEnumerator,
    AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

#[derive(Debug)]
enum InternalSignal {
    DeviceAdded(String),
    DeviceRemoved(String),
    DeviceStateChanged(String, u32),
    DefaultChanged(DeviceFlow, String),
    EndpointVolumeChanged,
    SessionCreated,
    SessionChanged,
    ServerDisconnected,
    CommunicationDuck(bool),
}

#[implement(IMMNotificationClient)]
struct NotificationClient {
    tx: Sender<InternalSignal>,
}

impl IMMNotificationClient_Impl for NotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        let id = unsafe { pwstr_to_string(*pwstrdeviceid) };
        let _ = self
            .tx
            .send(InternalSignal::DeviceStateChanged(id, dwnewstate.0));
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let id = unsafe { pwstr_to_string(*pwstrdeviceid) };
        let _ = self.tx.send(InternalSignal::DeviceAdded(id));
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let id = unsafe { pwstr_to_string(*pwstrdeviceid) };
        let _ = self.tx.send(InternalSignal::DeviceRemoved(id));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if role == eConsole || role == eMultimedia {
            let id = unsafe { pwstr_to_string(*pwstrdefaultdeviceid) };
            let df = if flow == eCapture {
                DeviceFlow::Capture
            } else {
                DeviceFlow::Render
            };
            let _ = self.tx.send(InternalSignal::DefaultChanged(df, id));
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct EndpointVolumeCallback {
    tx: Sender<InternalSignal>,
}

impl IAudioEndpointVolumeCallback_Impl for EndpointVolumeCallback_Impl {
    fn OnNotify(&self, _pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::EndpointVolumeChanged);
        Ok(())
    }
}

#[implement(IAudioSessionNotification)]
struct SessionNotification {
    tx: Sender<InternalSignal>,
}

impl IAudioSessionNotification_Impl for SessionNotification_Impl {
    fn OnSessionCreated(
        &self,
        _newsession: Option<&IAudioSessionControl>,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::SessionCreated);
        Ok(())
    }
}

#[implement(IAudioVolumeDuckNotification)]
struct DuckNotification {
    tx: Sender<InternalSignal>,
}

impl IAudioVolumeDuckNotification_Impl for DuckNotification_Impl {
    fn OnVolumeDuckNotification(
        &self,
        _sessionid: &PCWSTR,
        _countcommunication_sessions: u32,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::CommunicationDuck(true));
        Ok(())
    }

    fn OnVolumeUnduckNotification(&self, _sessionid: &PCWSTR) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::CommunicationDuck(false));
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    tx: Sender<InternalSignal>,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(
        &self,
        _newdisplayname: &PCWSTR,
        _eventcontext: *const GUID,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::SessionChanged);
        Ok(())
    }

    fn OnIconPathChanged(
        &self,
        _newiconpath: &PCWSTR,
        _eventcontext: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        _newvolume: f32,
        _newmute: windows::Win32::Foundation::BOOL,
        _eventcontext: *const GUID,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::SessionChanged);
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _channelcount: u32,
        _newchannelvolumearray: *const f32,
        _changedchannel: u32,
        _eventcontext: *const GUID,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::SessionChanged);
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        _newgroupingparam: *const GUID,
        _eventcontext: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _newstate: AudioSessionState) -> windows::core::Result<()> {
        let _ = self.tx.send(InternalSignal::SessionChanged);
        Ok(())
    }

    fn OnSessionDisconnected(
        &self,
        disconnectreason: AudioSessionDisconnectReason,
    ) -> windows::core::Result<()> {
        if disconnectreason == DisconnectReasonServerShutdown {
            let _ = self.tx.send(InternalSignal::ServerDisconnected);
        } else {
            let _ = self.tx.send(InternalSignal::SessionChanged);
        }
        Ok(())
    }
}

struct LiveSession {
    control: IAudioSessionControl2,
    simple_vol: ISimpleAudioVolume,
    channel_vol: Option<IChannelAudioVolume>,
    meter: Option<IAudioMeterInformation>,
    events: IAudioSessionEvents,
    app_key: String,
    display_name: String,
    process_name: String,
    exe_path: Option<String>,
    pid: u32,
    session_id: String,
    device_id: String,
    is_system_sounds: bool,
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .control
                .UnregisterAudioSessionNotification(&self.events);
        }
    }
}

struct AudioEngine {
    enumerator: Option<IMMDeviceEnumerator>,
    notif_client: Option<IMMNotificationClient>,
    master_vol: Option<IAudioEndpointVolume>,
    master_vol_cb: Option<IAudioEndpointVolumeCallback>,
    master_meter: Option<IAudioMeterInformation>,
    mic_vol: Option<IAudioEndpointVolume>,
    mic_vol_cb: Option<IAudioEndpointVolumeCallback>,
    mic_meter: Option<IAudioMeterInformation>,
    session_mgr: Option<IAudioSessionManager2>,
    session_notif: Option<IAudioSessionNotification>,
    duck_notif: Option<IAudioVolumeDuckNotification>,
    live_sessions: Vec<LiveSession>,
    policy: PolicyCompat,
    icon_cache: IconCache,
    sig_tx: Sender<InternalSignal>,
    evt_tx: Sender<AudioEvent>,
    snapshot: Arc<RwLock<AudioSnapshot>>,
    meters_active: bool,
    communication_active: bool,
    known_device_ids: Vec<(String, String, DeviceFlow)>,
    known_session_keys: Vec<String>,
    service_connected: bool,
}

impl AudioEngine {
    fn new(
        sig_tx: Sender<InternalSignal>,
        evt_tx: Sender<AudioEvent>,
        snapshot: Arc<RwLock<AudioSnapshot>>,
    ) -> Self {
        let policy = PolicyCompat::probe();
        Self {
            enumerator: None,
            notif_client: None,
            master_vol: None,
            master_vol_cb: None,
            master_meter: None,
            mic_vol: None,
            mic_vol_cb: None,
            mic_meter: None,
            session_mgr: None,
            session_notif: None,
            duck_notif: None,
            live_sessions: Vec::new(),
            policy,
            icon_cache: IconCache::new(),
            sig_tx,
            evt_tx,
            snapshot,
            meters_active: false,
            communication_active: false,
            known_device_ids: Vec::new(),
            known_session_keys: Vec::new(),
            service_connected: false,
        }
    }

    fn teardown_com(&mut self) {
        self.live_sessions.clear();
        unsafe {
            if let (Some(mgr), Some(sn)) = (&self.session_mgr, &self.session_notif) {
                let _ = mgr.UnregisterSessionNotification(sn);
            }
            if let (Some(mgr), Some(dn)) = (&self.session_mgr, &self.duck_notif) {
                let _ = mgr.UnregisterDuckNotification(dn);
            }
            if let (Some(vol), Some(cb)) = (&self.master_vol, &self.master_vol_cb) {
                let _ = vol.UnregisterControlChangeNotify(cb);
            }
            if let (Some(vol), Some(cb)) = (&self.mic_vol, &self.mic_vol_cb) {
                let _ = vol.UnregisterControlChangeNotify(cb);
            }
            if let (Some(en), Some(nc)) = (&self.enumerator, &self.notif_client) {
                let _ = en.UnregisterEndpointNotificationCallback(nc);
            }
        }
        self.session_notif = None;
        self.duck_notif = None;
        self.session_mgr = None;
        self.master_vol_cb = None;
        self.master_vol = None;
        self.master_meter = None;
        self.mic_vol_cb = None;
        self.mic_vol = None;
        self.mic_meter = None;
        self.notif_client = None;
        self.enumerator = None;
    }

    fn init_enumerator(&mut self) -> bool {
        self.teardown_com();
        unsafe {
            let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                self.service_connected = false;
                return false;
            };

            let client: IMMNotificationClient = NotificationClient {
                tx: self.sig_tx.clone(),
            }
            .into();
            let _ = enumerator.RegisterEndpointNotificationCallback(&client);

            self.enumerator = Some(enumerator);
            self.notif_client = Some(client);
            self.service_connected = true;
            self.rebind_default_endpoints();
            true
        }
    }

    fn rebind_default_endpoints(&mut self) {
        self.live_sessions.clear();
        unsafe {
            if let (Some(mgr), Some(sn)) = (&self.session_mgr, &self.session_notif) {
                let _ = mgr.UnregisterSessionNotification(sn);
            }
            if let (Some(mgr), Some(dn)) = (&self.session_mgr, &self.duck_notif) {
                let _ = mgr.UnregisterDuckNotification(dn);
            }
            if let (Some(vol), Some(cb)) = (&self.master_vol, &self.master_vol_cb) {
                let _ = vol.UnregisterControlChangeNotify(cb);
            }
            if let (Some(vol), Some(cb)) = (&self.mic_vol, &self.mic_vol_cb) {
                let _ = vol.UnregisterControlChangeNotify(cb);
            }
        }
        self.session_notif = None;
        self.duck_notif = None;
        self.session_mgr = None;
        self.master_vol_cb = None;
        self.master_vol = None;
        self.master_meter = None;
        self.mic_vol_cb = None;
        self.mic_vol = None;
        self.mic_meter = None;

        let Some(enumerator) = &self.enumerator else {
            return;
        };

        unsafe {
            // Default Render (Speakers / Headphones)
            if let Ok(render_dev) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                if let Ok(vol) = render_dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                    let cb: IAudioEndpointVolumeCallback = EndpointVolumeCallback {
                        tx: self.sig_tx.clone(),
                    }
                    .into();
                    let _ = vol.RegisterControlChangeNotify(&cb);
                    self.master_vol = Some(vol);
                    self.master_vol_cb = Some(cb);
                }
                if let Ok(meter) = render_dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) {
                    self.master_meter = Some(meter);
                }
                if let Ok(mgr) = render_dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                    let sn: IAudioSessionNotification = SessionNotification {
                        tx: self.sig_tx.clone(),
                    }
                    .into();
                    let _ = mgr.RegisterSessionNotification(&sn);
                    // Trigger enumerator once as required by Microsoft WASAPI docs for session callbacks to fire!
                    let _ = mgr.GetSessionEnumerator();

                    let dn: IAudioVolumeDuckNotification = DuckNotification {
                        tx: self.sig_tx.clone(),
                    }
                    .into();
                    let _ = mgr.RegisterDuckNotification(PCWSTR::null(), &dn);

                    self.session_notif = Some(sn);
                    self.duck_notif = Some(dn);
                    self.session_mgr = Some(mgr);
                }
            }

            // Default Capture (Microphone)
            if let Ok(capture_dev) = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) {
                if let Ok(vol) = capture_dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                    let cb: IAudioEndpointVolumeCallback = EndpointVolumeCallback {
                        tx: self.sig_tx.clone(),
                    }
                    .into();
                    let _ = vol.RegisterControlChangeNotify(&cb);
                    self.mic_vol = Some(vol);
                    self.mic_vol_cb = Some(cb);
                }
                if let Ok(meter) = capture_dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
                {
                    self.mic_meter = Some(meter);
                }
            }
        }
        self.refresh_sessions();
    }

    fn refresh_sessions(&mut self) {
        self.live_sessions.clear();
        let Some(enumerator) = &self.enumerator else {
            return;
        };

        let render_devices = enumerate_imm_devices(enumerator, eRender);
        let mut newly_created: Vec<(String, String, u32)> = Vec::new();

        unsafe {
            for (dev_id, device) in render_devices {
                let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                    continue;
                };
                let Ok(sess_enum) = mgr.GetSessionEnumerator() else {
                    continue;
                };
                let count = sess_enum.GetCount().unwrap_or(0);
                for i in 0..count {
                    let Ok(ctrl1) = sess_enum.GetSession(i) else {
                        continue;
                    };
                    let state = ctrl1.GetState().unwrap_or(AudioSessionStateExpired);
                    if state == AudioSessionStateExpired {
                        continue;
                    }
                    let Ok(ctrl2) = windows::core::Interface::cast::<IAudioSessionControl2>(&ctrl1)
                    else {
                        continue;
                    };
                    let Ok(simple_vol) =
                        windows::core::Interface::cast::<ISimpleAudioVolume>(&ctrl1)
                    else {
                        continue;
                    };
                    let channel_vol =
                        windows::core::Interface::cast::<IChannelAudioVolume>(&ctrl1).ok();
                    let meter =
                        windows::core::Interface::cast::<IAudioMeterInformation>(&ctrl1).ok();

                    let is_sys = ctrl2.IsSystemSoundsSession() == HRESULT(0);
                    let pid = ctrl2.GetProcessId().unwrap_or(0);
                    let sess_id = ctrl2
                        .GetSessionInstanceIdentifier()
                        .map(|p| take_pwstr(p))
                        .unwrap_or_else(|_| format!("sess_{dev_id}_{i}"));

                    let raw_disp = ctrl2
                        .GetDisplayName()
                        .map(|p| take_pwstr(p))
                        .unwrap_or_default();

                    let (app_key, display_name, process_name, exe_path) = if is_sys {
                        (
                            "system_sounds".to_string(),
                            "System Sounds".to_string(),
                            "System".to_string(),
                            None,
                        )
                    } else {
                        let exe = query_process_exe(pid);
                        let pname = exe
                            .as_deref()
                            .and_then(|p| Path::new(p).file_name().and_then(|f| f.to_str()))
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("PID {pid}"));
                        let key = normalize_app_key(&pname);
                        let nice_name = clean_display_name(&raw_disp, &pname);
                        (key, nice_name, pname, exe)
                    };

                    let ev: IAudioSessionEvents = SessionEvents {
                        tx: self.sig_tx.clone(),
                    }
                    .into();
                    let _ = ctrl2.RegisterAudioSessionNotification(&ev);

                    if !self.known_session_keys.contains(&app_key) {
                        newly_created.push((app_key.clone(), process_name.clone(), pid));
                    }

                    self.live_sessions.push(LiveSession {
                        control: ctrl2,
                        simple_vol,
                        channel_vol,
                        meter,
                        events: ev,
                        app_key,
                        display_name,
                        process_name,
                        exe_path,
                        pid,
                        session_id: sess_id,
                        device_id: dev_id.clone(),
                        is_system_sounds: is_sys,
                    });
                }
            }
        }

        self.known_session_keys = self
            .live_sessions
            .iter()
            .map(|s| s.app_key.clone())
            .collect();

        for (app_key, process_name, pid) in newly_created {
            let _ = self.evt_tx.send(AudioEvent::SessionCreated {
                app_key,
                process_name,
                pid,
            });
        }
    }

    fn rebuild_snapshot(&mut self) {
        let Some(enumerator) = &self.enumerator else {
            let mut snap = AudioSnapshot::default();
            let cap = self.policy.capabilities();
            snap.capabilities = AudioCapabilities {
                default_switching_supported: cap.default_switching_supported,
                default_switching_note: cap.default_switching_note.clone(),
                per_app_routing_supported: cap.per_app_routing_supported,
                per_app_routing_note: cap.per_app_routing_note.clone(),
                audio_service_connected: false,
            };
            if let Ok(mut guard) = self.snapshot.write() {
                *guard = snap;
            }
            let _ = self.evt_tx.send(AudioEvent::SnapshotUpdated);
            return;
        };

        let default_out_id = get_default_id(enumerator, eRender, eConsole);
        let default_out_comm = get_default_id(enumerator, eRender, eCommunications);
        let default_in_id = get_default_id(enumerator, eCapture, eConsole);
        let default_in_comm = get_default_id(enumerator, eCapture, eCommunications);

        let output_devices = build_device_list(
            enumerator,
            eRender,
            default_out_id.as_deref(),
            default_out_comm.as_deref(),
            self.meters_active,
        );
        let input_devices = build_device_list(
            enumerator,
            eCapture,
            default_in_id.as_deref(),
            default_in_comm.as_deref(),
            self.meters_active,
        );

        let (master_volume, master_muted, master_balance, master_balance_supported) =
            read_endpoint_state(&self.master_vol);
        let master_peak = if self.meters_active {
            read_peak(&self.master_meter)
        } else {
            0.0
        };

        let (mic_volume, mic_muted, _, _) = read_endpoint_state(&self.mic_vol);
        let mic_peak = if self.meters_active {
            read_peak(&self.mic_meter)
        } else {
            0.0
        };

        // Group multiple sessions belonging to the same app (e.g. Chrome/Edge tabs)
        let mut grouped: BTreeMap<String, AudioSessionGroup> = BTreeMap::new();
        for s in &self.live_sessions {
            let (vol, muted, bal, bal_ok, active, peak) = unsafe {
                let v = s
                    .simple_vol
                    .GetMasterVolume()
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                let m = s.simple_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                let (b, bok) = read_channel_balance(&s.channel_vol);
                let act = s
                    .control
                    .GetState()
                    .map(|st| st == AudioSessionStateActive)
                    .unwrap_or(false);
                let pk = if self.meters_active {
                    read_peak(&s.meter)
                } else {
                    0.0
                };
                (v, m, b, bok, act, pk)
            };

            let icon_rgba = s
                .exe_path
                .as_deref()
                .and_then(|p| self.icon_cache.get_or_extract(p));

            grouped
                .entry(s.app_key.clone())
                .and_modify(|g| {
                    if !g.process_ids.contains(&s.pid) && s.pid != 0 {
                        g.process_ids.push(s.pid);
                    }
                    g.session_ids.push(s.session_id.clone());
                    g.is_active |= active;
                    g.peak = g.peak.max(peak);
                    if active {
                        g.volume = vol;
                        g.muted = muted;
                        g.device_id = s.device_id.clone();
                    }
                })
                .or_insert_with(|| AudioSessionGroup {
                    key: s.app_key.clone(),
                    display_name: s.display_name.clone(),
                    process_name: s.process_name.clone(),
                    exe_path: s.exe_path.clone(),
                    process_ids: if s.pid != 0 { vec![s.pid] } else { Vec::new() },
                    session_ids: vec![s.session_id.clone()],
                    device_id: s.device_id.clone(),
                    volume: vol,
                    muted,
                    balance: bal,
                    balance_supported: bal_ok,
                    peak,
                    is_system_sounds: s.is_system_sounds,
                    is_active: active,
                    icon_rgba,
                });
        }

        let mut sessions: Vec<AudioSessionGroup> = grouped.into_values().collect();
        sessions.sort_by(|a, b| {
            a.is_system_sounds
                .cmp(&b.is_system_sounds)
                .then_with(|| b.is_active.cmp(&a.is_active))
                .then_with(|| {
                    a.display_name
                        .to_lowercase()
                        .cmp(&b.display_name.to_lowercase())
                })
        });

        let cap = self.policy.capabilities();
        let snap = AudioSnapshot {
            output_devices: output_devices.clone(),
            input_devices: input_devices.clone(),
            default_output_id: default_out_id,
            default_input_id: default_in_id,
            master_volume,
            master_muted,
            master_balance,
            master_balance_supported,
            master_peak,
            mic_volume,
            mic_muted,
            mic_peak,
            sessions,
            communication_active: self.communication_active,
            capabilities: AudioCapabilities {
                default_switching_supported: cap.default_switching_supported,
                default_switching_note: cap.default_switching_note.clone(),
                per_app_routing_supported: cap.per_app_routing_supported,
                per_app_routing_note: cap.per_app_routing_note.clone(),
                audio_service_connected: self.service_connected,
            },
        };

        // Track known devices so connect/disconnect events carry friendly names
        self.known_device_ids.clear();
        for d in &output_devices {
            self.known_device_ids
                .push((d.id.clone(), d.name.clone(), DeviceFlow::Render));
        }
        for d in &input_devices {
            self.known_device_ids
                .push((d.id.clone(), d.name.clone(), DeviceFlow::Capture));
        }

        if let Ok(mut guard) = self.snapshot.write() {
            *guard = snap;
        }
        let _ = self.evt_tx.send(AudioEvent::SnapshotUpdated);
    }

    fn update_peaks_only(&mut self) {
        if !self.meters_active {
            return;
        }
        let master_peak = read_peak(&self.master_meter);
        let mic_peak = read_peak(&self.mic_meter);

        let mut app_peaks: BTreeMap<String, f32> = BTreeMap::new();
        for s in &self.live_sessions {
            let pk = read_peak(&s.meter);
            app_peaks
                .entry(s.app_key.clone())
                .and_modify(|v| *v = v.max(pk))
                .or_insert(pk);
        }

        if let Ok(mut guard) = self.snapshot.write() {
            guard.master_peak = master_peak;
            guard.mic_peak = mic_peak;
            for sess in &mut guard.sessions {
                sess.peak = app_peaks.get(&sess.key).copied().unwrap_or(0.0);
            }
        }
    }

    fn handle_command(&mut self, cmd: AudioCommand) -> bool {
        match cmd {
            AudioCommand::Shutdown => return false,
            AudioCommand::RefreshAll => {
                if self.enumerator.is_none() {
                    self.init_enumerator();
                } else {
                    self.refresh_sessions();
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetMetersActive(active) => {
                self.meters_active = active;
                if !active {
                    if let Ok(mut guard) = self.snapshot.write() {
                        guard.master_peak = 0.0;
                        guard.mic_peak = 0.0;
                        for s in &mut guard.sessions {
                            s.peak = 0.0;
                        }
                    }
                }
            }
            AudioCommand::SetMasterVolume(v) => {
                if let Some(vol) = &self.master_vol {
                    unsafe {
                        let _ = vol.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::AdjustMasterVolume(delta) => {
                if let Some(vol) = &self.master_vol {
                    unsafe {
                        let cur = vol.GetMasterVolumeLevelScalar().unwrap_or(0.5);
                        let next = (cur + delta).clamp(0.0, 1.0);
                        let _ = vol.SetMasterVolumeLevelScalar(next, std::ptr::null());
                        if next > 0.0 && delta > 0.0 {
                            let _ = vol.SetMute(false, std::ptr::null());
                        }
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetMasterMute(muted) => {
                if let Some(vol) = &self.master_vol {
                    unsafe {
                        let _ = vol.SetMute(muted, std::ptr::null());
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::ToggleMasterMute => {
                if let Some(vol) = &self.master_vol {
                    unsafe {
                        let cur = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                        let _ = vol.SetMute(!cur, std::ptr::null());
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetMasterBalance(balance) => {
                if let Some(vol) = &self.master_vol {
                    apply_endpoint_balance(vol, balance.clamp(-1.0, 1.0));
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetMicVolume(v) => {
                if let Some(vol) = &self.mic_vol {
                    unsafe {
                        let _ = vol.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetMicMute(muted) => {
                if let Some(vol) = &self.mic_vol {
                    unsafe {
                        let _ = vol.SetMute(muted, std::ptr::null());
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::ToggleMicMute => {
                if let Some(vol) = &self.mic_vol {
                    unsafe {
                        let cur = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                        let _ = vol.SetMute(!cur, std::ptr::null());
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetDeviceVolume { device_id, volume } => {
                if let Some(en) = &self.enumerator {
                    if let Some(dev) = get_device_by_id(en, &device_id) {
                        unsafe {
                            if let Ok(v) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                                let _ = v.SetMasterVolumeLevelScalar(
                                    volume.clamp(0.0, 1.0),
                                    std::ptr::null(),
                                );
                            }
                        }
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetDeviceMute { device_id, muted } => {
                if let Some(en) = &self.enumerator {
                    if let Some(dev) = get_device_by_id(en, &device_id) {
                        unsafe {
                            if let Ok(v) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                                let _ = v.SetMute(muted, std::ptr::null());
                            }
                        }
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetDefaultDevice { device_id, .. } => {
                if self.policy.set_default_endpoint(&device_id).is_ok() {
                    self.rebind_default_endpoints();
                    self.rebuild_snapshot();
                }
            }
            AudioCommand::CycleDefaultOutput => {
                let snap = self.snapshot.read().map(|g| g.clone()).unwrap_or_default();
                if snap.output_devices.len() >= 2 {
                    let cur_idx = snap
                        .default_output_id
                        .as_deref()
                        .and_then(|id| snap.output_devices.iter().position(|d| d.id == id))
                        .unwrap_or(0);
                    let next = &snap.output_devices[(cur_idx + 1) % snap.output_devices.len()];
                    if self.policy.set_default_endpoint(&next.id).is_ok() {
                        self.rebind_default_endpoints();
                        self.rebuild_snapshot();
                    }
                }
            }
            AudioCommand::SetAppVolume { app_key, volume } => {
                let v = volume.clamp(0.0, 1.0);
                for s in &self.live_sessions {
                    if s.app_key == app_key {
                        unsafe {
                            let _ = s.simple_vol.SetMasterVolume(v, std::ptr::null());
                        }
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetAppMute { app_key, muted } => {
                for s in &self.live_sessions {
                    if s.app_key == app_key {
                        unsafe {
                            let _ = s.simple_vol.SetMute(muted, std::ptr::null());
                        }
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::SetAppBalance { app_key, balance } => {
                let b = balance.clamp(-1.0, 1.0);
                for s in &self.live_sessions {
                    if s.app_key == app_key {
                        apply_channel_balance(&s.channel_vol, b);
                    }
                }
                self.rebuild_snapshot();
            }
            AudioCommand::RouteAppToDevice { app_key, device_id } => {
                let pids: Vec<u32> = self
                    .live_sessions
                    .iter()
                    .filter(|s| s.app_key == app_key && s.pid != 0)
                    .map(|s| s.pid)
                    .collect();
                for pid in pids {
                    let _ = self.policy.set_app_audio_endpoint(
                        pid,
                        DeviceFlow::Render,
                        device_id.as_deref(),
                    );
                }
                self.refresh_sessions();
                self.rebuild_snapshot();
            }
        }
        true
    }

    fn handle_signal(&mut self, sig: InternalSignal) {
        match sig {
            InternalSignal::DeviceAdded(id) => {
                self.rebind_default_endpoints();
                self.rebuild_snapshot();
                if let Some((_, name, flow)) = self.known_device_ids.iter().find(|d| d.0 == id) {
                    let _ = self.evt_tx.send(AudioEvent::DeviceConnected {
                        device_id: id,
                        name: name.clone(),
                        flow: *flow,
                    });
                }
            }
            InternalSignal::DeviceRemoved(id) => {
                self.rebind_default_endpoints();
                self.rebuild_snapshot();
                let _ = self
                    .evt_tx
                    .send(AudioEvent::DeviceDisconnected { device_id: id });
            }
            InternalSignal::DeviceStateChanged(id, state) => {
                self.rebind_default_endpoints();
                self.rebuild_snapshot();
                if state == DEVICE_STATE_ACTIVE.0 {
                    if let Some((_, name, flow)) = self.known_device_ids.iter().find(|d| d.0 == id)
                    {
                        let _ = self.evt_tx.send(AudioEvent::DeviceConnected {
                            device_id: id,
                            name: name.clone(),
                            flow: *flow,
                        });
                    }
                } else {
                    let _ = self
                        .evt_tx
                        .send(AudioEvent::DeviceDisconnected { device_id: id });
                }
            }
            InternalSignal::DefaultChanged(flow, id) => {
                self.rebind_default_endpoints();
                self.rebuild_snapshot();
                let _ = self.evt_tx.send(AudioEvent::DefaultDeviceChanged {
                    device_id: id,
                    flow,
                });
            }
            InternalSignal::EndpointVolumeChanged => {
                self.rebuild_snapshot();
            }
            InternalSignal::SessionCreated | InternalSignal::SessionChanged => {
                self.refresh_sessions();
                self.rebuild_snapshot();
            }
            InternalSignal::CommunicationDuck(active) => {
                if self.communication_active != active {
                    self.communication_active = active;
                    self.rebuild_snapshot();
                    let _ = self
                        .evt_tx
                        .send(AudioEvent::CommunicationChanged { active });
                }
            }
            InternalSignal::ServerDisconnected => {
                // Windows Audio service (AudioSrv) restarted — cleanly rebuild COM bindings
                std::thread::sleep(Duration::from_millis(400));
                if self.init_enumerator() {
                    self.rebuild_snapshot();
                    let _ = self.evt_tx.send(AudioEvent::AudioServiceRestarted);
                }
            }
        }
    }
}

pub fn run_audio_thread(
    cmd_rx: Receiver<AudioCommand>,
    evt_tx: Sender<AudioEvent>,
    snapshot: Arc<RwLock<AudioSnapshot>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let (sig_tx, sig_rx) = std::sync::mpsc::channel::<InternalSignal>();
    let mut engine = AudioEngine::new(sig_tx, evt_tx, snapshot);
    engine.init_enumerator();
    engine.rebuild_snapshot();

    // Pure event-driven loop: blocks quietly on commands when idle; drains COM callback signals promptly
    loop {
        // Drain any pending COM callback signals first
        let mut drained = false;
        while let Ok(sig) = sig_rx.try_recv() {
            engine.handle_signal(sig);
            drained = true;
        }
        if drained && !engine.service_connected {
            engine.init_enumerator();
            engine.rebuild_snapshot();
        }

        // Wait up to 150ms when idle (or 45ms only when meters are active) — practically 0% CPU
        let wait = if engine.meters_active {
            Duration::from_millis(45)
        } else {
            Duration::from_millis(150)
        };

        match cmd_rx.recv_timeout(wait) {
            Ok(cmd) => {
                if !engine.handle_command(cmd) {
                    break;
                }
                while let Ok(more) = cmd_rx.try_recv() {
                    if !engine.handle_command(more) {
                        engine.teardown_com();
                        unsafe {
                            CoUninitialize();
                        }
                        return;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if engine.meters_active {
                    engine.update_peaks_only();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    engine.teardown_com();
    unsafe {
        CoUninitialize();
    }
}

// ==================== CORE AUDIO HELPERS ====================

unsafe fn pwstr_to_string(ptr: PCWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    ptr.to_string().unwrap_or_default()
}

unsafe fn take_pwstr(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let s = ptr.to_string().unwrap_or_default();
    CoTaskMemFree(Some(ptr.0 as *const std::ffi::c_void));
    s
}

fn get_default_id(en: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) -> Option<String> {
    unsafe {
        let dev = en.GetDefaultAudioEndpoint(flow, role).ok()?;
        let id_ptr = dev.GetId().ok()?;
        Some(take_pwstr(id_ptr))
    }
}

fn get_device_by_id(en: &IMMDeviceEnumerator, id: &str) -> Option<IMMDevice> {
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { en.GetDevice(PCWSTR(wide.as_ptr())).ok() }
}

fn enumerate_imm_devices(en: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<(String, IMMDevice)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(coll) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = coll.GetCount().unwrap_or(0);
        for i in 0..count {
            if let Ok(dev) = coll.Item(i) {
                if let Ok(id_ptr) = dev.GetId() {
                    out.push((take_pwstr(id_ptr), dev));
                }
            }
        }
    }
    out
}

fn read_device_friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
            return "Audio Device".to_string();
        };
        let Ok(mut val) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return "Audio Device".to_string();
        };
        let name = val.to_string();
        let _ = PropVariantClear(&mut val);
        if name.trim().is_empty() {
            "Audio Device".to_string()
        } else {
            name
        }
    }
}

fn build_device_list(
    en: &IMMDeviceEnumerator,
    flow: EDataFlow,
    default_id: Option<&str>,
    default_comm_id: Option<&str>,
    meters_active: bool,
) -> Vec<AudioDeviceInfo> {
    let df = if flow == eCapture {
        DeviceFlow::Capture
    } else {
        DeviceFlow::Render
    };
    let mut list = Vec::new();
    for (id, dev) in enumerate_imm_devices(en, flow) {
        let name = read_device_friendly_name(&dev);
        let (volume, muted, balance, balance_supported, peak) = unsafe {
            let vol = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok();
            let (v, m, b, bok) = read_endpoint_state(&vol);
            let pk = if meters_active {
                let meter = dev
                    .Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
                    .ok();
                read_peak(&meter)
            } else {
                0.0
            };
            (v, m, b, bok, pk)
        };
        list.push(AudioDeviceInfo {
            is_default: default_id == Some(id.as_str()),
            is_default_comm: default_comm_id == Some(id.as_str()),
            id,
            name,
            flow: df,
            volume,
            muted,
            balance,
            balance_supported,
            peak,
        });
    }
    list.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

fn read_endpoint_state(vol: &Option<IAudioEndpointVolume>) -> (f32, bool, f32, bool) {
    let Some(v) = vol else {
        return (0.0, false, 0.0, false);
    };
    unsafe {
        let level = v
            .GetMasterVolumeLevelScalar()
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let muted = v.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        let ch = v.GetChannelCount().unwrap_or(0);
        if ch >= 2 {
            let l = v.GetChannelVolumeLevelScalar(0).unwrap_or(level);
            let r = v.GetChannelVolumeLevelScalar(1).unwrap_or(level);
            (level, muted, compute_balance(l, r), true)
        } else {
            (level, muted, 0.0, false)
        }
    }
}

fn apply_endpoint_balance(vol: &IAudioEndpointVolume, balance: f32) {
    unsafe {
        if vol.GetChannelCount().unwrap_or(0) < 2 {
            return;
        }
        let master = vol
            .GetMasterVolumeLevelScalar()
            .unwrap_or(0.5)
            .clamp(0.01, 1.0);
        let (l, r) = balance_to_lr(master, balance);
        let _ = vol.SetChannelVolumeLevelScalar(0, l, std::ptr::null());
        let _ = vol.SetChannelVolumeLevelScalar(1, r, std::ptr::null());
    }
}

fn read_channel_balance(ch_vol: &Option<IChannelAudioVolume>) -> (f32, bool) {
    let Some(cv) = ch_vol else {
        return (0.0, false);
    };
    unsafe {
        if cv.GetChannelCount().unwrap_or(0) < 2 {
            return (0.0, false);
        }
        let l = cv.GetChannelVolume(0).unwrap_or(1.0);
        let r = cv.GetChannelVolume(1).unwrap_or(1.0);
        (compute_balance(l, r), true)
    }
}

fn apply_channel_balance(ch_vol: &Option<IChannelAudioVolume>, balance: f32) {
    let Some(cv) = ch_vol else {
        return;
    };
    unsafe {
        if cv.GetChannelCount().unwrap_or(0) < 2 {
            return;
        }
        let (l, r) = balance_to_lr(1.0, balance);
        let _ = cv.SetChannelVolume(0, l, std::ptr::null());
        let _ = cv.SetChannelVolume(1, r, std::ptr::null());
    }
}

fn read_peak(meter: &Option<IAudioMeterInformation>) -> f32 {
    let Some(m) = meter else {
        return 0.0;
    };
    unsafe { m.GetPeakValue().unwrap_or(0.0).clamp(0.0, 1.0) }
}

pub fn compute_balance(left: f32, right: f32) -> f32 {
    let max_lr = left.max(right);
    if max_lr <= 0.0001 {
        return 0.0;
    }
    ((right - left) / max_lr).clamp(-1.0, 1.0)
}

pub fn balance_to_lr(base: f32, balance: f32) -> (f32, f32) {
    let b = balance.clamp(-1.0, 1.0);
    if b < 0.0 {
        (base, (base * (1.0 + b)).clamp(0.0, 1.0))
    } else {
        ((base * (1.0 - b)).clamp(0.0, 1.0), base)
    }
}

fn query_process_exe(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; MAX_PATH as usize * 2];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }
}

fn clean_display_name(raw_display: &str, process_name: &str) -> String {
    let trimmed = raw_display.trim();
    if !trimmed.is_empty() && !trimmed.starts_with('@') && !trimmed.contains("%windir%") {
        return trimmed.to_string();
    }
    let stem = Path::new(process_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(process_name);
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Application".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_balance_math() {
        assert!((compute_balance(0.8, 0.8)).abs() < 1e-5);
        assert!((compute_balance(1.0, 0.0) - (-1.0)).abs() < 1e-5);
        assert!((compute_balance(0.0, 1.0) - 1.0).abs() < 1e-5);
        let (l, r) = balance_to_lr(0.8, -0.5);
        assert!((l - 0.8).abs() < 1e-5);
        assert!((r - 0.4).abs() < 1e-5);
    }

    #[test]
    fn test_clean_display_name() {
        assert_eq!(
            clean_display_name("@%SystemRoot%\\foo,-101", "chrome.exe"),
            "Chrome"
        );
        assert_eq!(
            clean_display_name("Spotify Premium", "spotify.exe"),
            "Spotify Premium"
        );
    }

    #[test]
    fn test_live_core_audio_enumeration_and_policy_probe() {
        let (ctrl, _evt_rx, handle) = crate::audio::AudioController::start();
        std::thread::sleep(Duration::from_millis(250));
        let snap = ctrl.snapshot();
        assert!(
            snap.capabilities.audio_service_connected,
            "Windows Core Audio service should initialize cleanly"
        );
        // Log actual detected hardware capabilities (verified live)
        println!(
            "Detected outputs={}, inputs={}, default_switch={} ({}), per_app_route={} ({})",
            snap.output_devices.len(),
            snap.input_devices.len(),
            snap.capabilities.default_switching_supported,
            snap.capabilities.default_switching_note,
            snap.capabilities.per_app_routing_supported,
            snap.capabilities.per_app_routing_note
        );
        ctrl.send(AudioCommand::Shutdown);
        handle
            .join()
            .expect("audio worker should shut down cleanly");
    }
}
