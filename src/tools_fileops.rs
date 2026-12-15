//! Tools: `delete_file`, `move_file`.
//!
//! Deletes and moves single regular files inside the workspace. Paths must be
//! workspace-relative and outside `.git`; the source is checked with
//! `symlink_metadata` so directories, symlinks, FIFOs, and devices are rejected.

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::tools::{resolve_workspace_path, workspace_root_or_cwd};

fn invalid(msg: &str) -> anyhow::Error {
    anyhow!("[INVALID_ARGUMENTS] {msg}")
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    match args.get(key) {
        None => Err(anyhow!("[MISSING_PARAMETER] {key} is required")),
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(invalid(&format!("'{key}' must be a string."))),
    }
}

fn has_git_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(n) if n == OsStr::new(".git")))
}

/// Validate `path` with the shared workspace checks, reject `.git`, and return
/// the raw and canonicalized absolute paths.
fn checked_paths(root: &Path, path: &str) -> Result<(PathBuf, PathBuf)> {
    let resolved = resolve_workspace_path(root, path)?;
    let abs = root.join(path);
    if has_git_component(Path::new(path)) || has_git_component(&resolved) {
        return Err(anyhow!("[SECURITY_VIOLATION] Path must not be under .git."));
    }
    Ok((abs, resolved))
}

/// Reject missing paths and anything that is not a regular file (symlinks,
/// directories, FIFOs, devices, sockets).
fn ensure_regular_file(abs: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(abs)
        .map_err(|_| invalid(&format!("{label} does not exist or cannot be inspected.")))?;
    if !meta.file_type().is_file() {
        return Err(invalid(&format!("{label} is not a regular file.")));
    }
    Ok(())
}

/// Entry point for `delete_file`.
pub(crate) fn execute_delete_file(args: &Value) -> Result<Value> {
    let path = required_str(args, "path")?.to_string();
    let root = workspace_root_or_cwd();
    let (abs, _resolved) = checked_paths(&root, &path)?;
    ensure_regular_file(&abs, "path")?;
    fs::remove_file(&abs)
        .map_err(|e| anyhow!("[FILE_WRITE_FAILED] Could not delete '{}': {}", path, e))?;
    Ok(json!({ "path": path, "deleted": true }))
}

/// Entry point for `move_file`.
pub(crate) fn execute_move_file(args: &Value) -> Result<Value> {
    let old_path = required_str(args, "old_path")?.to_string();
    let new_path = required_str(args, "new_path")?.to_string();
    let root = workspace_root_or_cwd();
    let (old_abs, old_resolved) = checked_paths(&root, &old_path)?;
    let (new_abs, new_resolved) = checked_paths(&root, &new_path)?;
    if old_resolved == new_resolved {
        return Err(invalid("old_path and new_path are the same path."));
    }
    ensure_regular_file(&old_abs, "old_path")?;
    let Some(parent) = new_abs.parent() else {
        return Err(invalid("new_path has no parent directory."));
    };
    match fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return Err(invalid(
                "new_path parent directory does not exist or is not a directory.",
            ));
        }
    }
    match fs::symlink_metadata(&new_abs) {
        Ok(_) => return Err(invalid("new_path already exists.")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(invalid("new_path cannot be inspected.")),
    }
    fs::rename(&old_abs, &new_abs).map_err(|e| {
        anyhow!(
            "[FILE_WRITE_FAILED] Could not move '{}' to '{}': {}",
            old_path,
            new_path,
            e
        )
    })?;
    Ok(json!({
        "old_path": old_path,
        "new_path": new_path,
        "moved": true
    }))
}

#[cfg(test)]
#[path = "tests/tools_fileops_test.rs"]
mod tools_fileops_test;
