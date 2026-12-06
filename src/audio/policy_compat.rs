//! Strictly isolated compatibility layer for undocumented Windows Core Audio policy interfaces.
//!
//! Microsoft's public Core Audio SDK does not expose APIs for:
//! 1. Changing the system-wide default playback/capture endpoint (`IPolicyConfig::SetDefaultEndpoint`).
//! 2. Routing an individual running application to a specific endpoint
//!    (`Windows.Media.Internal.AudioPolicyConfig` -> `SetPersistedDefaultAudioEndpoint`).
//!
//! All raw COM/WinRT vtable invocations live exclusively in this module. Every interface is probed
//! defensively at runtime and reports explicit capability status rather than assuming OS support.

use crate::audio::DeviceFlow;
use std::ffi::c_void;
use windows::core::{GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::WinRT::{RoGetActivationFactory, RoInitialize, RO_INIT_MULTITHREADED};

// Undocumented CPolicyConfigClient CLSID & IPolicyConfig IID (Windows 7 / 10 / 11)
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870AF99C_171D_4F9E_AF0D_E63DF40C2BC9);
const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xF8679F50_850A_41CF_9C72_430F290290C8);

// Undocumented Windows.Media.Internal.AudioPolicyConfig factory IIDs
const IID_AUDIO_POLICY_CONFIG_WIN11: GUID = GUID::from_u128(0xAB3D4648_E242_459F_B02F_541C70306324);
const IID_AUDIO_POLICY_CONFIG_WIN10: GUID = GUID::from_u128(0x2A59116D_6C4F_45E0_A74F_707E3FEF9258);

// Device interface GUIDs used in SWD#MMDEVAPI# paths for persisted per-app audio routing
const DEVINTERFACE_AUDIO_RENDER: &str = "{e6327cad-dcec-4949-ae8a-991e976a79d2}";
const DEVINTERFACE_AUDIO_CAPTURE: &str = "{2eef81be-33fa-4800-9670-1cd474972c3f}";

#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // Slots 3..=12 are opaque IPolicyConfig format/endpoint methods
    _reserved: [usize; 10],
    // Slot 13: HRESULT SetDefaultEndpoint(PCWSTR wszDeviceId, ERole eRole)
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, u32) -> HRESULT,
}

#[derive(Debug, Clone)]
pub struct PolicyProbeResult {
    pub default_switching_supported: bool,
    pub default_switching_note: String,
    pub per_app_routing_supported: bool,
    pub per_app_routing_note: String,
    pub app_policy_iid: Option<GUID>,
}

pub struct PolicyCompat {
    probe: PolicyProbeResult,
}

impl PolicyCompat {
    /// Probes undocumented COM/WinRT policy interfaces on the current COM-initialized thread.
    pub fn probe() -> Self {
        let (default_ok, default_note) = probe_policy_config();
        let (app_ok, app_note, app_iid) = probe_app_audio_policy();
        Self {
            probe: PolicyProbeResult {
                default_switching_supported: default_ok,
                default_switching_note: default_note,
                per_app_routing_supported: app_ok,
                per_app_routing_note: app_note,
                app_policy_iid: app_iid,
            },
        }
    }

    pub fn capabilities(&self) -> &PolicyProbeResult {
        &self.probe
    }

    /// Switches the Windows default endpoint for eConsole (0), eMultimedia (1), and eCommunications (2).
    pub fn set_default_endpoint(&self, device_id: &str) -> Result<(), String> {
        if !self.probe.default_switching_supported {
            return Err(format!(
                "Default device switching unavailable: {}",
                self.probe.default_switching_note
            ));
        }

        unsafe {
            let mut raw: *mut c_void = std::ptr::null_mut();
            let hr =
                co_create_instance_raw(&CLSID_POLICY_CONFIG_CLIENT, &IID_POLICY_CONFIG, &mut raw);
            if hr.is_err() || raw.is_null() {
                return Err(format!("IPolicyConfig activation failed (0x{:08X})", hr.0));
            }

            let vtbl = *(raw as *const *const IPolicyConfigVtbl);
            let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
            let pcw = PCWSTR(wide.as_ptr());

            let mut last_err = None;
            for role in 0u32..=2u32 {
                let r = ((*vtbl).set_default_endpoint)(raw, pcw, role);
                if r.is_err() {
                    last_err = Some(r);
                }
            }
            ((*vtbl).release)(raw);

            if let Some(err) = last_err {
                return Err(format!("SetDefaultEndpoint failed (0x{:08X})", err.0));
            }
            Ok(())
        }
    }

    /// Routes an individual process (`pid`) to `device_id`, or resets to system default when `None`.
    pub fn set_app_audio_endpoint(
        &self,
        pid: u32,
        flow: DeviceFlow,
        device_id: Option<&str>,
    ) -> Result<(), String> {
        let Some(iid) = self.probe.app_policy_iid else {
            return Err(format!(
                "Per-app audio routing unavailable on this Windows build: {}",
                self.probe.per_app_routing_note
            ));
        };

        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let class_name = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            let hr = ro_get_activation_factory_raw(&class_name, &iid, &mut factory_raw);
            if hr.is_err() || factory_raw.is_null() {
                return Err(format!(
                    "AudioPolicyConfig activation failed (0x{:08X})",
                    hr.0
                ));
            }

            let flow_val: u32 = match flow {
                DeviceFlow::Render => 0,
                DeviceFlow::Capture => 1,
            };
            let target_hstring = match device_id {
                Some(id) if !id.is_empty() => {
                    let iface = match flow {
                        DeviceFlow::Render => DEVINTERFACE_AUDIO_RENDER,
                        DeviceFlow::Capture => DEVINTERFACE_AUDIO_CAPTURE,
                    };
                    HSTRING::from(format!(r"\\?\SWD#MMDEVAPI#{id}#{iface}"))
                }
                _ => HSTRING::new(),
            };

            // VTable layout on IAudioPolicyConfigFactory (IInspectable = 6 slots + 19 methods -> slot 25)
            let vtbl = *(factory_raw as *const *const *const c_void);
            type SetPersistedFn = unsafe extern "system" fn(
                this: *mut c_void,
                process_id: u32,
                flow: u32,
                role: u32,
                device_id: *mut c_void,
            ) -> HRESULT;
            type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

            let set_fn: SetPersistedFn = std::mem::transmute(*vtbl.add(25));
            let release_fn: ReleaseFn = std::mem::transmute(*vtbl.add(2));

            let raw_hstr = std::mem::transmute_copy::<HSTRING, *mut c_void>(&target_hstring);
            let mut last_err = None;
            for role in [0u32, 1u32] {
                let r = set_fn(factory_raw, pid, flow_val, role, raw_hstr);
                if r.is_err() {
                    last_err = Some(r);
                }
            }
            release_fn(factory_raw);

            if let Some(err) = last_err {
                return Err(format!(
                    "SetPersistedDefaultAudioEndpoint failed (0x{:08X})",
                    err.0
                ));
            }
            Ok(())
        }
    }
}

unsafe fn co_create_instance_raw(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // Use windows-rs CoCreateInstance through IUnknown then QueryInterface for strict safety
    let unk: windows::core::Result<windows::core::IUnknown> =
        CoCreateInstance(clsid, None, CLSCTX_ALL);
    match unk {
        Ok(u) => {
            use windows::core::Interface;
            u.query(iid, out)
        }
        Err(e) => e.code(),
    }
}

unsafe fn ro_get_activation_factory_raw(
    class_name: &HSTRING,
    iid: &GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let unk: windows::core::Result<windows::core::IUnknown> = RoGetActivationFactory(class_name);
    match unk {
        Ok(u) => {
            use windows::core::Interface;
            u.query(iid, out)
        }
        Err(e) => e.code(),
    }
}

fn probe_policy_config() -> (bool, String) {
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        let hr = co_create_instance_raw(&CLSID_POLICY_CONFIG_CLIENT, &IID_POLICY_CONFIG, &mut raw);
        if hr.is_ok() && !raw.is_null() {
            let vtbl = *(raw as *const *const IPolicyConfigVtbl);
            ((*vtbl).release)(raw);
            (
                true,
                "IPolicyConfig verified (Win10/Win11 compatible)".to_string(),
            )
        } else {
            (
                false,
                format!("IPolicyConfig not available (HRESULT 0x{:08X})", hr.0),
            )
        }
    }
}

fn probe_app_audio_policy() -> (bool, String, Option<GUID>) {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        let class_name = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
        for (label, iid) in [
            ("Win11 / Win10 21H2+", IID_AUDIO_POLICY_CONFIG_WIN11),
            ("Win10 legacy", IID_AUDIO_POLICY_CONFIG_WIN10),
        ] {
            let mut raw: *mut c_void = std::ptr::null_mut();
            let hr = ro_get_activation_factory_raw(&class_name, &iid, &mut raw);
            if hr.is_ok() && !raw.is_null() {
                let vtbl = *(raw as *const *const *const c_void);
                let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtbl.add(2));
                release_fn(raw);
                return (
                    true,
                    format!("AudioPolicyConfig verified ({label})"),
                    Some(iid),
                );
            }
        }
        (
            false,
            "AudioPolicyConfig factory unavailable on this Windows build; fallback to system Settings".to_string(),
            None,
        )
    }
}
