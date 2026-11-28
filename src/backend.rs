//! Linux-side backend used by the Windows GUI through WSL2.
//!
//! It speaks the line-delimited JSON protocol from `protocol.rs` on stdout and
//! runs the same Alpine/bubblewrap sandbox as the native Linux build. The only
//! difference is that the guest's Unix VNC socket is additionally bridged to a
//! TCP port so that the Windows GUI can display it (WSL2 forwards localhost
//! ports to Windows).

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::apps;
use crate::config;
use crate::event::UiEvent;
use crate::protocol::BackendEvent;
use crate::provision::{self, Provisioner};
use crate::sandbox::{self, AppMounts};

/// Entry point of the headless `alpine-launcher-backend` binary (Linux/WSL2).
pub fn main_with_args(args: &[String]) -> Result<()> {
    let command = args.get(1).map(String::as_str).unwrap_or("");
    match command {
        "provision" => {
            let dir = PathBuf::from(args.get(2).context("usage: provision <install-dir>")?);
            provision_only(&dir)
        }
        "run" => {
            // run <install-dir> <app-id> <appimage> <exec-rel> <vnc-port> <control-port> [args...]
            if args.len() < 8 {
                bail!(
                    "usage: run <install-dir> <app-id> <appimage> <exec-rel> <vnc-port> <control-port> [args...]"
                );
            }
            run(
                Path::new(&args[2]),
                &args[3],
                Path::new(&args[4]),
                &args[5],
                args[6].parse().context("invalid VNC port")?,
                args[7].parse().context("invalid control port")?,
                &args[8..],
            )
        }
        "stop" => {
            let port: u16 = args
                .get(2)
                .context("usage: stop <control-port>")?
                .parse()
                .context("invalid control port")?;
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = s.write_all(b"stop\n");
                let _ = s.flush();
            }
            Ok(())
        }
        "vnc-test" => {
            let path = PathBuf::from(args.get(2).context("usage: vnc-test <socket>")?);
            let mut client = crate::vnc::VncClient::connect(&path.to_string_lossy())?;
            let (w, h, rgba) = client.next_frame()?;
            println!("OK: {w}x{h} frame, {} bytes", rgba.len());
            Ok(())
        }
        other => bail!("unknown backend command: {other}"),
    }
}

/// Forward worker events to stdout as protocol lines.
fn start_event_forwarder(rx: mpsc::Receiver<UiEvent>) {
    thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            let line = match ev {
                UiEvent::Status(text) => BackendEvent::Status { text },
                UiEvent::Log(text) => BackendEvent::Log { text },
                UiEvent::Progress(value) => BackendEvent::Progress { value },
                UiEvent::Error(text) => BackendEvent::Error { text },
                _ => continue,
            };
            println!("{}", line.to_line());
            let _ = io::stdout().flush();
        }
    });
}

fn emit(event: BackendEvent) {
    println!("{}", event.to_line());
    let _ = io::stdout().flush();
}

fn provision_only(install_dir: &Path) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    start_event_forwarder(rx);
    Provisioner::new(config::rootfs_path(install_dir), tx).ensure()?;
    emit(BackendEvent::Status {
        text: "Alpine rootfs is ready".into(),
    });
    Ok(())
}

/// Copy the AppImage into the WSL-side app directory when it changed, unpack
/// it once and remember the entry point. Returns the guest-relative path.
fn prepare_app(
    install_dir: &Path,
    id: &str,
    source: &Path,
    tx: &mpsc::Sender<UiEvent>,
) -> Result<String> {
    let dir = apps::app_dir(install_dir, id);
    fs::create_dir_all(&dir)?;
    let target = dir.join("appimage");
    let squash = dir.join("squashfs-root");
    let exec_file = dir.join(".exec-rel");

    let stamp = fs::metadata(source)
        .ok()
        .map(|m| {
            let len = m.len();
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{len}:{modified}")
        })
        .unwrap_or_default();
    let old_stamp = fs::read_to_string(dir.join(".appimage-stamp")).unwrap_or_default();
    let changed = !target.is_file() || old_stamp != stamp;

    if changed {
        let _ = tx.send(UiEvent::Status("Копируем AppImage в WSL…".into()));
        fs::copy(source, &target)
            .with_context(|| format!("copying {} to {}", source.display(), target.display()))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        fs::write(dir.join(".appimage-stamp"), stamp)?;
        if squash.exists() {
            fs::remove_dir_all(&squash)?;
        }
        let _ = fs::remove_file(&exec_file);
    }

    if !squash.is_dir() {
        let _ = tx.send(UiEvent::Status("Распаковываем AppImage…".into()));
        if squash.exists() {
            fs::remove_dir_all(&squash)?;
        }
        let status = Command::new(&target)
            .arg("--appimage-extract")
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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

    let rel = match fs::read_to_string(&exec_file) {
        Ok(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => {
            let found = provision::find_entrypoint(&squash).unwrap_or_else(|| "AppRun".into());
            let _ = fs::write(&exec_file, &found);
            found
        }
    };
    Ok(format!("/opt/app/squashfs-root/{rel}"))
}

/// Bridge the TCP port exposed to Windows to the guest's Unix VNC socket.
fn start_vnc_relay(port: u16, socket: PathBuf, stop: Arc<AtomicBool>) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .with_context(|| format!("binding VNC TCP port {port}"))?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let socket = socket.clone();
            let stop = stop.clone();
            thread::spawn(move || bridge_connection(stream, socket, stop));
        }
    });
    Ok(())
}

fn bridge_connection(mut tcp: TcpStream, socket: PathBuf, stop: Arc<AtomicBool>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut unix = loop {
        match UnixStream::connect(&socket) {
            Ok(s) => break s,
            Err(e) => {
                if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    log::debug!("VNC bridge gave up waiting for {}: {e}", socket.display());
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    };
    let mut tcp_write = match tcp.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut unix_write = match unix.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let worker = thread::spawn(move || {
        let _ = io::copy(&mut unix_write, &mut tcp_write);
        let _ = tcp_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut tcp, &mut unix);
    let _ = tcp.shutdown(Shutdown::Both);
    let _ = unix.shutdown(Shutdown::Both);
    let _ = worker.join();
}

/// Wait for a `stop` line from the Windows GUI.
fn start_control_listener(port: u16, stop: Arc<AtomicBool>) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("binding control port {port}"))?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 64];
            if let Ok(n) = stream.read(&mut buf) {
                let text = String::from_utf8_lossy(&buf[..n]);
                if text.trim() == "stop" {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run(
    install_dir: &Path,
    id: &str,
    appimage: &Path,
    _exec_rel: &str,
    vnc_port: u16,
    control_port: u16,
    extra_args: &[String],
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    start_event_forwarder(rx);

    let rootfs = config::rootfs_path(install_dir);
    Provisioner::new(rootfs.clone(), tx.clone()).ensure()?;
    let guest_exec = prepare_app(install_dir, id, appimage, &tx)?;

    let app_dir = apps::app_dir(install_dir, id);
    let data_dir = app_dir.join("data");
    let mounts = AppMounts {
        app_dir: &app_dir,
        data_dir: &data_dir,
    };
    let bridge = sandbox::make_socket_bridge()?;
    let mut handle = sandbox::launch(
        &rootfs,
        &guest_exec,
        extra_args,
        &mounts,
        &bridge,
        tx.clone(),
    )?;

    let stop = Arc::new(AtomicBool::new(false));
    start_control_listener(control_port, stop.clone())?;
    start_vnc_relay(vnc_port, bridge.socket.clone(), stop.clone())?;
    emit(BackendEvent::Ready);

    let code;
    loop {
        if let Some(c) = handle.try_wait() {
            code = c;
            break;
        }
        if stop.load(Ordering::SeqCst) {
            handle.stop();
            code = -1;
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    emit(BackendEvent::Exited { code });
    Ok(())
}
