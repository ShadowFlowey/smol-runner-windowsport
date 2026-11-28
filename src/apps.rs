//! Реестр приложений и их постоянное хранилище.
//!
//! Всё лежит рядом с Alpine: `<install-dir>/apps.json` и
//! `<install-dir>/apps/<id>/`. Благодаря этому приложения и их данные
//! переживают переустановку rootfs.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    /// Имя файла иконки внутри папки приложения (опционально).
    pub icon: Option<String>,
    /// Дополнительные аргументы командной строки.
    pub args: String,
    /// Относительный путь к исполняемому файлу внутри squashfs-root.
    /// Если None — определяется автоматически при первом запуске.
    pub exec_rel: Option<String>,
}

pub fn registry_path(install_dir: &Path) -> PathBuf {
    install_dir.join("apps.json")
}

pub fn apps_root(install_dir: &Path) -> PathBuf {
    install_dir.join("apps")
}

pub fn app_dir(install_dir: &Path, id: &str) -> PathBuf {
    apps_root(install_dir).join(id)
}

pub fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("app-{nanos}")
}

pub fn load(install_dir: &Path) -> Vec<AppEntry> {
    let path = registry_path(install_dir);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("не удалось прочитать {}: {e}", path.display());
            Vec::new()
        }),
        Err(_) => Vec::new(),
    }
}

pub fn save(install_dir: &Path, apps: &[AppEntry]) -> Result<()> {
    fs::create_dir_all(install_dir)?;
    let text = serde_json::to_string_pretty(apps).context("сериализация реестра")?;
    fs::write(registry_path(install_dir), text).context("запись apps.json")?;
    Ok(())
}

/// Создаёт папку приложения и копирует туда AppImage.
pub fn create(
    install_dir: &Path,
    name: String,
    icon: Option<&Path>,
    appimage: &Path,
    args: String,
) -> Result<AppEntry> {
    let id = new_id();
    let dir = app_dir(install_dir, &id);
    fs::create_dir_all(&dir).with_context(|| format!("создание {}", dir.display()))?;

    let image_name = appimage
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app.AppImage".to_string());
    fs::copy(appimage, dir.join(&image_name))?;
    // Каноническое имя упрощает монтирование и не зависит от языка имени файла.
    if image_name != "appimage" {
        fs::rename(dir.join(&image_name), dir.join("appimage"))?;
    }
    #[cfg(unix)]
    fs::set_permissions(dir.join("appimage"), fs::Permissions::from_mode(0o755))?;

    let icon_name = match icon {
        Some(path) => {
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("png");
            let name = format!("icon.{ext}");
            fs::copy(path, dir.join(&name))?;
            Some(name)
        }
        None => None,
    };

    Ok(AppEntry {
        id,
        name,
        icon: icon_name,
        args,
        exec_rel: None,
    })
}

/// Обновить файлы существующего приложения (при редактировании).
pub fn update_files(
    install_dir: &Path,
    entry: &mut AppEntry,
    appimage: Option<&Path>,
    icon: Option<&Path>,
) -> Result<()> {
    let dir = app_dir(install_dir, &entry.id);
    fs::create_dir_all(&dir)?;

    if let Some(source) = appimage {
        let target = dir.join("appimage");
        fs::copy(source, &target)?;
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        // Распакованная копия больше не соответствует новому образу.
        let squash = dir.join("squashfs-root");
        if squash.exists() {
            fs::remove_dir_all(&squash)?;
        }
        entry.exec_rel = None;
    }
    if let Some(source) = icon {
        let ext = source.extension().and_then(|s| s.to_str()).unwrap_or("png");
        let name = format!("icon.{ext}");
        fs::copy(source, dir.join(&name))?;
        entry.icon = Some(name);
    }
    Ok(())
}

/// Удаляет файлы приложения вместе с его данными.
pub fn remove(install_dir: &Path, id: &str) -> Result<()> {
    let dir = app_dir(install_dir, id);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

pub fn icon_path(install_dir: &Path, entry: &AppEntry) -> Option<PathBuf> {
    entry
        .icon
        .as_ref()
        .map(|name| app_dir(install_dir, &entry.id).join(name))
}

pub fn appimage_path(install_dir: &Path, entry: &AppEntry) -> PathBuf {
    app_dir(install_dir, &entry.id).join("appimage")
}
