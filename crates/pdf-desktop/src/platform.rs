use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::ai_font_synth::AiFontProviderConfig;
use crate::theme::ThemePreference;

#[derive(Debug, Clone, Default)]
pub struct AppAssetPaths {
    pub models_dir: Option<PathBuf>,
    pub fonts_dir: Option<PathBuf>,
}

fn check_asset_root(root: &Path, out: &mut AppAssetPaths) {
    if out.models_dir.is_none() {
        let m = root.join("models");
        if m.join("ch_PP-OCRv4_det_infer.onnx").exists() {
            out.models_dir = Some(m);
        }
    }
    if out.fonts_dir.is_none() {
        let f = root.join("fonts");
        if f.is_dir() {
            out.fonts_dir = Some(f);
        }
    }
}

pub fn resolve_app_assets() -> AppAssetPaths {
    let mut out = AppAssetPaths::default();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            // 1. Portable Windows directory (`<exe_dir>/assets/{models,fonts}`)
            check_asset_root(&exe_dir.join("assets"), &mut out);
            // 2. macOS `.app` bundle (`Contents/MacOS/../Resources/{models,fonts}`)
            if let Some(contents_dir) = exe_dir.parent() {
                check_asset_root(&contents_dir.join("Resources"), &mut out);
                check_asset_root(&contents_dir.join("Resources").join("assets"), &mut out);
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        check_asset_root(&cwd.join("assets"), &mut out);
    }

    let ws_assets = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("assets"));
    if let Some(ws) = ws_assets {
        check_asset_root(&ws, &mut out);
    }

    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentFileEntry {
    pub path: PathBuf,
    pub display_name: String,
    pub last_opened_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPreferences {
    pub recent_files: Vec<RecentFileEntry>,
    pub record_recent: bool,
    pub dismissed_first_open_hint: bool,
    pub show_thumbnails: bool,
    pub theme_name: String,
    pub ai_font_provider: AiFontProviderConfig,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            recent_files: Vec::new(),
            record_recent: true,
            dismissed_first_open_hint: false,
            show_thumbnails: true,
            theme_name: "system".to_string(),
            ai_font_provider: AiFontProviderConfig::default(),
        }
    }
}

impl UserPreferences {
    pub fn theme_preference(&self) -> ThemePreference {
        match self.theme_name.as_str() {
            "dark" => ThemePreference::Dark,
            "light" => ThemePreference::Light,
            _ => ThemePreference::System,
        }
    }

    pub fn set_theme_preference(&mut self, pref: ThemePreference) {
        self.theme_name = match pref {
            ThemePreference::System => "system",
            ThemePreference::Dark => "dark",
            ThemePreference::Light => "light",
        }
        .to_string();
    }

    pub fn record_opened_path(&mut self, path: &Path) {
        if !self.record_recent {
            return;
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("文档.pdf")
            .to_string();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.recent_files.retain(|r| r.path != path);
        self.recent_files.insert(
            0,
            RecentFileEntry {
                path: path.to_path_buf(),
                display_name: name,
                last_opened_unix: now,
            },
        );
        self.recent_files.truncate(8);
    }

    pub fn clear_recent(&mut self) {
        self.recent_files.clear();
    }
}

pub fn app_config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return Some(PathBuf::from(appdata).join("pdf-editor"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return Some(
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("pdf-editor"),
            );
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("pdf-editor"));
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".config").join("pdf-editor"))
}

pub fn load_user_preferences() -> UserPreferences {
    let Some(dir) = app_config_dir() else {
        return UserPreferences::default();
    };
    let file = dir.join("preferences.json");
    let Ok(raw) = fs::read_to_string(file) else {
        return UserPreferences::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn serialize_preferences_for_disk(
    prefs: &UserPreferences,
) -> Result<String, serde_json::Error> {
    let mut disk_copy = prefs.clone();
    if !disk_copy.ai_font_provider.persist_api_key {
        disk_copy.ai_font_provider.api_key.clear();
    }
    serde_json::to_string_pretty(&disk_copy)
}

pub fn save_user_preferences(prefs: &UserPreferences) {
    let Some(dir) = app_config_dir() else {
        return;
    };
    if fs::create_dir_all(&dir).is_ok() {
        let dest = dir.join("preferences.json");
        if let Ok(json) = serialize_preferences_for_disk(prefs) {
            if fs::write(&dest, json).is_ok() {
                // M9: Restrict preferences file permissions to owner read/write on Unix/macOS
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_font_synth::AiFontProviderKind;

    #[test]
    fn test_session_only_api_key_never_serialized_to_disk() {
        let mut prefs = UserPreferences::default();
        prefs.ai_font_provider.kind = AiFontProviderKind::GeminiApi;
        prefs.ai_font_provider.api_key = "AIza-SuperSecretSessionOnlyKey".into();
        prefs.ai_font_provider.persist_api_key = false;

        let disk_json = serialize_preferences_for_disk(&prefs).unwrap();
        assert!(
            !disk_json.contains("AIza-SuperSecretSessionOnlyKey"),
            "Session-only API key leaked into serialized preferences.json!"
        );
        assert_eq!(
            prefs.ai_font_provider.api_key,
            "AIza-SuperSecretSessionOnlyKey"
        );
        let reloaded: UserPreferences = serde_json::from_str(&disk_json).unwrap();
        assert!(reloaded.ai_font_provider.api_key.is_empty());
        assert_eq!(reloaded.ai_font_provider.kind, AiFontProviderKind::GeminiApi);
    }
}
