//! Крошечный статичный помощник внутри WSL: мостит Unix-сокет VNC к
//! stdin/stdout процесса wsl.exe. Никаких TCP-портов и localhost-forwarding.
//!
//! Фреймы stdout (гость → GUI): 0x00 + u32 BE длина + данные.
//! Фреймы stdin (GUI → гость): 0x00 + u32 BE + RFB-данные,
//!                             0x01 + u32 BE + команда (например "stop").
//! Обычные JSON-события bash-бэкенда начинаются с `{` и не конфликтуют.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

fn read_exact_or_break<R: Read>(reader: &mut R, buf: &mut [u8]) -> bool {
    reader.read_exact(buf).is_ok()
}

fn main() {
    let socket_path = match std::env::args().nth(1) {
        Some(path) => path,
        None => {
            eprintln!("usage: rfb-bridge <unix-socket> [control-file]");
            std::process::exit(2);
        }
    };
    let control_path = std::env::args().nth(2).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut guest = loop {
        match UnixStream::connect(&socket_path) {
            Ok(stream) => break stream,
            Err(e) => {
                if Instant::now() >= deadline {
                    eprintln!("VNC socket {socket_path} never appeared: {e}");
                    std::process::exit(1);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    };

    let mut to_gui = guest.try_clone().expect("dup unix socket");
    thread::spawn(move || {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match to_gui.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let len = (n as u32).to_be_bytes();
                    let ok = out
                        .write_all(&[0])
                        .and_then(|_| out.write_all(&len))
                        .and_then(|_| out.write_all(&buf[..n]))
                        .and_then(|_| out.flush());
                    if ok.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let stdin = io::stdin();
    let mut input = stdin.lock();
    loop {
        let mut tag = [0u8; 1];
        if !read_exact_or_break(&mut input, &mut tag) {
            break;
        }
        let mut len_bytes = [0u8; 4];
        if !read_exact_or_break(&mut input, &mut len_bytes) {
            break;
        }
        let len = u32::from_be_bytes(len_bytes) as usize;
        if len > 16 * 1024 * 1024 {
            break;
        }
        let mut payload = vec![0u8; len];
        if !read_exact_or_break(&mut input, &mut payload) {
            break;
        }
        match tag[0] {
            0 => {
                if guest.write_all(&payload).is_err() || guest.flush().is_err() {
                    break;
                }
            }
            1 => {
                if !control_path.is_empty() {
                    if let Ok(mut file) = OpenOptions::new()
                        .append(true)
                        .create(true)
                        .open(&control_path)
                    {
                        let _ = file.write_all(&payload);
                        let _ = file.write_all(b"\n");
                    }
                }
            }
            _ => {}
        }
    }
}
