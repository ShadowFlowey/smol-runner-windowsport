//! Shared code for the Alpine Launcher GUI and its Linux/WSL2 backend.

pub mod apps;
pub mod config;
pub mod event;
pub mod protocol;
pub mod sandbox;
pub mod vnc;

#[cfg(all(unix, feature = "backend"))]
pub mod backend;
#[cfg(unix)]
pub mod provision;
#[cfg(windows)]
pub mod wsl;
