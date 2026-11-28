//! Messages sent from background worker threads back to the GTK main loop.

pub enum UiEvent {
    /// Запущен второй экземпляр лаунчера.
    SecondInstance,
    /// Первый запуск на Windows: WSL2 и бэкенд подготовлены автоматически.
    Bootstrapped,
    /// WSL2 не найден — GUI предлагает установить его кнопкой.
    WslMissing,
    /// Найден новый релиз на GitHub.
    UpdateAvailable {
        version: String,
        notes: String,
        url: String,
    },
    /// Архив обновления скачан, можно перезапускаться.
    UpdateReady { zip: std::path::PathBuf },
    /// Human readable status line.
    Status(String),
    /// Value in 0.0 ..= 1.0, or -1.0 for an indeterminate activity.
    Progress(f64),
    /// Non-fatal diagnostic line shown in the log view.
    Log(String),
    /// A fresh full framebuffer from the sandboxed display (RGBA8888).
    Frame {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// The backend's TCP VNC bridge is listening (Windows/WSL2 path only).
    /// The GUI responds by connecting and emitting `Started` once connected.
    Ready,
    /// The sandbox is up and the VNC display is connected.
    Started {
        handle: crate::sandbox::SandboxHandle,
        input: crate::vnc::VncInput,
    },
    /// The sandbox process exited.
    Exited(i32),
    /// The operation failed; carries a displayable error.
    Error(String),
}
