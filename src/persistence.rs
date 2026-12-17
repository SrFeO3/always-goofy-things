//! Session, statistics and archive persistence.
//!
//! ```text
//! sessions/<label>.last.jsonl        active session
//! sessions/<label>.previous.jsonl    previous completed session
//! stats/<label>.<YYYYMMDD>.jsonl     one LLM call per line, per day
//! archives/todo_<i>_<label>.<ts>.jsonl
//! ```
//!
//! Session files are append-only JSON Lines; `last` rotates to `previous` at
//! startup when it holds at least one user turn.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::attach::AttachedFile;
use crate::model::Message;

/// `<state>/sessions`.
pub(crate) fn sessions_dir() -> Result<PathBuf> {
    Ok(crate::app_dirs::get()?.sessions_dir())
}

/// `<state>/stats`.
fn stats_dir() -> Result<PathBuf> {
    Ok(crate::app_dirs::get()?.stats_dir())
}

/// `<state>/archives`.
fn archives_dir() -> Result<PathBuf> {
    Ok(crate::app_dirs::get()?.archives_dir())
}

/// Path to the current session file.
fn last_session_path(label: &str) -> Result<PathBuf> {
    Ok(sessions_dir()?.join(format!("{label}.last.jsonl")))
}

/// Path to the previous session file.
fn previous_session_path(label: &str) -> Result<PathBuf> {
    Ok(sessions_dir()?.join(format!("{label}.previous.jsonl")))
}

/// Marker: the active session contains (or contained) a registered secret and
/// must not be replayed to the LLM after masking.
fn last_taint_path(label: &str) -> Result<PathBuf> {
    Ok(sessions_dir()?.join(format!("{label}.last.tainted")))
}

/// Marker for the previous (restorable) session.
fn previous_taint_path(label: &str) -> Result<PathBuf> {
    Ok(sessions_dir()?.join(format!("{label}.previous.tainted")))
}

fn mark_tainted(path: &Path) -> Result<()> {
    crate::app_dirs::ensure_parent(path)?;
    let _file = crate::app_dirs::create_file(path)?;
    Ok(())
}

fn clear_taint(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Path to the stats file for one day (`<label>.<YYYYMMDD>.jsonl`).
fn stats_path(label: &str, day: &str) -> Result<PathBuf> {
    Ok(stats_dir()?.join(format!("{label}.{day}.jsonl")))
}

/// Kick off the todo-archive file for one task.
fn archive_path(label: &str, task_index: usize, ts: &str) -> Result<PathBuf> {
    Ok(archives_dir()?.join(format!("todo_{task_index}_{label}.{ts}.jsonl")))
}

/// Called once at startup.
///
/// - Read `<label>.last.jsonl`. If it contains meaningful conversation (>= 1
///   user turn), move it to `<label>.previous.jsonl` and start fresh.
/// - If empty or only the system prompt, just truncate it.
pub fn init_session(label: &str) -> Result<()> {
    let last_path = last_session_path(label)?;
    crate::app_dirs::ensure_parent(&last_path)?;
    let last_taint = last_taint_path(label)?;
    let prev_taint = previous_taint_path(label)?;

    if !last_path.exists() {
        clear_taint(&last_taint);
        crate::app_dirs::create_file(&last_path)?;
        return Ok(());
    }

    let restored = read_messages_from(&last_path)?;
    let has_user_turn = restored.iter().any(|m| m.role == "user");

    if has_user_turn {
        let prev_path = previous_session_path(label)?;
        std::fs::rename(&last_path, &prev_path).with_context(|| {
            format!(
                "Failed to move {} to {}",
                last_path.display(),
                prev_path.display()
            )
        })?;
        clear_taint(&prev_taint);
        if last_taint.exists() {
            std::fs::rename(&last_taint, &prev_taint).with_context(|| {
                format!(
                    "Failed to move {} to {}",
                    last_taint.display(),
                    prev_taint.display()
                )
            })?;
        }
        crate::app_dirs::create_file(&last_path)?;
        clear_taint(&last_taint);
    } else {
        crate::app_dirs::create_file(&last_path)?;
        clear_taint(&last_taint);
    }

    Ok(())
}

/// Serialize one `Message` to its JSONL line (the shared wire format for
/// append and rewrite). Registered secrets and URL credentials are masked
/// before the line is written.
fn serialize_message(message: &Message) -> Result<(String, bool)> {
    let mut json_val = serde_json::to_value(message)
        .with_context(|| format!("Failed to serialize message: role={}", message.role))?;

    // Inject local-only (#[serde(skip)]) fields manually: attached_files
    // metadata (path + attach_type; content stays out) and the session ID
    // (empty = legacy line, omitted so it stays byte-identical).
    if !message.session_id.is_empty() {
        json_val["session_id"] = serde_json::Value::String(message.session_id.clone());
    }
    if !message.attached_files.is_empty() {
        let files: Vec<serde_json::Value> = message
            .attached_files
            .iter()
            .map(|f| serde_json::to_value(f).expect("AttachedFile is serializable"))
            .collect();
        json_val["attached_files"] = serde_json::Value::Array(files);
    }

    let tainted = crate::secret::contains_registered_secret_json(&json_val);
    crate::secret::mask_registered_with_url_json(&mut json_val);
    let json = serde_json::to_string(&json_val)
        .with_context(|| format!("Failed to serialize message: role={}", message.role))?;
    Ok((json, tainted))
}

/// Append one `Message` as a JSON line to `<label>.last.jsonl`.
pub fn append_message_to_session(label: &str, message: &Message) -> Result<()> {
    let path = last_session_path(label)?;
    crate::app_dirs::ensure_parent(&path)?;
    let (json, tainted) = serialize_message(message)?;
    // Mark before appending so a crash/failure cannot leave a masked line
    // without the restore-refusal marker.
    if tainted {
        mark_tainted(&last_taint_path(label)?)?;
    }

    let mut file = crate::app_dirs::open_append(&path)?;
    writeln!(file, "{}", json)
        .with_context(|| format!("Failed to write to session file {}", path.display()))?;
    Ok(())
}

/// Overwrite `<label>.last.jsonl` with exactly `messages`, atomically.
pub fn rewrite_session(label: &str, messages: &[Message]) -> Result<()> {
    let path = last_session_path(label)?;
    crate::app_dirs::ensure_parent(&path)?;

    let mut content = String::new();
    let mut tainted = false;
    for m in messages {
        let (line, message_tainted) = serialize_message(m)?;
        tainted |= message_tainted;
        content.push_str(&line);
        content.push('\n');
    }

    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session"),
        std::process::id()
    ));
    std::fs::write(&tmp, content)
        .with_context(|| format!("Failed to write temp session file {}", tmp.display()))?;
    crate::app_dirs::set_mode(&tmp, 0o600)?;
    let marker = last_taint_path(label)?;
    if tainted {
        mark_tainted(&marker)?;
    }
    std::fs::rename(&tmp, &path).with_context(|| {
        format!(
            "Failed to replace {} with {}",
            path.display(),
            tmp.display()
        )
    })?;
    if !tainted {
        clear_taint(&marker);
    }

    Ok(())
}

/// Restore (copy) `<label>.previous.jsonl` into `<label>.last.jsonl` and
/// return the messages.
pub fn restore_previous_session(label: &str) -> Result<Vec<Message>> {
    let prev_path = previous_session_path(label)?;
    let prev_taint = previous_taint_path(label)?;

    if !prev_path.exists() {
        clear_taint(&prev_taint);
        return Ok(Vec::new());
    }
    if prev_taint.exists() {
        return Err(anyhow::anyhow!(
            "[SESSION_TAINTED] Previous session cannot be restored because it contains masked secret data."
        ));
    }

    let messages = read_messages_from(&prev_path)?;
    let last_path = last_session_path(label)?;
    crate::app_dirs::ensure_parent(&last_path)?;
    let mut source = std::fs::File::open(&prev_path)
        .with_context(|| format!("Failed to open {}", prev_path.display()))?;
    let mut destination = crate::app_dirs::create_file(&last_path)?;
    std::io::copy(&mut source, &mut destination)
        .with_context(|| format!("Failed to restore {}", last_path.display()))?;
    clear_taint(&last_taint_path(label)?);
    Ok(messages)
}

/// Archive a todo task's session to
/// `archives/todo_<i>_<label>.<YYYYMMDD-HHMMSS>.jsonl`.
pub fn archive_todo_session(label: &str, task_index: usize) -> Result<()> {
    let last_path = last_session_path(label)?;
    if !last_path.exists() {
        clear_taint(&last_taint_path(label)?);
        return Ok(());
    }

    let ts = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S").to_string();
    let archive_path = archive_path(label, task_index, &ts)?;
    crate::app_dirs::ensure_parent(&archive_path)?;
    // Keep an existing archive from the same second instead of overwriting it.
    if archive_path.exists() {
        let backup = archive_path.with_file_name(format!(
            "todo_{task_index}_{label}.{ts}-{}.jsonl",
            std::process::id()
        ));
        std::fs::rename(&archive_path, &backup).with_context(|| {
            format!(
                "Failed to move existing archive {} -> {}",
                archive_path.display(),
                backup.display()
            )
        })?;
    }
    std::fs::rename(&last_path, &archive_path).with_context(|| {
        format!(
            "Failed to archive session {} -> {}",
            last_path.display(),
            archive_path.display()
        )
    })?;
    clear_taint(&last_taint_path(label)?);

    Ok(())
}

/// Read messages from a JSONL file.
///
/// `attached_files` and `session_id` are `#[serde(skip)]`, so the raw JSON is
/// parsed first to restore them.
fn read_messages_from(path: &Path) -> Result<Vec<Message>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open session file {}", path.display()))?;

    let reader = BufReader::new(file);
    let mut messages = Vec::new();

    for (idx, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("Failed to read line {}", idx + 1))?;
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(val) => {
                let mut msg: Message = serde_json::from_value(val.clone())
                    .with_context(|| format!("Failed to parse message at line {}", idx + 1))?;

                if let Some(files) = val.get("attached_files").and_then(|v| v.as_array()) {
                    for f_val in files {
                        if let Ok(attached) = serde_json::from_value::<AttachedFile>(f_val.clone())
                        {
                            msg.attached_files.push(attached);
                        }
                    }
                }

                if let Some(sid) = val.get("session_id").and_then(|v| v.as_str()) {
                    msg.session_id = sid.to_string();
                }

                messages.push(msg);
            }
            Err(e) => {
                eprintln!(
                    "\x1b[93mWarning: Skipping malformed line {}: {} \x1b[0m",
                    idx + 1,
                    e
                );
            }
        }
    }

    Ok(messages)
}

/// Append one LLM call record to `stats/<label>.<YYYYMMDD>.jsonl`.
pub fn save_call_record(label: &str, rec: &crate::llm_stats::LlmCallRecord) -> Result<()> {
    let day = rec.timestamp.strftime("%Y%m%d").to_string();
    let path = stats_path(label, &day)?;
    crate::app_dirs::ensure_parent(&path)?;
    let json = serde_json::to_string(rec).context("Failed to serialize LLM call record")?;
    let mut file = crate::app_dirs::open_append(&path)?;
    writeln!(file, "{}", json)
        .with_context(|| format!("Failed to write to stats file {}", path.display()))?;
    Ok(())
}

/// Read every daily stats file for `label`, oldest day first.
///
/// Missing files yield an empty list; malformed lines are skipped with a
/// warning (matching `read_messages_from` behaviour).
pub fn load_stats(label: &str) -> Result<Vec<crate::llm_stats::LlmCallRecord>> {
    let dir = stats_dir()?;
    let prefix = format!("{label}.");
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                if name.starts_with(&prefix) && name.ends_with(".jsonl") {
                    Some(entry.path())
                } else {
                    None
                }
            })
            .collect(),
        Err(_) => return Ok(Vec::new()),
    };
    files.sort();

    let mut records = Vec::new();
    for path in files {
        let file = std::fs::File::open(&path)
            .with_context(|| format!("Failed to open stats file {}", path.display()))?;
        let reader = BufReader::new(file);
        for (idx, line) in reader.lines().enumerate() {
            let line = line.with_context(|| format!("Failed to read stats line {}", idx + 1))?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<crate::llm_stats::LlmCallRecord>(line) {
                Ok(rec) => records.push(rec),
                Err(e) => {
                    eprintln!(
                        "\x1b[93mWarning: Skipping malformed stats line {}: {} \x1b[0m",
                        idx + 1,
                        e
                    );
                }
            }
        }
    }
    Ok(records)
}

/// Apply retention to the state directory. Called once at startup.
pub(crate) fn prune_state() {
    let Ok(paths) = crate::app_dirs::get() else {
        return;
    };
    prune_dir(&paths.logs_dir(), 30, 100);
    prune_dir(&paths.stats_dir(), 90, 0);
    prune_dir(&paths.archives_dir(), 90, 200);
}

/// Delete `*.jsonl` files beyond `max_files` or older than `max_age_days`
/// (0 = no count limit). Best-effort: failures are ignored.
fn prune_dir(dir: &Path, max_age_days: u64, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let max_age = Duration::from_secs(max_age_days.saturating_mul(24 * 60 * 60));

    let mut files: Vec<(String, PathBuf, SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            if !name.ends_with(".jsonl") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((
                name,
                entry.path(),
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            ))
        })
        .collect();

    // Dated names sort chronologically.
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let excess = if max_files == 0 {
        0
    } else {
        files.len().saturating_sub(max_files)
    };
    for (index, (_, path, modified)) in files.iter().enumerate() {
        let over_cap = index < excess;
        let too_old = now.duration_since(*modified).is_ok_and(|age| age > max_age);
        if over_cap || too_old {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
#[path = "tests/persistence_test.rs"]
mod tests;
