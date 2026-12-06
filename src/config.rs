use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppVolumePref {
    pub volume: f32,
    pub muted: bool,
    #[serde(default)]
    pub balance: f32, // -1.0 (left) .. 0.0 (center) .. +1.0 (right)
    #[serde(default)]
    pub preferred_device_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioProfile {
    pub id: String,
    pub name: String,
    pub built_in: bool,
    pub master_volume: Option<f32>,
    pub master_muted: Option<bool>,
    pub mic_volume: Option<f32>,
    pub mic_muted: Option<bool>,
    pub output_device_id: Option<String>,
    pub input_device_id: Option<String>,
    #[serde(default)]
    pub app_volumes: HashMap<String, f32>,
    #[serde(default)]
    pub app_mutes: HashMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleTrigger {
    AppLaunched { process_name: String },
    AppClosed { process_name: String },
    DeviceConnected { device_match: String },
    DeviceDisconnected { device_match: String },
    TimeOfDay { hour: u8, minute: u8 },
    AudioSessionCreated { process_name: String },
    CommunicationStarted,
    CommunicationEnded,
}

impl RuleTrigger {
    pub fn label(&self) -> String {
        match self {
            Self::AppLaunched { process_name } => format!("When app launches: {process_name}"),
            Self::AppClosed { process_name } => format!("When app closes: {process_name}"),
            Self::DeviceConnected { device_match } => {
                format!("When device connects: {device_match}")
            }
            Self::DeviceDisconnected { device_match } => {
                format!("When device disconnects: {device_match}")
            }
            Self::TimeOfDay { hour, minute } => format!("Daily at {:02}:{:02}", hour, minute),
            Self::AudioSessionCreated { process_name } => {
                format!("When audio starts: {process_name}")
            }
            Self::CommunicationStarted => "When communication call starts".to_string(),
            Self::CommunicationEnded => "When communication call ends".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleAction {
    SetMasterVolume { volume: f32 },
    MuteApp { process_name: String, muted: bool },
    SetAppVolume { process_name: String, volume: f32 },
    SwitchOutputDevice { device_match: String },
    SwitchInputDevice { device_match: String },
    ApplyProfile { profile_id: String },
    RestorePrevious,
}

impl RuleAction {
    pub fn label(&self) -> String {
        match self {
            Self::SetMasterVolume { volume } => {
                format!("Set master volume to {}%", (volume * 100.0).round() as i32)
            }
            Self::MuteApp {
                process_name,
                muted,
            } => {
                if *muted {
                    format!("Mute app: {process_name}")
                } else {
                    format!("Unmute app: {process_name}")
                }
            }
            Self::SetAppVolume {
                process_name,
                volume,
            } => format!(
                "Set {process_name} volume to {}%",
                (volume * 100.0).round() as i32
            ),
            Self::SwitchOutputDevice { device_match } => {
                format!("Switch speaker to: {device_match}")
            }
            Self::SwitchInputDevice { device_match } => {
                format!("Switch microphone to: {device_match}")
            }
            Self::ApplyProfile { profile_id } => format!("Apply profile: {profile_id}"),
            Self::RestorePrevious => "Restore previous audio state".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutomationRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Higher priority wins if two rules match within the same evaluation cycle.
    pub priority: i32,
    /// Minimum seconds between repeated triggers of this rule.
    pub cooldown_secs: u64,
    pub trigger: RuleTrigger,
    pub action: RuleAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub id: String,
    pub label: String,
    /// Human-readable combo e.g. "Ctrl+Alt+A", "Ctrl+Alt+M", "Ctrl+Alt+Up", "Ctrl+Alt+Down"
    pub combo: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    pub theme: ThemeMode,
    pub start_with_windows: bool,
    pub remember_app_volumes: bool,
    pub tray_wheel_enabled: bool,
    pub tray_wheel_step: f32,
    pub auto_device_priority_enabled: bool,
    /// Ordered list of preferred output device IDs or name substrings (highest priority first).
    #[serde(default)]
    pub output_device_priority: Vec<String>,
    /// Ordered list of preferred input device IDs or name substrings (highest priority first).
    #[serde(default)]
    pub input_device_priority: Vec<String>,
    pub active_profile_id: Option<String>,
    /// Seconds to suppress conflicting automation after a manual user volume/device change.
    pub manual_override_cooldown_secs: u64,
    #[serde(default)]
    pub app_preferences: HashMap<String, AppVolumePref>,
    #[serde(default)]
    pub profiles: Vec<AudioProfile>,
    #[serde(default)]
    pub rules: Vec<AutomationRule>,
    #[serde(default)]
    pub hotkeys: Vec<HotkeyBinding>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            theme: ThemeMode::System,
            start_with_windows: false,
            remember_app_volumes: true,
            tray_wheel_enabled: true,
            tray_wheel_step: 0.04,
            auto_device_priority_enabled: false,
            output_device_priority: Vec::new(),
            input_device_priority: Vec::new(),
            active_profile_id: None,
            manual_override_cooldown_secs: 20,
            app_preferences: HashMap::new(),
            profiles: default_profiles(),
            rules: default_rules(),
            hotkeys: default_hotkeys(),
        }
    }
}

pub fn default_profiles() -> Vec<AudioProfile> {
    vec![
        AudioProfile {
            id: "gaming".to_string(),
            name: "Gaming".to_string(),
            built_in: true,
            master_volume: Some(0.85),
            master_muted: Some(false),
            mic_volume: Some(0.90),
            mic_muted: Some(false),
            output_device_id: None,
            input_device_id: None,
            app_volumes: HashMap::new(),
            app_mutes: HashMap::new(),
        },
        AudioProfile {
            id: "work".to_string(),
            name: "Work".to_string(),
            built_in: true,
            master_volume: Some(0.55),
            master_muted: Some(false),
            mic_volume: Some(0.85),
            mic_muted: Some(false),
            output_device_id: None,
            input_device_id: None,
            app_volumes: HashMap::new(),
            app_mutes: HashMap::new(),
        },
        AudioProfile {
            id: "night".to_string(),
            name: "Night".to_string(),
            built_in: true,
            master_volume: Some(0.22),
            master_muted: Some(false),
            mic_volume: Some(0.65),
            mic_muted: Some(true),
            output_device_id: None,
            input_device_id: None,
            app_volumes: HashMap::new(),
            app_mutes: HashMap::new(),
        },
        AudioProfile {
            id: "music".to_string(),
            name: "Music".to_string(),
            built_in: true,
            master_volume: Some(0.72),
            master_muted: Some(false),
            mic_volume: None,
            mic_muted: None,
            output_device_id: None,
            input_device_id: None,
            app_volumes: HashMap::new(),
            app_mutes: HashMap::new(),
        },
    ]
}

pub fn default_rules() -> Vec<AutomationRule> {
    vec![
        AutomationRule {
            id: "rule_night_quiet".to_string(),
            name: "Night Quiet Mode (23:00)".to_string(),
            enabled: false,
            priority: 10,
            cooldown_secs: 60,
            trigger: RuleTrigger::TimeOfDay {
                hour: 23,
                minute: 0,
            },
            action: RuleAction::ApplyProfile {
                profile_id: "night".to_string(),
            },
        },
        AutomationRule {
            id: "rule_comms_duck".to_string(),
            name: "Lower Volume During Calls".to_string(),
            enabled: false,
            priority: 20,
            cooldown_secs: 5,
            trigger: RuleTrigger::CommunicationStarted,
            action: RuleAction::SetMasterVolume { volume: 0.45 },
        },
        AutomationRule {
            id: "rule_comms_restore".to_string(),
            name: "Restore Volume After Calls".to_string(),
            enabled: false,
            priority: 20,
            cooldown_secs: 5,
            trigger: RuleTrigger::CommunicationEnded,
            action: RuleAction::RestorePrevious,
        },
    ]
}

pub fn default_hotkeys() -> Vec<HotkeyBinding> {
    vec![
        HotkeyBinding {
            id: "toggle_mixer".to_string(),
            label: "Toggle Mixer Popup".to_string(),
            combo: "Ctrl+Alt+A".to_string(),
            enabled: true,
        },
        HotkeyBinding {
            id: "toggle_master_mute".to_string(),
            label: "Mute / Unmute Master".to_string(),
            combo: "Ctrl+Alt+M".to_string(),
            enabled: true,
        },
        HotkeyBinding {
            id: "toggle_mic_mute".to_string(),
            label: "Mute / Unmute Microphone".to_string(),
            combo: "Ctrl+Alt+K".to_string(),
            enabled: true,
        },
        HotkeyBinding {
            id: "volume_up".to_string(),
            label: "Master Volume Up".to_string(),
            combo: "Ctrl+Alt+Up".to_string(),
            enabled: true,
        },
        HotkeyBinding {
            id: "volume_down".to_string(),
            label: "Master Volume Down".to_string(),
            combo: "Ctrl+Alt+Down".to_string(),
            enabled: true,
        },
        HotkeyBinding {
            id: "cycle_output".to_string(),
            label: "Switch Next Output Device".to_string(),
            combo: "Ctrl+Alt+S".to_string(),
            enabled: true,
        },
    ]
}

pub fn normalize_app_key(name_or_path: &str) -> String {
    let trimmed = name_or_path.trim();
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    base.to_lowercase()
}

pub fn resolve_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("smart_audio_config.json");
            if portable.exists() {
                return portable;
            }
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(local_app_data).join("SmartAudioManager");
        let _ = fs::create_dir_all(&dir);
        return dir.join("config.json");
    }
    PathBuf::from("smart_audio_config.json")
}

pub fn load_config(path: &Path) -> AppConfig {
    let Ok(raw) = fs::read_to_string(path) else {
        return AppConfig::default();
    };
    let mut cfg: AppConfig = serde_json::from_str(&raw).unwrap_or_default();
    cfg.ensure_integrity();
    cfg
}

pub fn save_config(path: &Path, cfg: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed creating config dir: {e}"))?;
        }
    }
    let json =
        serde_json::to_string_pretty(cfg).map_err(|e| format!("Failed serializing config: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|e| format!("Failed writing temp config: {e}"))?;
    fs::rename(&tmp, path).or_else(|_| {
        fs::write(path, json.as_bytes()).map_err(|e| format!("Failed saving config: {e}"))
    })?;
    Ok(())
}

pub fn export_config_to_file(path: &Path, cfg: &AppConfig) -> Result<(), String> {
    let json =
        serde_json::to_string_pretty(cfg).map_err(|e| format!("Failed serializing export: {e}"))?;
    fs::write(path, json.as_bytes()).map_err(|e| format!("Failed writing export file: {e}"))
}

pub fn import_config_from_file(path: &Path) -> Result<AppConfig, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("Failed reading import file: {e}"))?;
    let mut cfg: AppConfig =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid config JSON: {e}"))?;
    cfg.ensure_integrity();
    Ok(cfg)
}

impl AppConfig {
    pub fn ensure_integrity(&mut self) {
        self.tray_wheel_step = self.tray_wheel_step.clamp(0.01, 0.25);
        for def in default_profiles() {
            if !self.profiles.iter().any(|p| p.id == def.id) {
                self.profiles.push(def);
            }
        }
        for hk in default_hotkeys() {
            if !self.hotkeys.iter().any(|h| h.id == hk.id) {
                self.hotkeys.push(hk);
            }
        }
    }

    pub fn profile_by_id(&self, id: &str) -> Option<&AudioProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_roundtrip() {
        let cfg = AppConfig::default();
        let json = serde_json::to_string_pretty(&cfg).unwrap();
        let parsed: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.profiles.len(), 4);
        assert_eq!(parsed.hotkeys.len(), 6);
        assert_eq!(parsed.rules.len(), 3);
        assert!(parsed.remember_app_volumes);
    }

    #[test]
    fn test_normalize_app_key() {
        assert_eq!(
            normalize_app_key(r"C:\Program Files\Mozilla Firefox\Firefox.EXE"),
            "firefox.exe"
        );
        assert_eq!(normalize_app_key("  Spotify.exe "), "spotify.exe");
    }

    #[test]
    fn test_integrity_restores_missing_builtins() {
        let mut cfg = AppConfig::default();
        cfg.profiles.clear();
        cfg.tray_wheel_step = 5.0;
        cfg.ensure_integrity();
        assert_eq!(cfg.profiles.len(), 4);
        assert!((cfg.tray_wheel_step - 0.25).abs() < 1e-6);
    }
}
