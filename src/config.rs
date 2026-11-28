//! Static configuration and path helpers.

use std::path::PathBuf;

pub const APP_ID: &str = "io.github.local.alpine-launcher";
pub const APP_NAME: &str = "Alpine Launcher";

/// Directory name created inside the chosen install location.
pub const ROOTFS_DIR: &str = "alpine-rootfs";
/// Marker file written after a successful provisioning run.
pub const READY_MARKER: &str = ".alpine-launcher-ready";

/// TCP port used for the single-instance IPC. A TCP socket works on both
/// Linux and Windows (Unix domain sockets do not exist on Windows).
pub const IPC_PORT: u16 = 47621;

/// Environment variable that overrides the path of the backend binary inside
/// WSL2. Useful when the backend was installed in a non-default location.
pub const BACKEND_ENV: &str = "ALPINE_LAUNCHER_BACKEND";
/// Default location of the backend binary inside the WSL2 distribution.
pub const BACKEND_WSL_PATH: &str = ".local/bin/alpine-launcher-backend";

/// Packages needed for: glibc compatibility, a private display, a VNC bridge
/// and a minimal window manager so regular desktop AppImages behave.
pub const PACKAGES: &[&str] = &[
    "gcompat",      // glibc ABI shim (ld-linux.so, libpthread, ...)
    "xvfb",         // private virtual X server (no access to host display)
    "x11vnc",       // serves that private display over RFB
    "socat",        // bridges the sandboxed VNC port to a host Unix socket
    "twm",          // tiny window manager for GUI AppImages
    "bash",         // many AppImage AppRun scripts need /bin/bash
    "curl",         // fetch the signed glibc runtime for AppImages
    "dbus",         // isolated session bus for desktop apps
    "ttf-freefont", // basic fonts
];

pub const CDN_BASE: &str = "https://dl-cdn.alpinelinux.org/alpine";
pub const ARCH: &str = "x86_64";

/// Fallback used when the CDN directory listing cannot be read.
pub const FALLBACK_VERSION: &str = "3.20.3";

/// Default install location for the *registry*.
///
/// On Linux this also holds the rootfs and all application data. On Windows
/// the GUI keeps its registry here (`%LOCALAPPDATA%`), while the heavy Linux
/// state lives in the WSL2 distribution's own filesystem.
pub fn default_install_dir() -> PathBuf {
    let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("alpine-launcher")
}

pub fn rootfs_path(install_dir: &std::path::Path) -> PathBuf {
    install_dir.join(ROOTFS_DIR)
}

/// Compare two dotted version strings numerically.
fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut pa = a.split('.');
    let mut pb = b.split('.');
    loop {
        match (pa.next(), pb.next()) {
            (Some(x), Some(y)) => {
                let nx = x.parse::<u64>().unwrap_or(0);
                let ny = y.parse::<u64>().unwrap_or(0);
                match nx.cmp(&ny) {
                    Ordering::Equal => continue,
                    other => return other,
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// Find the newest `alpine-minirootfs-VERSION-x86_64.tar.gz` in a CDN index.
pub fn newest_minirootfs(index: &str) -> Option<String> {
    const PREFIX: &str = "alpine-minirootfs-";
    const SUFFIX: &str = "-x86_64.tar.gz";

    let mut best: Option<String> = None;
    let mut rest = index;
    while let Some(pos) = rest.find(PREFIX) {
        rest = &rest[pos + PREFIX.len()..];
        let end = rest.find(SUFFIX)?;
        let version = &rest[..end];
        if !version.is_empty() && version.chars().all(|c| c.is_ascii_digit() || c == '.') {
            let better = best
                .as_ref()
                .map(|b| version_cmp(version, b) == std::cmp::Ordering::Greater)
                .unwrap_or(true);
            if better {
                best = Some(version.to_string());
            }
        }
        rest = &rest[end + SUFFIX.len()..];
    }
    best
}

/// URL of the Alpine minirootfs tarball. Tries the rolling `latest-stable`
/// directory first and falls back to a pinned version. Only used by the Linux
/// provisioning code (including the WSL2 backend).
#[cfg(unix)]
pub fn minirootfs_url() -> String {
    let index_url = format!("{CDN_BASE}/latest-stable/releases/{ARCH}/");
    let version = match ureq::get(&index_url).call() {
        Ok(resp) => {
            let body = resp.into_string().unwrap_or_default();
            newest_minirootfs(&body).unwrap_or_else(|| FALLBACK_VERSION.to_string())
        }
        Err(e) => {
            log::warn!("cannot read CDN index ({e}), using fallback version");
            FALLBACK_VERSION.to_string()
        }
    };
    format!("{CDN_BASE}/latest-stable/releases/{ARCH}/alpine-minirootfs-{version}-{ARCH}.tar.gz")
}
