//! Native Win32 System Tray, Mouse-Wheel-Over-Tray Volume Hook, Customizable Global Hotkeys,
//! Windows Startup Integration (`HKCU\...\Run`), System Theme Detection, and Native File Dialogs.

use crate::config::{AudioProfile, HotkeyBinding, ThemeMode};
use std::ffi::c_void;
use std::mem::size_of;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SZ,
};
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
    OPENFILENAMEW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, VK_DOWN, VK_END, VK_F1, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RIGHT,
    VK_SPACE, VK_UP,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW,
    NOTIFYICONIDENTIFIER, NOTIFYICON_VERSION_4,
};
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW,
    SetWindowsHookExW, TrackPopupMenu, TranslateMessage, UnhookWindowsHookEx, CREATESTRUCTW,
    GWLP_USERDATA, HHOOK, HICON, ICONINFO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG,
    MSLLHOOKSTRUCT, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WH_MOUSE_LL, WM_APP,
    WM_CONTEXTMENU, WM_MOUSEWHEEL, WM_NCCREATE, WM_NULL, WNDCLASSEXW, WS_OVERLAPPED,
};

pub const TRAY_HOST_CLASS: &str = "SmartAudioManager_TrayHost";
const TRAY_UID: u32 = 4041;
const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_SHOW_MIXER: u32 = WM_APP + 2;
const WM_APP_UPDATE_TRAY: u32 = WM_APP + 3;
const WM_APP_RELOAD_HOTKEYS: u32 = WM_APP + 4;
const WM_APP_QUIT: u32 = WM_APP + 5;

const RUN_REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "SmartAudioManager";

static TRAY_HWND_GLOBAL: AtomicIsize = AtomicIsize::new(0);
static WHEEL_HOOK_ENABLED: AtomicBool = AtomicBool::new(true);
static WHEEL_EVENT_TX: std::sync::OnceLock<Sender<TrayEvent>> = std::sync::OnceLock::new();

#[derive(Debug, Clone)]
pub enum TrayEvent {
    ToggleMixer,
    OpenSettings,
    WheelVolumeDelta(i32), // +1 for up, -1 for down
    HotkeyTriggered(String),
    ToggleMasterMute,
    ToggleMicMute,
    ApplyProfile(String),
    ToggleStartup,
    Exit,
}

#[derive(Clone)]
pub struct TrayHandle {
    hwnd: std::sync::Arc<AtomicIsize>,
    hotkeys: std::sync::Arc<std::sync::Mutex<Vec<HotkeyBinding>>>,
    profiles: std::sync::Arc<std::sync::Mutex<Vec<(String, String, bool)>>>,
    tray_state: std::sync::Arc<std::sync::Mutex<TrayDisplayState>>,
}

#[derive(Clone, Default)]
struct TrayDisplayState {
    volume_pct: u8,
    muted: bool,
    device_name: String,
    startup_enabled: bool,
    dark_mode: bool,
}

impl TrayHandle {
    pub fn update_status(
        &self,
        volume: f32,
        muted: bool,
        device_name: &str,
        startup_enabled: bool,
        dark_mode: bool,
    ) {
        let pct = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        if let Ok(mut g) = self.tray_state.lock() {
            g.volume_pct = pct;
            g.muted = muted;
            g.device_name = device_name.to_string();
            g.startup_enabled = startup_enabled;
            g.dark_mode = dark_mode;
        }
        let h = self.hwnd.load(Ordering::Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut c_void),
                    WM_APP_UPDATE_TRAY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn update_profiles(&self, profiles: &[AudioProfile], active_id: Option<&str>) {
        if let Ok(mut g) = self.profiles.lock() {
            *g = profiles
                .iter()
                .map(|p| {
                    (
                        p.id.clone(),
                        p.name.clone(),
                        active_id == Some(p.id.as_str()),
                    )
                })
                .collect();
        }
    }

    pub fn update_hotkeys(&self, hotkeys: Vec<HotkeyBinding>, wheel_enabled: bool) {
        WHEEL_HOOK_ENABLED.store(wheel_enabled, Ordering::Relaxed);
        if let Ok(mut g) = self.hotkeys.lock() {
            *g = hotkeys;
        }
        let h = self.hwnd.load(Ordering::Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut c_void),
                    WM_APP_RELOAD_HOTKEYS,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn shutdown(&self) {
        let h = self.hwnd.load(Ordering::Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut c_void), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct TrayThreadState {
    hwnd: HWND,
    tx: Sender<TrayEvent>,
    wm_taskbar_created: u32,
    current_icon: HICON,
    registered_ids: Vec<(i32, String)>,
    hotkeys: std::sync::Arc<std::sync::Mutex<Vec<HotkeyBinding>>>,
    profiles: std::sync::Arc<std::sync::Mutex<Vec<(String, String, bool)>>>,
    display: std::sync::Arc<std::sync::Mutex<TrayDisplayState>>,
}

pub fn start_tray_thread(
    tx: Sender<TrayEvent>,
    initial_hotkeys: Vec<HotkeyBinding>,
    wheel_enabled: bool,
) -> (TrayHandle, JoinHandle<()>) {
    let _ = WHEEL_EVENT_TX.set(tx.clone());
    WHEEL_HOOK_ENABLED.store(wheel_enabled, Ordering::Relaxed);

    let hwnd_arc = std::sync::Arc::new(AtomicIsize::new(0));
    let hotkeys_arc = std::sync::Arc::new(std::sync::Mutex::new(initial_hotkeys));
    let profiles_arc = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let display_arc = std::sync::Arc::new(std::sync::Mutex::new(TrayDisplayState {
        volume_pct: 50,
        muted: false,
        device_name: "Smart Audio Manager".to_string(),
        startup_enabled: is_startup_enabled(),
        dark_mode: is_system_dark_mode(),
    }));

    let handle = TrayHandle {
        hwnd: hwnd_arc.clone(),
        hotkeys: hotkeys_arc.clone(),
        profiles: profiles_arc.clone(),
        tray_state: display_arc.clone(),
    };

    let join = thread::Builder::new()
        .name("win32-tray-host".to_string())
        .spawn(move || {
            run_tray_loop(tx, hwnd_arc, hotkeys_arc, profiles_arc, display_arc);
        })
        .expect("Failed to spawn Win32 tray thread");

    (handle, join)
}

fn run_tray_loop(
    tx: Sender<TrayEvent>,
    hwnd_arc: std::sync::Arc<AtomicIsize>,
    hotkeys: std::sync::Arc<std::sync::Mutex<Vec<HotkeyBinding>>>,
    profiles: std::sync::Arc<std::sync::Mutex<Vec<(String, String, bool)>>>,
    display: std::sync::Arc<std::sync::Mutex<TrayDisplayState>>,
) {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(TRAY_HOST_CLASS);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let wm_tb = RegisterWindowMessageW(PCWSTR(to_wide("TaskbarCreated").as_ptr()));
        let mut state = Box::new(TrayThreadState {
            hwnd: HWND::default(),
            tx,
            wm_taskbar_created: wm_tb,
            current_icon: HICON::default(),
            registered_ids: Vec::new(),
            hotkeys,
            profiles,
            display,
        });
        let state_ptr = &mut *state as *mut TrayThreadState as *mut c_void;

        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(to_wide("Smart Audio Manager Tray").as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            Some(state_ptr),
        )
        .unwrap_or_default();

        if hwnd.0.is_null() {
            return;
        }
        state.hwnd = hwnd;
        hwnd_arc.store(hwnd.0 as isize, Ordering::Relaxed);
        TRAY_HWND_GLOBAL.store(hwnd.0 as isize, Ordering::Relaxed);

        state.add_tray_icon();
        state.reload_hotkeys();

        // Low-level mouse hook: ignores everything except WM_MOUSEWHEEL over our tray icon rect
        let hook: HHOOK = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_wheel_tray_hook), hinst, 0)
            .unwrap_or_default();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !hook.is_invalid() {
            let _ = UnhookWindowsHookEx(hook);
        }
        state.unregister_hotkeys();
        state.remove_tray_icon();
        TRAY_HWND_GLOBAL.store(0, Ordering::Relaxed);
        hwnd_arc.store(0, Ordering::Relaxed);
        let _ = DestroyWindow(hwnd);
    }
}

impl TrayThreadState {
    unsafe fn add_tray_icon(&mut self) {
        self.remove_tray_icon();
        let disp = self.display.lock().map(|g| g.clone()).unwrap_or_default();
        let icon = create_speaker_icon(disp.volume_pct, disp.muted, disp.dark_mode);
        self.current_icon = icon;
        let tip = format_tooltip(&disp);
        let mut nid = build_nid(self.hwnd, icon, &tip);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
    }

    unsafe fn update_tray_icon(&mut self) {
        let disp = self.display.lock().map(|g| g.clone()).unwrap_or_default();
        let new_icon = create_speaker_icon(disp.volume_pct, disp.muted, disp.dark_mode);
        let tip = format_tooltip(&disp);
        let mut nid = build_nid(self.hwnd, new_icon, &tip);
        nid.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        if !self.current_icon.is_invalid() {
            let _ = DestroyIcon(self.current_icon);
        }
        self.current_icon = new_icon;
    }

    unsafe fn remove_tray_icon(&mut self) {
        let nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if !self.current_icon.is_invalid() {
            let _ = DestroyIcon(self.current_icon);
            self.current_icon = HICON::default();
        }
    }

    unsafe fn unregister_hotkeys(&mut self) {
        for (id, _) in self.registered_ids.drain(..) {
            let _ = UnregisterHotKey(self.hwnd, id);
        }
    }

    unsafe fn reload_hotkeys(&mut self) {
        self.unregister_hotkeys();
        let list = self.hotkeys.lock().map(|g| g.clone()).unwrap_or_default();
        for (idx, hk) in list.iter().enumerate() {
            if !hk.enabled {
                continue;
            }
            if let Some((mods, vk)) = parse_hotkey_combo(&hk.combo) {
                let id = 100 + idx as i32;
                if RegisterHotKey(self.hwnd, id, mods | MOD_NOREPEAT, vk).is_ok() {
                    self.registered_ids.push((id, hk.id.clone()));
                }
            }
        }
    }

    unsafe fn show_context_menu(&self) {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let disp = self.display.lock().map(|g| g.clone()).unwrap_or_default();
        let profs = self.profiles.lock().map(|g| g.clone()).unwrap_or_default();

        let _ = AppendMenuW(
            menu,
            MF_STRING,
            1,
            PCWSTR(to_wide("Open Audio Mixer").as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            2,
            PCWSTR(to_wide("Settings & Automation...").as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let mute_lbl = if disp.muted {
            "Unmute Master Output"
        } else {
            "Mute Master Output"
        };
        let _ = AppendMenuW(menu, MF_STRING, 3, PCWSTR(to_wide(mute_lbl).as_ptr()));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            4,
            PCWSTR(to_wide("Mute / Unmute Microphone").as_ptr()),
        );

        if !profs.is_empty() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            for (idx, (_, name, active)) in profs.iter().enumerate().take(12) {
                let flags = if *active {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let label = format!("Profile: {name}");
                let _ = AppendMenuW(menu, flags, 100 + idx, PCWSTR(to_wide(&label).as_ptr()));
            }
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let start_flags = if disp.startup_enabled {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(
            menu,
            start_flags,
            5,
            PCWSTR(to_wide("Run at Windows Startup").as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, 6, PCWSTR(to_wide("Exit").as_ptr()));
        let _ = SetMenuDefaultItem(menu, 1, 0);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(self.hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            self.hwnd,
            None,
        )
        .0 as usize;
        let _ = PostMessageW(self.hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        match cmd {
            1 => {
                let _ = self.tx.send(TrayEvent::ToggleMixer);
            }
            2 => {
                let _ = self.tx.send(TrayEvent::OpenSettings);
            }
            3 => {
                let _ = self.tx.send(TrayEvent::ToggleMasterMute);
            }
            4 => {
                let _ = self.tx.send(TrayEvent::ToggleMicMute);
            }
            5 => {
                let _ = self.tx.send(TrayEvent::ToggleStartup);
            }
            6 => {
                let _ = self.tx.send(TrayEvent::Exit);
            }
            n if (100..200).contains(&n) => {
                if let Some((pid, _, _)) = profs.get(n - 100) {
                    let _ = self.tx.send(TrayEvent::ApplyProfile(pid.clone()));
                }
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lp.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return LRESULT(1);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayThreadState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let state = &mut *ptr;

    if state.wm_taskbar_created != 0 && msg == state.wm_taskbar_created {
        state.add_tray_icon();
        return LRESULT(0);
    }

    match msg {
        WM_APP_TRAY => {
            let ev = (lp.0 & 0xFFFF) as u32;
            if ev == NIN_SELECT || ev == NIN_KEYSELECT {
                let _ = state.tx.send(TrayEvent::ToggleMixer);
            } else if ev == WM_CONTEXTMENU {
                state.show_context_menu();
            }
            LRESULT(0)
        }
        WM_APP_SHOW_MIXER => {
            let _ = state.tx.send(TrayEvent::ToggleMixer);
            LRESULT(0)
        }
        WM_APP_UPDATE_TRAY => {
            state.update_tray_icon();
            LRESULT(0)
        }
        WM_APP_RELOAD_HOTKEYS => {
            state.reload_hotkeys();
            LRESULT(0)
        }
        WM_APP_QUIT => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        0x0312 /* WM_HOTKEY */ => {
            let id = wp.0 as i32;
            if let Some((_, hk_id)) = state.registered_ids.iter().find(|(rid, _)| *rid == id) {
                let _ = state.tx.send(TrayEvent::HotkeyTriggered(hk_id.clone()));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn mouse_wheel_tray_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && wparam.0 as u32 == WM_MOUSEWHEEL && WHEEL_HOOK_ENABLED.load(Ordering::Relaxed) {
        let tray_hwnd_raw = TRAY_HWND_GLOBAL.load(Ordering::Relaxed);
        if tray_hwnd_raw != 0 {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let nid_id = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: HWND(tray_hwnd_raw as *mut c_void),
                uID: TRAY_UID,
                guidItem: windows::core::GUID::zeroed(),
            };
            if let Ok(rect) = Shell_NotifyIconGetRect(&nid_id) {
                let pad = 8;
                let inside = info.pt.x >= rect.left - pad
                    && info.pt.x <= rect.right + pad
                    && info.pt.y >= rect.top - pad
                    && info.pt.y <= rect.bottom + pad;
                if inside {
                    let wheel_delta = ((info.mouseData >> 16) & 0xFFFF) as i16;
                    let step = if wheel_delta > 0 { 1 } else { -1 };
                    if let Some(tx) = WHEEL_EVENT_TX.get() {
                        let _ = tx.send(TrayEvent::WheelVolumeDelta(step));
                    }
                    return LRESULT(1); // Consume wheel scroll over our tray icon
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub fn get_tray_icon_rect() -> Option<RECT> {
    let h = TRAY_HWND_GLOBAL.load(Ordering::Relaxed);
    if h == 0 {
        return None;
    }
    unsafe {
        let nid_id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: HWND(h as *mut c_void),
            uID: TRAY_UID,
            guidItem: windows::core::GUID::zeroed(),
        };
        Shell_NotifyIconGetRect(&nid_id).ok()
    }
}

// ==================== SYSTEM THEME, STARTUP, FILE DIALOGS & UTILITIES ====================

pub fn is_system_dark_mode() -> bool {
    unsafe {
        let mut hkey = Default::default();
        let sub = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return true;
        }
        let val_name = to_wide("AppsUseLightTheme");
        let mut data: u32 = 0;
        let mut data_len: u32 = 4;
        let mut ty = REG_DWORD;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if ok {
            data == 0
        } else {
            true
        }
    }
}

pub fn resolve_is_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => is_system_dark_mode(),
    }
}

pub fn is_startup_enabled() -> bool {
    unsafe {
        let mut hkey = Default::default();
        let sub = to_wide(RUN_REG_KEY);
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let val = to_wide(RUN_VALUE_NAME);
        let mut sz = 0u32;
        let exists =
            RegQueryValueExW(hkey, PCWSTR(val.as_ptr()), None, None, None, Some(&mut sz)).is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

pub fn set_startup_enabled(enable: bool) -> bool {
    unsafe {
        let mut hkey = Default::default();
        let sub = to_wide(RUN_REG_KEY);
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let val = to_wide(RUN_VALUE_NAME);
        let ok = if enable {
            let exe = std::env::current_exe()
                .ok()
                .map(|p| format!("\"{}\"", p.display()))
                .unwrap_or_default();
            let wide_exe = to_wide(&exe);
            let bytes =
                std::slice::from_raw_parts(wide_exe.as_ptr() as *const u8, wide_exe.len() * 2);
            RegSetValueExW(hkey, PCWSTR(val.as_ptr()), 0, REG_SZ, Some(bytes)).is_ok()
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val.as_ptr()));
            true
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub fn show_save_json_dialog(default_name: &str) -> Option<PathBuf> {
    let mut buf = [0u16; 512];
    for (i, ch) in default_name.encode_utf16().enumerate() {
        if i < buf.len() - 1 {
            buf[i] = ch;
        }
    }
    let filter: Vec<u16> = "Smart Audio Config (*.json)\0*.json\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let def_ext = to_wide("json");
    unsafe {
        let mut ofn = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            lpstrDefExt: PCWSTR(def_ext.as_ptr()),
            Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
            ..Default::default()
        };
        if GetSaveFileNameW(&mut ofn).as_bool() {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
        } else {
            None
        }
    }
}

pub fn show_open_json_dialog() -> Option<PathBuf> {
    let mut buf = [0u16; 512];
    let filter: Vec<u16> = "Smart Audio Config (*.json)\0*.json\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    unsafe {
        let mut ofn = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST,
            ..Default::default()
        };
        if GetOpenFileNameW(&mut ofn).as_bool() {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
        } else {
            None
        }
    }
}

pub fn parse_hotkey_combo(combo: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut key: Option<u32> = None;

    for raw in combo.split('+') {
        let tok = raw.trim().to_uppercase();
        match tok.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" | "SUPER" => mods |= MOD_WIN,
            "UP" => key = Some(VK_UP.0 as u32),
            "DOWN" => key = Some(VK_DOWN.0 as u32),
            "LEFT" => key = Some(VK_LEFT.0 as u32),
            "RIGHT" => key = Some(VK_RIGHT.0 as u32),
            "SPACE" => key = Some(VK_SPACE.0 as u32),
            "HOME" => key = Some(VK_HOME.0 as u32),
            "END" => key = Some(VK_END.0 as u32),
            "PGUP" | "PAGEUP" => key = Some(VK_PRIOR.0 as u32),
            "PGDN" | "PAGEDOWN" => key = Some(VK_NEXT.0 as u32),
            s if s.starts_with('F') && s.len() <= 3 => {
                if let Ok(n) = s[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        key = Some(VK_F1.0 as u32 + (n - 1));
                    }
                }
            }
            s if s.len() == 1 => {
                let b = s.as_bytes()[0];
                if b.is_ascii_alphanumeric() {
                    key = Some(b as u32);
                }
            }
            _ => {}
        }
    }

    key.map(|vk| (mods, vk))
}

fn format_tooltip(disp: &TrayDisplayState) -> String {
    let state = if disp.muted {
        "Muted".to_string()
    } else {
        format!("{}%", disp.volume_pct)
    };
    let dev = if disp.device_name.is_empty() {
        "Default Output"
    } else {
        disp.device_name.as_str()
    };
    format!("Smart Audio Manager — {state}\n{dev}")
}

fn build_nid(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    for (i, ch) in tip.encode_utf16().take(127).enumerate() {
        nid.szTip[i] = ch;
    }
    nid
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Generates a crisp 32x32 native ARGB speaker icon reflecting live volume level & mute state.
unsafe fn create_speaker_icon(volume_pct: u8, muted: bool, dark_taskbar: bool) -> HICON {
    let sz = 32i32;
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = sz;
    bmi.bmiHeader.biHeight = -sz;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;

    let dc = GetDC(None);
    let mut bits: *mut c_void = ptr::null_mut();
    let color_bmp: HBITMAP =
        CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
    let _ = ReleaseDC(None, dc);
    if color_bmp.is_invalid() || bits.is_null() {
        return HICON::default();
    }

    let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (sz * sz) as usize);
    pixels.fill(0x0000_0000);

    let fg: u32 = if dark_taskbar {
        0xFF_F3F5FA
    } else {
        0xFF_1E222B
    };
    let accent: u32 = if muted { 0xFF_F87171 } else { 0xFF_60A5FA };

    let mut set_px = |x: i32, y: i32, c: u32| {
        if (0..sz).contains(&x) && (0..sz).contains(&y) {
            pixels[(y * sz + x) as usize] = c;
        }
    };

    // Speaker body box
    for y in 11..=20 {
        for x in 4..=9 {
            set_px(x, y, fg);
        }
    }
    // Speaker cone
    for i in 0..=6 {
        let x = 10 + i;
        let top = (11 - i).max(5);
        let bot = (20 + i).min(26);
        for y in top..=bot {
            set_px(x, y, fg);
        }
    }

    if muted || volume_pct == 0 {
        // Crisp red X
        for i in 0..=8 {
            set_px(20 + i, 12 + i, accent);
            set_px(21 + i, 12 + i, accent);
            set_px(28 - i, 12 + i, accent);
            set_px(29 - i, 12 + i, accent);
        }
    } else {
        let bars = if volume_pct >= 66 {
            3
        } else if volume_pct >= 33 {
            2
        } else {
            1
        };
        let cx = 16.0f32;
        let cy = 15.5f32;
        for y in 4..28 {
            for x in 19..31 {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let angle_ok = dy.abs() <= dx * 0.95;
                if !angle_ok {
                    continue;
                }
                let on_arc = (bars >= 1 && (dist - 5.2).abs() <= 1.1)
                    || (bars >= 2 && (dist - 8.8).abs() <= 1.1)
                    || (bars >= 3 && (dist - 12.2).abs() <= 1.1);
                if on_arc {
                    set_px(x, y, accent);
                }
            }
        }
    }

    let mask_bmp = CreateBitmap(sz, sz, 1, 1, None);
    let ii = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let hicon = CreateIconIndirect(&ii).unwrap_or_default();
    let _ = DeleteObject(color_bmp);
    let _ = DeleteObject(mask_bmp);
    hicon
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hotkey_combos() {
        let (m, vk) = parse_hotkey_combo("Ctrl+Alt+A").unwrap();
        assert_eq!(m, MOD_CONTROL | MOD_ALT);
        assert_eq!(vk, b'A' as u32);

        let (m2, vk2) = parse_hotkey_combo("Ctrl+Shift+Up").unwrap();
        assert_eq!(m2, MOD_CONTROL | MOD_SHIFT);
        assert_eq!(vk2, VK_UP.0 as u32);

        let (_, f9) = parse_hotkey_combo("Alt+F9").unwrap();
        assert_eq!(f9, VK_F1.0 as u32 + 8);

        assert!(parse_hotkey_combo("Ctrl+Alt").is_none());
    }
}
