//! User settings (`settings.json` in the config directory). Missing file or fields mean the defaults.

use serde::Deserialize;
use std::path::Path;

#[derive(Deserialize)]
pub struct Settings {
    /// The Space the window works in (`None`: General).
    #[serde(default)]
    pub active_space: Option<u64>,
    /// Show what is in every Space, not only General and the Space in use.
    #[serde(default)]
    pub view_all: bool,
    /// `"terminal"` (pastels on your terminal's own background, the default) or `"classic"` (fixed colours).
    #[serde(default = "terminal")]
    pub theme: String,
    /// The one-time change "servers that were on `ask` let plain reads through" has been done (2026-11-06).
    #[serde(default)]
    pub reads_default_applied: bool,
    /// Minutes the vault stays unlocked without being used (default 4 hours).
    #[serde(default = "four_hours")]
    pub vault_minutes: u64,
    /// "Allow all" was on when oso last ran: it stays on (it is a choice, not a mood of this run).
    #[serde(default)]
    pub allow_all: bool,
    /// "Allow all, production too" (its own button): production hosts and clusters are allowed without asking as well.
    #[serde(default)]
    pub allow_prod: bool,
}

fn four_hours() -> u64 {
    240
}

fn terminal() -> String {
    "terminal".into()
}

impl Default for Settings {
    fn default() -> Self {
        Settings { theme: terminal(), active_space: None, view_all: false, reads_default_applied: false, vault_minutes: four_hours(), allow_all: false, allow_prod: false }
    }
}

impl Settings {
    pub fn load() -> Self {
        Self::load_from(&crate::store::Store::config_dir())
    }

    pub fn load_from(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join("settings.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
}

/// Remembers one setting of `settings.json` in `dir`, keeping the rest of the file.
pub fn save_key_in(dir: &Path, key: &str, value: serde_json::Value) {
    let path = dir.join("settings.json");
    let mut file = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    file[key] = value;
    if let Ok(text) = serde_json::to_string_pretty(&file) {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(path, text);
    }
}

/// Remembers the theme, keeping the rest of the file.
pub fn save_theme(theme: &str) {
    let path = crate::store::Store::config_dir().join("settings.json");
    let mut value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    value["theme"] = serde_json::Value::String(theme.into());
    if let Ok(text) = serde_json::to_string_pretty(&value) {
        let _ = std::fs::write(path, text);
    }
}
