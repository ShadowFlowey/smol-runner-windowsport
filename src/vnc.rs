//! Minimal RFB/VNC client used to display the sandboxed private X server.
//!
//! The transport is abstracted: on Linux the backend bridges the guest VNC
//! port to a Unix socket, while on Windows the GUI connects to a TCP port
//! forwarded by WSL2. The RFB protocol itself is identical.
//!
//! We deliberately do not send `SetEncodings`: RFB servers must default to the
//! Raw encoding, which keeps the client tiny. CopyRect is decoded as well in
//! case a server sends it anyway.

use anyhow::{anyhow, bail, Result};
use std::io::{BufReader, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
pub type VncStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type VncStream = std::net::TcpStream;

/// `target` is a filesystem path on Unix and a `host:port` string on Windows.
fn connect_stream(target: &str) -> std::io::Result<VncStream> {
    #[cfg(windows)]
    {
        std::net::TcpStream::connect(target)
    }
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(target)
    }
}

/// Pixel format we ask the server for: 32bpp little-endian true colour with
/// red in the low byte, so memory layout is plain RGBA8888.
const WANTED_PIXEL_FORMAT: [u8; 16] = [
    32, 24, 0, 1, // bpp, depth, little-endian, true-colour
    0, 255, 0, 255, 0, 255, // red/green/blue max (BE 255)
    0, 8, 16, // red-shift, green-shift, blue-shift
    0, 0, 0, // padding
];

fn read_u16<R: Read>(r: &mut R) -> Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

/// Cloneable handle for sending pointer/keyboard events to the guest.
#[derive(Clone)]
pub struct VncInput {
    writer: Arc<Mutex<VncStream>>,
    width: u32,
    height: u32,
}

impl VncInput {
    pub fn pointer(&self, x: u16, y: u16, buttons: u8) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(&[5, buttons])?;
        w.write_all(&x.to_be_bytes())?;
        w.write_all(&y.to_be_bytes())?;
        Ok(())
    }

    /// Map coordinates from the displayed widget to the remote framebuffer,
    /// accounting for the letterboxing used to preserve the desktop aspect ratio.
    pub fn pointer_scaled(
        &self,
        x: f64,
        y: f64,
        view_width: f64,
        view_height: f64,
        buttons: u8,
    ) -> Result<()> {
        if self.width == 0 || self.height == 0 || view_width <= 0.0 || view_height <= 0.0 {
            return Ok(());
        }
        let scale = (view_width / self.width as f64).min(view_height / self.height as f64);
        let drawn_width = self.width as f64 * scale;
        let drawn_height = self.height as f64 * scale;
        let offset_x = (view_width - drawn_width) / 2.0;
        let offset_y = (view_height - drawn_height) / 2.0;
        let remote_x = ((x - offset_x) / scale)
            .floor()
            .clamp(0.0, (self.width - 1) as f64) as u16;
        let remote_y = ((y - offset_y) / scale)
            .floor()
            .clamp(0.0, (self.height - 1) as f64) as u16;
        self.pointer(remote_x, remote_y, buttons)
    }

    pub fn key(&self, keysym: u32, down: bool) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(&[4, if down { 1 } else { 0 }, 0, 0])?;
        w.write_all(&keysym.to_be_bytes())?;
        Ok(())
    }
}

pub struct VncClient {
    reader: BufReader<VncStream>,
    writer: Arc<Mutex<VncStream>>,
    width: u32,
    height: u32,
    framebuffer: Vec<u8>,
    dirty: bool,
}

impl VncClient {
    /// Connect to the VNC endpoint. On Linux this is the host-side Unix socket
    /// bridged into the sandbox; on Windows it is `127.0.0.1:<port>` forwarded
    /// from WSL2. The guest needs a moment to start Xvfb/socat, so retry.
    pub fn connect(target: &str) -> Result<Self> {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut last_error: String;
        loop {
            // TCP-релей может принять соединение раньше, чем гость создаст
            // Unix-сокет — тогда socat сразу закроет его. Повторяем весь
            // handshake, а не только подключение.
            let attempt = connect_stream(target).and_then(|stream| {
                Self::handshake(stream)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
            });
            match attempt {
                Ok(client) => return Ok(client),
                Err(e) => {
                    last_error = e.to_string();
                    if std::time::Instant::now() >= deadline {
                        return Err(anyhow!(
                            "VNC endpoint at {target} never became available: {last_error}"
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }

    fn handshake(stream: VncStream) -> Result<Self> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;

        // Both peers announce their version immediately; do not wait first.
        writer.write_all(b"RFB 003.008\n")?;
        writer.flush()?;
        let mut version = [0u8; 12];
        reader.read_exact(&mut version)?;

        let minor = std::str::from_utf8(&version[8..12])
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(8);
        if minor >= 7 {
            let count = {
                let mut b = [0u8; 1];
                reader.read_exact(&mut b)?;
                b[0]
            };
            let mut types = vec![0u8; count as usize];
            reader.read_exact(&mut types)?;
            if types.contains(&1) {
                writer.write_all(&[1])?;
            } else {
                bail!("sandbox VNC server requires authentication (expected None)");
            }
            if read_u32(&mut reader)? != 0 {
                bail!("VNC security handshake failed");
            }
        }

        writer.write_all(&[1])?; // ClientInit: share the desktop
        writer.flush()?;

        let width = read_u16(&mut reader)? as u32;
        let height = read_u16(&mut reader)? as u32;
        let mut pf = [0u8; 16];
        reader.read_exact(&mut pf)?;
        let name_len = read_u32(&mut reader)? as usize;
        let mut name = vec![0u8; name_len];
        reader.read_exact(&mut name)?;
        log::debug!(
            "VNC desktop {}x{} ({})",
            width,
            height,
            String::from_utf8_lossy(&name)
        );

        // SetPixelFormat
        writer.write_all(&[0, 0, 0, 0])?;
        writer.write_all(&WANTED_PIXEL_FORMAT)?;
        writer.flush()?;
        Self::request_update(&mut writer, false, width, height)?;
        // The 30-second timeout is for connection setup only. A static desktop
        // may legitimately send no framebuffer updates for much longer.
        reader.get_ref().set_read_timeout(None)?;
        writer.set_read_timeout(None)?;

        Ok(Self {
            reader,
            writer: Arc::new(Mutex::new(writer)),
            width,
            height,
            framebuffer: vec![0u8; (width * height * 4) as usize],
            dirty: true,
        })
    }

    pub fn input(&self) -> VncInput {
        VncInput {
            writer: self.writer.clone(),
            width: self.width,
            height: self.height,
        }
    }

    fn request_update(w: &mut VncStream, incremental: bool, w_: u32, h: u32) -> Result<()> {
        w.write_all(&[3, if incremental { 1 } else { 0 }])?;
        w.write_all(&0u16.to_be_bytes())?;
        w.write_all(&0u16.to_be_bytes())?;
        w.write_all(&(w_ as u16).to_be_bytes())?;
        w.write_all(&(h as u16).to_be_bytes())?;
        w.flush()?;
        Ok(())
    }

    /// Block until at least one framebuffer update has been applied, then
    /// return a complete RGBA8888 frame.
    pub fn next_frame(&mut self) -> Result<(u32, u32, Vec<u8>)> {
        loop {
            let msg_type = {
                let mut b = [0u8; 1];
                self.reader.read_exact(&mut b)?;
                b[0]
            };
            match msg_type {
                0 => {
                    let mut padding = [0u8; 1];
                    self.reader.read_exact(&mut padding)?;
                    let rects = read_u16(&mut self.reader)?;
                    for _ in 0..rects {
                        self.read_rect()?;
                    }
                    if self.dirty {
                        self.dirty = false;
                        return Ok((self.width, self.height, self.framebuffer.clone()));
                    }
                }
                1 => {
                    // SetColourMapEntries (unused in true-colour mode)
                    let _ = read_u16(&mut self.reader)?;
                    let count = read_u16(&mut self.reader)? as usize;
                    let mut skip = vec![0u8; count * 6];
                    self.reader.read_exact(&mut skip)?;
                }
                2 => {} // Bell
                3 => {
                    // ServerCutText
                    let _ = read_u32(&mut self.reader)?;
                    let len = read_u32(&mut self.reader)? as usize;
                    let mut skip = vec![0u8; len];
                    self.reader.read_exact(&mut skip)?;
                }
                other => bail!("unexpected RFB message type {other}"),
            }
            Self::request_update(
                &mut self.writer.lock().unwrap(),
                true,
                self.width,
                self.height,
            )?;
        }
    }

    fn read_rect(&mut self) -> Result<()> {
        let x = read_u16(&mut self.reader)? as u32;
        let y = read_u16(&mut self.reader)? as u32;
        let w = read_u16(&mut self.reader)? as u32;
        let h = read_u16(&mut self.reader)? as u32;
        let encoding = read_u32(&mut self.reader)? as i32;
        if x + w > self.width || y + h > self.height {
            bail!("VNC rectangle outside framebuffer");
        }

        match encoding {
            0 => {
                let row_len = (w * 4) as usize;
                for row in 0..h {
                    let start = (((y + row) * self.width + x) * 4) as usize;
                    let slice = &mut self.framebuffer[start..start + row_len];
                    self.reader.read_exact(slice)?;
                    for px in slice.chunks_exact_mut(4) {
                        px[3] = 255; // alpha
                    }
                }
                self.dirty = true;
            }
            1 => {
                let sx = read_u16(&mut self.reader)? as u32;
                let sy = read_u16(&mut self.reader)? as u32;
                let row_len = (w * 4) as usize;
                let mut row = vec![0u8; row_len];
                for r in 0..h {
                    let src = (((sy + r) * self.width + sx) * 4) as usize;
                    let dst = (((y + r) * self.width + x) * 4) as usize;
                    row.copy_from_slice(&self.framebuffer[src..src + row_len]);
                    self.framebuffer[dst..dst + row_len].copy_from_slice(&row);
                }
                self.dirty = true;
            }
            -1 => {} // DesktopSize pseudo-encoding: nothing to read
            other => bail!("unsupported VNC encoding {other}"),
        }
        Ok(())
    }
}
