//! Проверка GitHub releases и установка обновления без ручных действий.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[cfg(windows)]
use std::{fs, path::PathBuf};

use crate::event::UiEvent;
use crate::settings::UPDATE_INTERVAL_SECS;
use std::sync::mpsc::Sender;

const API: &str =
    "https://api.github.com/repos/ShadowFlowey/smol-runner-windowsport/releases/latest";

#[cfg(windows)]
const UPDATE_SCRIPT: &str = include_str!("../assets/update-windows.ps1");

static ETAG: Mutex<Option<String>> = Mutex::new(None);
static BACKOFF: Mutex<Option<Instant>> = Mutex::new(None);
static CHECKING: AtomicBool = AtomicBool::new(false);
static ERROR_LOG: Mutex<Option<(String, Instant)>> = Mutex::new(None);

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub asset_url: String,
}

fn user_agent() -> String {
    format!("alpine-launcher/{}", env!("CARGO_PKG_VERSION"))
}

/// Сравнивает версии численно: "0.2" == "0.2.0", "0.10" > "0.9".
pub fn is_newer(remote: &str, current: &str) -> bool {
    fn parts(text: &str) -> Vec<u64> {
        let trimmed = text.trim().trim_start_matches(['v', 'V']);
        let digits: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        digits
            .split('.')
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    }
    let a = parts(remote);
    let b = parts(current);
    for i in 0..a.len().max(b.len()) {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        if x != y {
            return x > y;
        }
    }
    false
}

fn backoff(duration: Duration) {
    *BACKOFF.lock().unwrap() = Some(Instant::now() + duration);
}

/// Проверяет последний релиз. Возвращает `None`, если обновления нет,
/// проверка уже идёт или API временно недоступен.
pub fn check(skip_version: Option<&str>) -> Result<Option<Release>> {
    if CHECKING.swap(true, Ordering::SeqCst) {
        return Ok(None);
    }
    let result = check_inner(skip_version);
    CHECKING.store(false, Ordering::SeqCst);
    result
}

fn check_inner(skip_version: Option<&str>) -> Result<Option<Release>> {
    if let Some(until) = *BACKOFF.lock().unwrap() {
        if Instant::now() < until {
            return Ok(None);
        }
    }

    let etag = ETAG.lock().unwrap().clone();
    let mut request = ureq::get(API)
        .set("User-Agent", &user_agent())
        .set("Accept", "application/vnd.github+json");
    if let Some(tag) = etag.as_deref() {
        request = request.set("If-None-Match", tag);
    }

    let response = match request.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(304, _)) => return Ok(None),
        Err(ureq::Error::Status(code, _)) if code == 403 || code == 429 => {
            // Не спамим GitHub API; через 5 минут повторим.
            backoff(Duration::from_secs(300));
            return Ok(None);
        }
        Err(e) => {
            backoff(Duration::from_secs(60));
            return Err(e.into());
        }
    };
    if let Some(tag) = response.header("ETag") {
        *ETAG.lock().unwrap() = Some(tag.to_string());
    }
    let body = match response.into_string() {
        Ok(body) => body,
        Err(e) => {
            backoff(Duration::from_secs(300));
            return Err(e).context("чтение ответа GitHub");
        }
    };
    let json: serde_json::Value = match serde_json::from_str(&body) {
        Ok(json) => json,
        Err(e) => {
            backoff(Duration::from_secs(300));
            return Err(e).context("разбор ответа GitHub");
        }
    };
    let tag = json["tag_name"].as_str().unwrap_or_default().to_string();
    if tag.is_empty() || !is_newer(&tag, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    if skip_version.is_some_and(|v| v == tag) {
        return Ok(None);
    }

    let assets = json["assets"].as_array().context("нет списка assets")?;
    let asset = assets
        .iter()
        .find(|a| a["name"].as_str() == Some("alpine-launcher.zip"))
        .or_else(|| {
            assets
                .iter()
                .find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(".zip")))
        })
        .context("в релизе нет ZIP-архива")?;
    let url = asset["browser_download_url"]
        .as_str()
        .context("нет ссылки на архив")?
        .to_string();

    Ok(Some(Release {
        version: tag,
        notes: json["body"].as_str().unwrap_or_default().to_string(),
        asset_url: url,
    }))
}

/// Скачивает архив обновления в папку установки.
pub fn download(url: &str, dest: &Path, tx: &Sender<UiEvent>) -> Result<()> {
    let response = ureq::get(url).set("User-Agent", &user_agent()).call()?;
    let total: f64 = response
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    let mut reader = response.into_reader();
    let mut file = File::create(dest)?;
    let mut buf = [0u8; 128 * 1024];
    let mut read: usize = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        read += n;
        if total > 0.0 {
            let _ = tx.send(UiEvent::Progress(read as f64 / total));
        }
    }
    if read == 0 {
        bail!("архив обновления пуст");
    }
    Ok(())
}

/// Папка установки: родитель `bin/`.
#[cfg(windows)]
pub fn install_root() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let root = exe
        .parent()
        .and_then(|p| p.parent())
        .context("не найден корень установки")?;
    Ok(root.to_path_buf())
}

/// Запускает PowerShell-хелпер, который дождётся выхода лаунчера, заменит
/// файлы и откроет обновлённую версию.
#[cfg(windows)]
pub fn install(zip: &Path, tx: &Sender<UiEvent>) -> Result<()> {
    let root = install_root()?;
    let script = std::env::temp_dir().join("alpine-launcher-update.ps1");
    fs::write(&script, UPDATE_SCRIPT)?;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg(&root)
        .arg(zip)
        .arg(std::process::id().to_string())
        .spawn()
        .context("не удалось запустить установщик обновления")?;
    let _ = status;
    let _ = tx.send(UiEvent::Log(format!(
        "Установщик обновления запущен, архив: {}",
        zip.display()
    )));
    Ok(())
}

/// Проверка по таймеру в фоновом потоке.
pub fn check_async(tx: Sender<UiEvent>, skip_version: Option<String>) {
    std::thread::spawn(move || match check(skip_version.as_deref()) {
        Ok(Some(release)) => {
            let _ = tx.send(UiEvent::UpdateAvailable {
                version: release.version,
                notes: release.notes,
                url: release.asset_url,
            });
        }
        Ok(None) => {}
        Err(e) => {
            let text = format!("Проверка обновлений: {e}");
            let now = Instant::now();
            let mut guard = ERROR_LOG.lock().unwrap();
            let fresh = guard
                .as_ref()
                .map(|(old, at)| old != &text || now.duration_since(*at) > Duration::from_secs(300))
                .unwrap_or(true);
            if fresh {
                *guard = Some((text.clone(), now));
                drop(guard);
                let _ = tx.send(UiEvent::Log(text));
            }
        }
    });
}

/// Пауза между проверками (для документации и тестов).
pub const fn interval() -> Duration {
    Duration::from_secs(UPDATE_INTERVAL_SECS)
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn version_comparison() {
        assert!(!is_newer("0.1", "0.2.0"));
        assert!(!is_newer("0.2", "0.2.0"));
        assert!(is_newer("0.3", "0.2.0"));
        assert!(is_newer("v0.2.1", "0.2.0"));
        assert!(is_newer("0.10", "0.9"));
    }
}
