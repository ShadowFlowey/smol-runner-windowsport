//! Line-delimited JSON protocol between the Windows GUI and the Linux/WSL
//! backend. Every line on the backend's stdout is exactly one `BackendEvent`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BackendEvent {
    /// Human readable status line (shown in the progress page).
    Status { text: String },
    /// Non-fatal diagnostic line (shown in the log view).
    Log { text: String },
    /// 0.0 ..= 1.0, negative for an indeterminate activity.
    Progress { value: f64 },
    /// The TCP VNC bridge and the control port are listening.
    Ready,
    /// The sandbox process exited.
    Exited { code: i32 },
    /// Fatal error; the backend exits right after sending this.
    Error { text: String },
}

impl BackendEvent {
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"event":"error","text":"failed to serialize backend event"}"#.to_string()
        })
    }

    pub fn from_line(line: &str) -> Option<Self> {
        serde_json::from_str(line).ok()
    }
}
