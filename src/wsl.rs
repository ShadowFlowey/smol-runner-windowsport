//! Windows ↔ WSL2 integration, including fully automatic first-run setup.

use anyhow::{bail, Context, Result};
use std::env;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;

use crate::config;
use crate::event::UiEvent;

/// The headless backend is a bash script, so no Rust/cargo is needed inside
/// WSL. It is compiled into the Windows executable and installed on first run.
pub const BACKEND_SCRIPT: &str = include_str!("../assets/backend.sh");
/// Статичный Linux-хелпер, передающий RFB через stdin/stdout wsl.exe.
pub const RFB_BRIDGE: &[u8] = include_bytes!("../assets/alpine-launcher-rfb-bridge");
const GLIBC_VERSION: &str = "2.44";
const GLIBC_TAG: &str = "2.44-amd64-r1";

/// The WSL launcher executable.
fn wsl() -> Command {
    Command::new("wsl.exe")
}

fn capture(mut command: Command, what: &str) -> Result<String> {
    let output = command
        .output()
        .with_context(|| format!("running {what} (is WSL2 installed?)"))?;
    if !output.status.success() {
        bail!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Home directory of the default WSL2 distribution.
pub fn home() -> Result<String> {
    let mut command = wsl();
    command.args(["-e", "sh", "-c", "printf '%s' \"$HOME\""]);
    capture(command, "wsl.exe sh").context("не удалось получить доступ к WSL2")
}

fn script_path() -> Result<String> {
    if let Ok(custom) = env::var(config::BACKEND_ENV) {
        if !custom.is_empty() {
            return Ok(custom);
        }
    }
    Ok(format!("{}/.local/bin/alpine-launcher-backend.sh", home()?))
}

/// IP of the WSL2 virtual network interface. Using it instead of localhost
/// avoids depending on `localhostForwarding` being enabled.
pub fn wsl_ip() -> Result<String> {
    let mut command = wsl();
    command.args([
        "-e",
        "sh",
        "-c",
        "ip -4 -o addr show scope global 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | head -1",
    ]);
    let ip = capture(command, "wsl.exe ip addr")?;
    if ip.is_empty() {
        bail!("не удалось определить IP-адрес WSL2");
    }
    Ok(ip)
}

/// Heavy Linux state (rootfs, unpacked AppImages, data) lives inside WSL2,
/// not under /mnt/c where unix permissions and symlinks do not work.
pub fn data_dir() -> Result<String> {
    Ok(format!("{}/.local/share/alpine-launcher", home()?))
}

/// Convert a Windows path into a path visible inside WSL2.
pub fn to_wsl_path(path: &Path) -> Result<String> {
    let mut command = wsl();
    command.args(["-e", "wslpath", "-u"]).arg(path);
    capture(command, "wsl.exe wslpath -u")
}

/// Pick a currently free TCP port on localhost.
pub fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("резервирование TCP-порта")?;
    Ok(listener.local_addr()?.port())
}

/// Spawn the backend inside WSL2 with stdout piped for the JSON protocol.
pub fn spawn_backend<I, S>(args: I) -> Result<Child>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let backend = script_path()?;
    let mut command = wsl();
    command.arg("-e").arg(backend);
    for arg in args {
        command.arg(arg.as_ref());
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("запуск бэкенда в WSL2")
}

/// Quick check used before launching a session; the full setup runs on startup.
pub fn check_backend() -> Result<()> {
    let path = script_path()?;
    let mut command = wsl();
    command.args(["-e", "sh", "-c", "test -x \"$1\"", "sh", &path]);
    let status = command
        .status()
        .with_context(|| "не удалось вызвать wsl.exe (установлен ли WSL2?)")?;
    if !status.success() {
        bail!("бэкенд WSL2 не установлен. Перезапустите лаунчер — он настроится сам.");
    }
    Ok(())
}

/// Write a file into the WSL2 filesystem through a pipe (no UNC paths needed).
fn write_to_wsl(path: &str, bytes: &[u8]) -> Result<()> {
    let mut child = Command::new("wsl.exe")
        .args([
            "-e",
            "sh",
            "-c",
            "mkdir -p \"$(dirname \"$1\")\" && cat > \"$1\" && chmod 755 \"$1\"",
            "sh",
            path,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("не удалось записать файл в WSL2")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bytes)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "не удалось записать {path}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn download_asset(url: &str) -> Result<Vec<u8>> {
    let response = ureq::get(url)
        .set("User-Agent", "Alpine-Launcher")
        .call()
        .with_context(|| format!("загрузка {url}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(128 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .with_context(|| format!("чтение {url}"))?;
    if bytes.is_empty() || bytes.len() >= 128 * 1024 * 1024 {
        bail!("некорректный размер файла {url}");
    }
    Ok(bytes)
}

/// WSL may have working access to Alpine mirrors but broken DNS for GitHub.
/// Fetch the signed runtime packages on Windows, then transfer them over the
/// existing wsl.exe stdin channel; apk still verifies their signatures in WSL.
fn stage_glibc_packages(tx: &Sender<UiEvent>) -> Result<()> {
    let home = home()?;
    let cache = format!("{home}/.cache/alpine-launcher/glibc-{GLIBC_VERSION}");
    let rootfs_loader = format!(
        "{home}/.local/share/alpine-launcher/alpine-rootfs/usr/glibc-compat/lib/ld-linux-x86-64.so.2"
    );
    let mut probe = wsl();
    probe.args(["-e", "sh", "-c", "test -x \"$1\" || { test -s \"$2/alpine-packaging-rsa.pub\" && test -s \"$2/glibc-2.44.apk\" && test -s \"$2/glibc-bin-2.44.apk\"; }", "sh", &rootfs_loader, &cache]);
    if probe.status().context("проверка glibc в WSL2")?.success() {
        return Ok(());
    }

    let _ = tx.send(UiEvent::Status(
        "Скачиваем glibc для WSL2 через Windows…".into(),
    ));
    let files = [
        (
            "alpine-packaging-rsa.pub",
            "https://raw.githubusercontent.com/dalet-oss/alpine-glibc/master/alpine-packaging-rsa.pub".to_string(),
        ),
        (
            "glibc-2.44.apk",
            format!("https://github.com/dalet-oss/alpine-glibc/releases/download/{GLIBC_TAG}/glibc-{GLIBC_VERSION}.apk"),
        ),
        (
            "glibc-bin-2.44.apk",
            format!("https://github.com/dalet-oss/alpine-glibc/releases/download/{GLIBC_TAG}/glibc-bin-{GLIBC_VERSION}.apk"),
        ),
    ];
    for (name, url) in files {
        let bytes = download_asset(&url)?;
        write_to_wsl(&format!("{cache}/{name}"), &bytes)
            .with_context(|| format!("передача {name} в WSL2"))?;
    }
    Ok(())
}

/// Automatic first-run setup. Safe to call repeatedly (it is a no-op when
/// everything is already installed). Reports progress through `tx`.
pub fn bootstrap(tx: &Sender<UiEvent>) -> Result<()> {
    let status = |text: &str| {
        let _ = tx.send(UiEvent::Status(text.to_string()));
    };
    let log = |text: &str| {
        let _ = tx.send(UiEvent::Log(text.to_string()));
    };

    status("Проверяем WSL2…");
    let probe = wsl()
        .arg("-e")
        .arg("true")
        .output()
        .with_context(|| "не удалось вызвать wsl.exe")?;
    if !probe.status.success() {
        status("WSL2 не найден — нажмите «Установить WSL2» в окне лаунчера.");
        let _ = tx.send(UiEvent::WslMissing);
        return Ok(());
    }

    stage_glibc_packages(tx)?;

    status("Проверяем зависимости WSL2…");
    let deps = wsl()
        .args([
            "-e",
            "sh",
            "-c",
            "command -v bwrap >/dev/null && command -v socat >/dev/null \
             && command -v curl >/dev/null && command -v tar >/dev/null",
        ])
        .status()?;
    if !deps.success() {
        status("Устанавливаем bubblewrap и socat в WSL2 (только в первый раз)…");
        let install = wsl()
            .args([
                "-u",
                "root",
                "--",
                "sh",
                "-c",
                "apt-get update -qq && DEBIAN_FRONTEND=noninteractive \
                 apt-get install -y -qq bubblewrap socat curl tar",
            ])
            .status()
            .context("не удалось установить пакеты в WSL2")?;
        if !install.success() {
            bail!("не удалось установить bubblewrap/socat в WSL2");
        }
    }

    // Debian/Ubuntu WSL2 normally has user namespaces enabled already.
    let _ = wsl()
        .args([
            "-u",
            "root",
            "--",
            "sh",
            "-c",
            "sysctl -w kernel.unprivileged_userns_clone=1 >/dev/null 2>&1",
        ])
        .status();

    status("Устанавливаем встроенный бэкенд лаунчера…");
    let path = script_path()?;
    write_to_wsl(&path, BACKEND_SCRIPT.as_bytes())?;
    let bridge = format!("{}/alpine-launcher-rfb-bridge", home()? + "/.local/bin");
    write_to_wsl(&bridge, RFB_BRIDGE)?;
    let verify = wsl()
        .args(["-e", "sh", "-c", "test -x \"$1\"", "sh", &path])
        .status()?;
    if !verify.success() {
        bail!("бэкенд не установился в {path}");
    }
    log(&format!("Backend: {path}"));
    status("WSL2 готов — можно добавлять приложения");
    Ok(())
}

/// Run elevated `wsl.exe --install -d Ubuntu` straight from the GUI.
pub fn install_wsl() -> Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain(Some(0)).collect()
    }

    let verb = wide("runas");
    let file = wide("wsl.exe");
    let params = wide("--install -d Ubuntu");
    let result = unsafe {
        ShellExecuteW(
            0 as HWND,
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        bail!(
            "не удалось запустить установку WSL2 (код {})",
            result as isize
        );
    }
    Ok(())
}

/// Make a portable bundle (exe + DLLs + share/) self-contained at runtime.
pub fn setup_env() {
    let Ok(exe) = env::current_exe() else { return };
    let Some(bin_dir) = exe.parent() else { return };
    // Portable bundle has `bin/*.exe` with `share/` next to `bin/`.
    let share = bin_dir.join("share").canonicalize().unwrap_or_else(|_| {
        bin_dir
            .parent()
            .map(|p| p.join("share"))
            .unwrap_or_else(|| bin_dir.join("share"))
    });
    if !share.is_dir() {
        return;
    }
    let mut paths = vec![share.to_string_lossy().into_owned()];
    if let Ok(existing) = env::var("XDG_DATA_DIRS") {
        if !existing.is_empty() {
            paths.push(existing);
        }
    }
    env::set_var("XDG_DATA_DIRS", paths.join(";"));
    let schemas = share.join("glib-2.0").join("schemas");
    if schemas.is_dir() {
        env::set_var("GSETTINGS_SCHEMA_DIR", schemas);
    }
}
