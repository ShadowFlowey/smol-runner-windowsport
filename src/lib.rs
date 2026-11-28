//! Shared code for the Alpine Launcher GUI and its Linux/WSL2 backend.
//!
//! The tiny `rfb-bridge` helper needs no dependencies at all, so all shared
//! modules are only built when the GUI or the backend feature is enabled.

#[cfg(any(feature = "gui", feature = "backend"))]
pub mod apps;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod config;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod event;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod protocol;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod sandbox;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod settings;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod updater;
#[cfg(any(feature = "gui", feature = "backend"))]
pub mod vnc;

#[cfg(all(unix, feature = "backend"))]
pub mod backend;
#[cfg(all(unix, any(feature = "gui", feature = "backend")))]
pub mod provision;
#[cfg(all(windows, feature = "gui"))]
pub mod wsl;
