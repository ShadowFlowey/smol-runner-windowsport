//! Sandbox lifecycle.
//!
//! On Linux this is a strict bubblewrap sandbox; on Windows the GUI owns the
//! `wsl.exe` child that runs the same sandbox inside WSL2 and controls it
//! through a small TCP control channel.

use std::process::Child;

#[cfg(unix)]
use anyhow::{Context, Result};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::mpsc::Sender;
#[cfg(unix)]
use std::thread;

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::io::Write;
#[cfg(windows)]
use std::process::ChildStdin;
#[cfg(windows)]
use std::sync::{Arc, Mutex};

#[cfg(unix)]
pub use unix_impl::*;

pub struct SandboxHandle {
    child: Child,
    #[cfg(unix)]
    bridge_dir: PathBuf,
    #[cfg(windows)]
    stdin: Arc<Mutex<ChildStdin>>,
}

impl SandboxHandle {
    /// Non-blocking check for process exit, polled from the GTK main loop.
    pub fn try_wait(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|s| s.code().unwrap_or(-1))
    }

    pub fn stop(&mut self) {
        #[cfg(unix)]
        {
            // --new-session makes bwrap a process-group leader, so killing the
            // group also reaps the namespaced init and all of its descendants.
            unsafe {
                let pid = self.child.id() as libc::pid_t;
                // Never signal our own process group if getpgid ever fails.
                if libc::getpgid(pid) == pid {
                    libc::killpg(pid, libc::SIGKILL);
                }
            }
            let _ = fs::remove_dir_all(&self.bridge_dir);
        }
        #[cfg(windows)]
        {
            // Команда останова идёт тем же каналом, что и RFB, через stdin
            // wsl.exe — без TCP-портов и localhost-forwarding.
            if let Ok(mut input) = self.stdin.lock() {
                let _ = input.write_all(&[1]);
                let _ = input.write_all(&4u32.to_be_bytes());
                let _ = input.write_all(b"stop");
                let _ = input.flush();
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Wrap the `wsl.exe` child started by the Windows GUI.
    #[cfg(windows)]
    pub fn from_child(child: Child, stdin: Arc<Mutex<ChildStdin>>) -> Self {
        Self { child, stdin }
    }
}

impl Drop for SandboxHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::*;

    /// The host side of the VNC bridge. A whole temporary *directory* is bind
    /// mounted into the sandbox so that `socat` can create the socket itself.
    /// This directory is the only host filesystem object visible to the guest.
    pub struct SocketBridge {
        pub dir: PathBuf,
        pub socket: PathBuf,
    }

    pub fn make_socket_bridge() -> Result<SocketBridge> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("alpine-launcher-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(SocketBridge {
            socket: dir.join("vnc.sock"),
            dir,
        })
    }

    /// What to mount into the sandbox from the persistent application storage.
    pub struct AppMounts<'a> {
        pub app_dir: &'a Path,
        pub data_dir: &'a Path,
    }

    /// Launch `guest_exec` inside a fully isolated Alpine namespace.
    pub fn launch(
        rootfs: &Path,
        guest_exec: &str,
        extra_args: &[String],
        mounts: &AppMounts<'_>,
        bridge: &SocketBridge,
        tx: Sender<crate::event::UiEvent>,
    ) -> Result<SandboxHandle> {
        // Mount points must exist before calling bwrap.
        fs::create_dir_all(rootfs.join("run"))?;
        fs::create_dir_all(rootfs.join("opt"))?;
        fs::create_dir_all(rootfs.join("home").join("user"))?;
        fs::create_dir_all(mounts.data_dir)?;

        let root = rootfs.to_string_lossy().to_string();
        let bridge_dir = bridge.dir.to_string_lossy().to_string();
        let app_dir = mounts.app_dir.to_string_lossy().to_string();
        let data_dir = mounts.data_dir.to_string_lossy().to_string();

        let mut command = Command::new("bwrap");
        command
            .arg("--unshare-all")
            .arg("--die-with-parent")
            .arg("--new-session")
            .args(["--bind", &root, "/"])
            .args(["--proc", "/proc"])
            .args(["--dev", "/dev"])
            .args(["--tmpfs", "/tmp"])
            .args(["--bind", &bridge_dir, "/run/vnc"])
            .args(["--bind", &app_dir, "/opt/app"])
            .args(["--bind", &data_dir, "/home/user"])
            .args(["--hostname", "alpine-sandbox"])
            .args(["--setenv", "PATH", "/usr/sbin:/usr/bin:/sbin:/bin"])
            .args(["--setenv", "HOME", "/home/user"])
            .args(["--setenv", "USER", "user"])
            .args(["--setenv", "APPIMAGE", "/opt/app/appimage"])
            .args(["--setenv", "APPDIR", "/opt/app/squashfs-root"])
            .args(["--setenv", "DISPLAY", ":99"])
            .args(["--unsetenv", "WAYLAND_DISPLAY"])
            .args(["--unsetenv", "XDG_SESSION_TYPE"])
            .args(["--unsetenv", "XDG_CURRENT_DESKTOP"])
            .args(["--setenv", "QT_QPA_PLATFORM", "xcb"])
            .arg("/launch.sh")
            .arg(guest_exec)
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command
            .spawn()
            .context("starting bwrap (check that user namespaces are enabled)")?;

        if let Some(out) = child.stdout.take() {
            let tx2 = tx.clone();
            thread::spawn(move || forward(out, tx2, "out"));
        }
        if let Some(err) = child.stderr.take() {
            thread::spawn(move || forward(err, tx, "err"));
        }

        Ok(SandboxHandle {
            child,
            bridge_dir: bridge.dir.clone(),
        })
    }

    fn forward<R: Read>(reader: R, tx: Sender<crate::event::UiEvent>, prefix: &str) {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            let _ = tx.send(crate::event::UiEvent::Log(format!("[{prefix}] {line}")));
        }
    }
}
