//! Application log: decisions and errors as JSON Lines.
//!
//! Records tool approvals, dangerous flags, tool/LLM/config errors and panics;
//! never conversation bodies or secrets. One event per line, appended with
//! `O_APPEND`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use crate::app_dirs;
use crate::secret;

static ENABLED: AtomicBool = AtomicBool::new(false);
static LOG_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Enable the log and resolve its directory. Disabled by `--no-log`.
pub(crate) fn init(enabled: bool) -> Result<()> {
    if !enabled {
        ENABLED.store(false, Ordering::Relaxed);
        *LOG_DIR.lock().expect("app log lock poisoned") = None;
        return Ok(());
    }

    let dir = app_dirs::get()?.logs_dir();
    app_dirs::ensure_dir(&dir)?;
    *LOG_DIR.lock().expect("app log lock poisoned") = Some(dir);
    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// The log file for the current UTC day, when the log is enabled.
pub(crate) fn current_path() -> Option<PathBuf> {
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let dir = LOG_DIR.lock().expect("app log lock poisoned").clone()?;
    Some(dir.join(file_name(jiff::Timestamp::now())))
}

/// Append one event. Failures are ignored: logging must never break the app.
pub(crate) fn event(level: &str, name: &str, fields: &[(&str, serde_json::Value)]) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(dir) = LOG_DIR.lock().expect("app log lock poisoned").clone() else {
        return;
    };
    let log_enabled = ENABLED.load(Ordering::Relaxed);
    if !log_enabled {
        return;
    }

    let ts = jiff::Timestamp::now();
    let mut object = serde_json::Map::new();
    object.insert("ts".to_string(), serde_json::Value::String(ts.to_string()));
    object.insert(
        "level".to_string(),
        serde_json::Value::String(level.to_string()),
    );
    object.insert(
        "event".to_string(),
        serde_json::Value::String(name.to_string()),
    );
    for (key, value) in fields {
        object.insert((*key).to_string(), value.clone());
    }

    let mut value = serde_json::Value::Object(object);
    secret::mask_registered_with_url_json(&mut value);
    let mut line = value.to_string();
    line.push('\n');

    let path = dir.join(file_name(ts));
    if let Ok(mut file) = app_dirs::open_append(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Convenience for error events carrying a message.
pub(crate) fn error(name: &str, message: &str) {
    event(
        "error",
        name,
        &[("message", serde_json::Value::String(message.to_string()))],
    );
}

/// Route panics through the log, then run the default hook.
pub(crate) fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut object = serde_json::Map::new();
        object.insert(
            "message".to_string(),
            serde_json::Value::String(info.to_string()),
        );
        if let Some(location) = info.location() {
            object.insert(
                "location".to_string(),
                serde_json::Value::String(location.to_string()),
            );
        }
        event(
            "error",
            "panic",
            &[("detail", serde_json::Value::Object(object))],
        );
        // Kept on stdout with the other `[END]` status lines; the panic
        // diagnostic itself follows on stderr from the default hook.
        println!("[END] session: panic");
        default_hook(info);
    }));
}

fn file_name(ts: jiff::Timestamp) -> String {
    format!("agent.{}.jsonl", ts.strftime("%Y%m%d"))
}
