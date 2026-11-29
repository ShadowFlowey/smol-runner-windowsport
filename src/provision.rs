//! Provisioning of the Alpine Linux rootfs and preparation of AppImages.

use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;

use crate::apps::{self, AppEntry};
use crate::config;
use crate::event::UiEvent;

/// Everything needed to run a graphical AppImage inside the sandbox.
const LAUNCH_SCRIPT: &str = r#"#!/bin/sh
# Set up a *private* display. Nothing from the host X/Wayland session is
# mounted into this namespace, so the guest cannot see or control the host UI.
mkdir -p /run/vnc /tmp /tmp/.X11-unix
chmod 1777 /tmp /tmp/.X11-unix
mkdir -p /run/user/1000
chmod 700 /run/user/1000
rm -f /run/vnc/vnc.sock
# Do not let the host's Wayland session leak into the guest.
unset WAYLAND_DISPLAY XDG_SESSION_TYPE XDG_CURRENT_DESKTOP DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR
export XDG_RUNTIME_DIR=/run/user/1000
export LIBGL_ALWAYS_SOFTWARE=1
export GALLIUM_DRIVER=llvmpipe
export MESA_LOADER_DRIVER_OVERRIDE=llvmpipe
export GDK_BACKEND=x11
export SDL_VIDEODRIVER=x11
export WINIT_X11_SCALE_FACTOR=1
export SLINT_BACKEND=winit-software
Xvfb :99 -screen 0 1280x800x24 -nolisten tcp >/tmp/xvfb.log 2>&1 &
xvfb_pid=$!
i=0
until [ -S /tmp/.X11-unix/X99 ]; do
    if ! kill -0 "$xvfb_pid" 2>/dev/null; then
        cat /tmp/xvfb.log >&2
        echo "Xvfb exited before creating its display socket" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        cat /tmp/xvfb.log >&2
        echo "timed out waiting for Xvfb display socket" >&2
        exit 1
    fi
    sleep 0.1
done
twm --display :99 >/dev/null 2>&1 &
x11vnc -display :99 -rfbport 5900 -forever -nopw -quiet -noxdamage &
vnc_pid=$!
i=0
until socat -T1 -u OPEN:/dev/null TCP:127.0.0.1:5900 >/dev/null 2>&1; do
    if ! kill -0 "$vnc_pid" 2>/dev/null; then
        echo "x11vnc exited before opening TCP port 5900" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "timed out waiting for x11vnc on TCP port 5900" >&2
        exit 1
    fi
    sleep 0.1
done
# The VNC port lives inside an isolated network namespace. A host-side Unix
# socket directory is bind-mounted at /run/vnc and socat bridges the two.
socat 'UNIX-LISTEN:/run/vnc/vnc.sock,reuseaddr,fork' TCP:127.0.0.1:5900 &
socat_pid=$!
i=0
until [ -S /run/vnc/vnc.sock ]; do
    if ! kill -0 "$socat_pid" 2>/dev/null; then
        echo "socat exited before creating the VNC socket" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "timed out waiting for VNC Unix socket" >&2
        exit 1
    fi
    sleep 0.1
done
cd /opt/app/squashfs-root || exit 1
export APPDIR=/opt/app/squashfs-root
export APPIMAGE=/opt/app/appimage
exec dbus-run-session -- "$@"
"#;

pub struct Provisioner {
    pub rootfs: PathBuf,
    tx: Sender<UiEvent>,
}

impl Provisioner {
    pub fn new(rootfs: PathBuf, tx: Sender<UiEvent>) -> Self {
        Self { rootfs, tx }
    }

    pub fn is_ready(&self) -> bool {
        self.rootfs.join(config::READY_MARKER).exists()
            && self.rootfs.join("bin").join("busybox").exists()
    }

    fn status(&self, msg: impl Into<String>) {
        let _ = self.tx.send(UiEvent::Status(msg.into()));
    }

    fn log(&self, msg: impl Into<String>) {
        let _ = self.tx.send(UiEvent::Log(msg.into()));
    }

    /// Download the minirootfs, unpack it, install the guest packages and write
    /// the in-sandbox launch script. Safe to call repeatedly (it is a no-op
    /// once the ready marker exists).
    pub fn ensure(&self) -> Result<()> {
        if self.is_ready() {
            self.status("Alpine rootfs is already installed");
            self.install_runtime_packages()?;
            self.install_glibc()?;
            self.ensure_guest_identity()?;
            // Keep the in-guest script in sync with this version of the app.
            self.write_launch_script()?;
            return Ok(());
        }

        fs::create_dir_all(&self.rootfs)
            .with_context(|| format!("creating {}", self.rootfs.display()))?;

        let url = config::minirootfs_url();
        self.status("Downloading Alpine minirootfs…");
        self.log(format!("GET {url}"));
        let archive = self
            .rootfs
            .parent()
            .unwrap_or(&self.rootfs)
            .join("alpine-minirootfs.tar.gz");
        self.download(&url, &archive)?;

        self.status("Unpacking Alpine rootfs…");
        self.extract(&archive, &self.rootfs)?;
        fs::remove_file(&archive).ok();

        self.status("Installing gcompat and display tools (apk)…");
        self.configure_repositories()?;
        self.install_packages()?;
        self.install_runtime_packages()?;
        self.install_glibc()?;
        self.ensure_guest_identity()?;

        self.write_launch_script()?;

        fs::write(
            self.rootfs.join(config::READY_MARKER),
            format!("provisioned by {}\n", config::APP_NAME),
        )?;
        self.status("Alpine is ready");
        self.log("glibc + gcompat + Xvfb + x11vnc + socat + twm installed".to_string());
        Ok(())
    }

    /// Install a real glibc runtime alongside musl. gcompat alone does not
    /// provide newer symbols required by many AppImages.
    fn install_glibc(&self) -> Result<()> {
        if self
            .rootfs
            .join("usr/glibc-compat/lib/ld-linux-x86-64.so.2")
            .exists()
        {
            return Ok(());
        }

        self.status("Installing glibc for modern AppImages…");
        let root = self.rootfs.to_string_lossy().to_string();
        let script = r#"set -e
apk add --no-cache curl >/dev/null
curl -fsSL --retry 3 https://raw.githubusercontent.com/dalet-oss/alpine-glibc/master/alpine-packaging-rsa.pub -o /etc/apk/keys/alpine-packaging-rsa.pub
curl -fsSL --retry 3 https://github.com/dalet-oss/alpine-glibc/releases/download/2.44-amd64-r1/glibc-2.44.apk -o /tmp/glibc.apk
curl -fsSL --retry 3 https://github.com/dalet-oss/alpine-glibc/releases/download/2.44-amd64-r1/glibc-bin-2.44.apk -o /tmp/glibc-bin.apk
apk add --no-cache --force-overwrite /tmp/glibc.apk /tmp/glibc-bin.apk >/dev/null
rm -f /tmp/glibc.apk /tmp/glibc-bin.apk
test -x /usr/glibc-compat/lib/ld-linux-x86-64.so.2
"#;

        let status = Command::new("bwrap")
            .args([
                "--bind",
                &root,
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--ro-bind-try",
                "/etc/resolv.conf",
                "/etc/resolv.conf",
                "--setenv",
                "PATH",
                "/usr/sbin:/usr/bin:/sbin:/bin",
                "--setenv",
                "HOME",
                "/root",
                "/bin/sh",
                "-c",
                script,
            ])
            .status()
            .context("installing glibc in Alpine rootfs")?;
        if !status.success() {
            bail!("could not install signed glibc runtime (status {status})");
        }
        Ok(())
    }

    fn install_runtime_packages(&self) -> Result<()> {
        let marker = self.rootfs.join(".alpine-launcher-runtime-v2-ready");
        if marker.exists() {
            return Ok(());
        }
        self.status("Installing D-Bus, AppImage libraries, and software OpenGL…");
        let root = self.rootfs.to_string_lossy().to_string();
        let script = "set -e; apk add --no-cache dbus harfbuzz fribidi alsa-lib e2fsprogs-libs libstdc++ libgcc mesa-dri-gallium mesa-egl mesa-gl >/dev/null";
        let status = Command::new("bwrap")
            .args([
                "--bind",
                &root,
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--ro-bind-try",
                "/etc/resolv.conf",
                "/etc/resolv.conf",
                "--setenv",
                "PATH",
                "/usr/sbin:/usr/bin:/sbin:/bin",
                "--setenv",
                "HOME",
                "/root",
                "/bin/sh",
                "-c",
                script,
            ])
            .status()
            .context("installing AppImage runtime packages")?;
        if !status.success() {
            bail!("could not install AppImage runtime packages (status {status})");
        }
        fs::write(marker, "runtime packages installed\n")?;
        Ok(())
    }

    fn ensure_guest_identity(&self) -> Result<()> {
        for (path, field, entry) in [
            (
                self.rootfs.join("etc/passwd"),
                2,
                "launcher-user:x:1000:1000:Alpine Launcher:/home/user:/bin/sh",
            ),
            (self.rootfs.join("etc/group"), 2, "launcher-user:x:1000:"),
        ] {
            let contents = fs::read_to_string(&path).unwrap_or_default();
            let has_id = contents
                .lines()
                .any(|line| line.split(':').nth(field) == Some("1000"));
            if !has_id {
                let mut file = OpenOptions::new().create(true).append(true).open(path)?;
                if !contents.is_empty() && !contents.ends_with('\n') {
                    file.write_all(b"\n")?;
                }
                writeln!(file, "{entry}")?;
            }
        }
        Ok(())
    }

    fn download(&self, url: &str, dest: &Path) -> Result<()> {
        let response = ureq::get(url)
            .call()
            .with_context(|| format!("downloading {url}"))?;
        let total: f64 = response
            .header("Content-Length")
            .and_then(|v| v.parse::<f64>().ok())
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
                let _ = self.tx.send(UiEvent::Progress(read as f64 / total));
            }
        }
        if read == 0 {
            bail!("downloaded file is empty");
        }
        Ok(())
    }

    fn extract(&self, archive: &Path, dest: &Path) -> Result<()> {
        let gz = flate2::read::GzDecoder::new(File::open(archive)?);
        let mut tar = tar::Archive::new(gz);
        tar.unpack(dest).context("unpacking Alpine minirootfs")?;
        Ok(())
    }

    /// Make sure both `main` and `community` are enabled (x11vnc/twm live in
    /// community).
    fn configure_repositories(&self) -> Result<()> {
        let apk_dir = self.rootfs.join("etc").join("apk");
        fs::create_dir_all(&apk_dir)?;
        fs::write(
            apk_dir.join("repositories"),
            "https://dl-cdn.alpinelinux.org/alpine/latest-stable/main\n\
             https://dl-cdn.alpinelinux.org/alpine/latest-stable/community\n",
        )?;
        Ok(())
    }

    /// Run `apk add` inside a writable bwrap sandbox with the host network.
    /// The real app sandbox later uses `--unshare-all`.
    fn install_packages(&self) -> Result<()> {
        let root = self.rootfs.to_string_lossy().to_string();
        let pkgs = config::PACKAGES.join(" ");
        let shell_cmd = format!("set -e; apk add --no-cache {pkgs} >/dev/null");

        let status = Command::new("bwrap")
            .args([
                "--bind",
                &root,
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--ro-bind-try",
                "/etc/resolv.conf",
                "/etc/resolv.conf",
                "--setenv",
                "PATH",
                "/usr/sbin:/usr/bin:/sbin:/bin",
                "--setenv",
                "HOME",
                "/root",
                "/bin/sh",
                "-c",
                &shell_cmd,
            ])
            .status()
            .context("running bwrap for apk (are user namespaces enabled?)")?;

        if !status.success() {
            bail!("apk install failed with status {status}");
        }
        Ok(())
    }

    fn write_launch_script(&self) -> Result<()> {
        let path = self.rootfs.join("launch.sh");
        fs::write(&path, LAUNCH_SCRIPT)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }
}

/// Распаковать AppImage в постоянную папку приложения (если ещё не распакован)
/// и определить исполняемый файл. Возвращает `(путь в госте, относительный путь)`.
pub fn prepare_app(
    install_dir: &Path,
    entry: &AppEntry,
    tx: &Sender<UiEvent>,
) -> Result<(String, String)> {
    let dir = apps::app_dir(install_dir, &entry.id);
    let image = apps::appimage_path(install_dir, entry);
    let squash = dir.join("squashfs-root");

    let mut rel = entry.exec_rel.clone();
    if !squash.is_dir() {
        let _ = tx.send(UiEvent::Status("Распаковываем AppImage…".into()));
        if squash.exists() {
            fs::remove_dir_all(&squash)?;
        }
        let status = Command::new(&image)
            .arg("--appimage-extract")
            .current_dir(&dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() && squash.is_dir() => {}
            other => {
                let detail = match other {
                    Ok(s) => format!("exit status {s}"),
                    Err(e) => e.to_string(),
                };
                bail!("не удалось распаковать AppImage ({detail})");
            }
        }
    }

    if rel.is_none() {
        rel = Some(find_entrypoint(&squash).unwrap_or_else(|| "AppRun".to_string()));
    }
    let rel = rel.unwrap();
    Ok((format!("/opt/app/squashfs-root/{rel}"), rel))
}

/// Сначала AppRun, затем `Exec=` из .desktop-файла внутри squashfs-root.
pub fn find_entrypoint(squash_root: &Path) -> Option<String> {
    if squash_root.join("AppRun").is_file() {
        return Some("AppRun".to_string());
    }

    let mut desktop = None;
    if let Ok(entries) = fs::read_dir(squash_root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("desktop") {
                desktop = Some(p);
                break;
            }
        }
    }
    if let Some(path) = desktop {
        if let Ok(text) = fs::read_to_string(path) {
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("Exec=") {
                    let bin = value
                        .trim()
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches('"')
                        .trim_start_matches("./")
                        .to_string();
                    if !bin.is_empty() {
                        return Some(bin);
                    }
                }
            }
        }
    }
    None
}
