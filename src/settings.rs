//! Настройки лаунчера, сохраняемые рядом с реестром приложений.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Как часто проверять GitHub releases (секунды).
pub const UPDATE_INTERVAL_SECS: u64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub auto_update: bool,
    /// Версия, которую пользователь уже установил или пропустил: больше не
    /// предлагаем её повторно (полезно, если релиз распакован вручную).
    pub skipped_version: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_update: true,
            skipped_version: None,
        }
    }
}

fn path(install_dir: &Path) -> PathBuf {
    install_dir.join("settings.json")
}

pub fn load(install_dir: &Path) -> Settings {
    match fs::read_to_string(path(install_dir)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

pub fn save(install_dir: &Path, settings: &Settings) -> Result<()> {
    fs::create_dir_all(install_dir)?;
    let text = serde_json::to_string_pretty(settings).context("сериализация настроек")?;
    fs::write(path(install_dir), text).context("запись settings.json")?;
    Ok(())
}
