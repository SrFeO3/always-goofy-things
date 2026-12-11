//! Read-only file utilities: `stat_file` and `diff_files`.
//!
//! `stat_file` reports lstat metadata (type, size, mode, mtime, symlink target)
//! and a text/binary/empty hint with a magic-number format guess. `diff_files`
//! renders a unified diff between two regular files. Both validate every path
//! with [`resolve_workspace_path`] and never follow or open symlinks, FIFOs, or
//! devices.

use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Result, anyhow};
use gix::diff::blob::UnifiedDiff;
use gix::diff::blob::unified_diff::{ConsumeBinaryHunk, ContextSize};
use gix::diff::blob::{Algorithm, InternedInput, diff_with_slider_heuristics};
use serde_json::{Map, Value, json};

use crate::tools::{MAX_FILE_SIZE, resolve_workspace_path, workspace_root_or_cwd};

/// Bytes inspected for the content/format hint in `stat_file`.
const HEAD_BYTES: u64 = 8192;
const MAX_PATHS: usize = 64;
const STAT_TRUNCATED_HINT: &str = "Result truncated; call again with fewer paths.";
const DIFF_TRUNCATED_HINT: &str = "Patch truncated; read the relevant ranges with read_file.";

fn invalid(msg: &str) -> anyhow::Error {
    anyhow!("[INVALID_ARGUMENTS] {msg}")
}

/// Entry point for the `stat_file` tool.
pub(crate) fn execute_stat_file(args: &Value, max_result_bytes: usize) -> Result<Value> {
    let paths = parse_paths(args)?;
    let root = workspace_root_or_cwd();
    let mut entries: Vec<Value> = paths.iter().map(|p| stat_entry(&root, p)).collect();

    let mut truncated = false;
    if max_result_bytes > 0 {
        let base = serde_json::to_vec(&json!({
            "entries": [],
            "truncated": true,
            "hint": STAT_TRUNCATED_HINT,
        }))
        .map(|v| v.len())
        .unwrap_or(0);
        let mut budget = max_result_bytes.saturating_sub(base);
        let mut keep = 0;
        for entry in &entries {
            let len = serde_json::to_vec(entry).map(|v| v.len()).unwrap_or(0) + 1;
            if len > budget {
                break;
            }
            budget -= len;
            keep += 1;
        }
        if keep < entries.len() {
            // Keep one entry so a caller can make progress.
            let new_len = keep.max(1);
            truncated = new_len < entries.len();
            entries.truncate(new_len);
        }
    }

    let mut result = Map::new();
    result.insert("entries".to_string(), Value::Array(entries));
    result.insert("truncated".to_string(), json!(truncated));
    if truncated {
        result.insert("hint".to_string(), json!(STAT_TRUNCATED_HINT));
    }
    Ok(Value::Object(result))
}

fn parse_paths(args: &Value) -> Result<Vec<String>> {
    let arr = match args.get("paths") {
        None => return Err(anyhow!("[MISSING_PARAMETER] paths is required")),
        Some(Value::Array(arr)) => arr,
        Some(_) => return Err(invalid("'paths' must be an array of strings.")),
    };
    if arr.is_empty() {
        return Err(invalid("'paths' must contain 1 to 64 entries."));
    }
    if arr.len() > MAX_PATHS {
        return Err(invalid("'paths' accepts at most 64 entries."));
    }
    let mut paths = Vec::with_capacity(arr.len());
    for item in arr {
        let path = item
            .as_str()
            .ok_or_else(|| invalid("'paths' entries must be strings."))?;
        paths.push(path.to_string());
    }
    Ok(paths)
}

/// Build one `entries` item. Failures are reported per entry so a batch keeps
/// returning the paths that succeed.
fn stat_entry(root: &Path, path: &str) -> Value {
    let mut entry = Map::new();
    entry.insert("path".to_string(), json!(path));

    let resolved = match resolve_workspace_path(root, path) {
        Ok(resolved) => resolved,
        Err(err) => {
            entry.insert("error".to_string(), json!(err.to_string()));
            return Value::Object(entry);
        }
    };

    // lstat the original path (not the resolved one) so a symlink is reported
    // as a symlink instead of its target.
    let lpath = root.join(path);
    let meta = match fs::symlink_metadata(&lpath) {
        Ok(meta) => meta,
        Err(_) => {
            entry.insert(
                "error".to_string(),
                json!("[INVALID_ARGUMENTS] Path does not exist or cannot be inspected."),
            );
            return Value::Object(entry);
        }
    };

    let file_type = meta.file_type();
    let kind = if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "directory"
    } else if file_type.is_file() {
        "file"
    } else {
        "other"
    };
    entry.insert("kind".to_string(), json!(kind));

    if kind == "file" || kind == "symlink" {
        entry.insert("size".to_string(), json!(meta.len()));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        entry.insert(
            "mode".to_string(),
            json!(format!("{:04o}", meta.permissions().mode() & 0o7777)),
        );
    }

    if let Some(modified) = format_modified(&meta) {
        entry.insert("modified".to_string(), json!(modified));
    }

    // `read_link` fails only if the entry changed between lstat and here (a
    // race); the entry still reports `kind: symlink` without a target.
    if kind == "symlink"
        && let Ok(target) = fs::read_link(&lpath)
    {
        entry.insert("target".to_string(), json!(target.to_string_lossy()));
    }

    if kind == "file" {
        match read_head(&resolved) {
            Ok(head) => {
                let (content, format) = classify_content(&head, path);
                entry.insert("content".to_string(), json!(content));
                if let Some(format) = format {
                    entry.insert("format".to_string(), json!(format));
                }
            }
            Err(_) => {
                entry.insert(
                    "error".to_string(),
                    json!("[FILE_READ_FAILED] Could not read file content."),
                );
            }
        }
    }

    Value::Object(entry)
}

fn format_modified(meta: &fs::Metadata) -> Option<String> {
    let modified = meta.modified().ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let ts = jiff::Timestamp::from_second(i64::try_from(secs).ok()?).ok()?;
    Some(ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(HEAD_BYTES).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Returns `(content, format)` for a regular file's first [`HEAD_BYTES`].
fn classify_content(head: &[u8], path: &str) -> (&'static str, Option<&'static str>) {
    if head.is_empty() {
        return ("empty", None);
    }
    if let Some(format) = detect_format(head) {
        return ("binary", Some(apply_zip_extension(format, path)));
    }
    if head.contains(&0) {
        return ("binary", None);
    }
    if is_utf8_prefix(head) {
        ("text", None)
    } else {
        ("binary", None)
    }
}

/// Valid UTF-8, allowing an incomplete multibyte char cut by the read cap.
fn is_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

fn detect_format(head: &[u8]) -> Option<&'static str> {
    fn has(head: &[u8], sig: &[u8]) -> bool {
        head.len() >= sig.len() && &head[..sig.len()] == sig
    }
    fn riff(head: &[u8], kind: &[u8]) -> bool {
        head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == kind
    }

    if has(head, b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if has(head, b"\xFF\xD8\xFF") {
        return Some("jpeg");
    }
    if has(head, b"GIF8") {
        return Some("gif");
    }
    if riff(head, b"WEBP") {
        return Some("webp");
    }
    if has(head, b"BM") {
        return Some("bmp");
    }
    if has(head, b"\x49\x49\x2A\x00") || has(head, b"\x4D\x4D\x00\x2A") {
        return Some("tiff");
    }
    if has(head, b"\x00\x00\x01\x00") {
        return Some("ico");
    }
    if has(head, b"%PDF-") {
        return Some("pdf");
    }
    if has(head, b"PK\x03\x04") || has(head, b"PK\x05\x06") || has(head, b"PK\x07\x08") {
        return Some("zip");
    }
    if has(head, b"\x1F\x8B") {
        return Some("gzip");
    }
    if has(head, b"BZh") {
        return Some("bzip2");
    }
    if has(head, b"\xFD7zXZ\x00") {
        return Some("xz");
    }
    if has(head, b"\x28\xB5\x2F\xFD") {
        return Some("zstd");
    }
    if has(head, b"\x37\x7A\xBC\xAF\x27\x1C") {
        return Some("7z");
    }
    if has(head, b"Rar!\x1A\x07") {
        return Some("rar");
    }
    if head.len() >= 262 && &head[257..262] == b"ustar" {
        return Some("tar");
    }
    if has(head, b"\x7FELF") {
        return Some("elf");
    }
    if has(head, b"\xFE\xED\xFA\xCE")
        || has(head, b"\xFE\xED\xFA\xCF")
        || has(head, b"\xCE\xFA\xED\xFE")
        || has(head, b"\xCF\xFA\xED\xFE")
    {
        return Some("macho");
    }
    if has(head, b"\xCA\xFE\xBA\xBE") {
        return Some(java_class_or_fat(head));
    }
    if has(head, b"\x00asm") {
        return Some("wasm");
    }
    if has(head, b"SQLite format 3\x00") {
        return Some("sqlite");
    }
    if riff(head, b"WAVE") {
        return Some("wav");
    }
    if has(head, b"OggS") {
        return Some("ogg");
    }
    if has(head, b"fLaC") {
        return Some("flac");
    }
    if head.len() >= 8 && &head[4..8] == b"ftyp" {
        return Some("mp4");
    }
    if has(head, b"\x1A\x45\xDF\xA3") {
        return Some("matroska");
    }
    if has(head, b"\x00\x01\x00\x00") || has(head, b"true") || has(head, b"typ1") {
        return Some("ttf");
    }
    if has(head, b"OTTO") {
        return Some("otf");
    }
    if has(head, b"wOFF") || has(head, b"wOF2") {
        return Some("woff");
    }
    if has(head, b"MZ") {
        return Some("pe");
    }
    None
}

/// `CA FE BA BE` is shared: a u16 major version of 45..=70 at offset 6 means a
/// Java class file; short files and other values are treated as a Mach-O fat
/// binary.
fn java_class_or_fat(head: &[u8]) -> &'static str {
    if head.len() >= 8 {
        let major = u16::from_be_bytes([head[6], head[7]]);
        if (45..=70).contains(&major) {
            return "java-class";
        }
    }
    "macho-fat"
}

fn apply_zip_extension(format: &'static str, path: &str) -> &'static str {
    if format != "zip" {
        return format;
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".docx") {
        "docx"
    } else if lower.ends_with(".xlsx") {
        "xlsx"
    } else if lower.ends_with(".pptx") {
        "pptx"
    } else {
        "zip"
    }
}

/// Entry point for the `diff_files` tool.
pub(crate) fn execute_diff_files(args: &Value, max_result_bytes: usize) -> Result<Value> {
    let old_path = required_str(args, "old_path")?.to_string();
    let new_path = required_str(args, "new_path")?.to_string();
    let context = parse_context(args)?;

    let root = workspace_root_or_cwd();
    let old_resolved = resolve_workspace_path(&root, &old_path)?;
    let new_resolved = resolve_workspace_path(&root, &new_path)?;
    let old_meta = regular_file_meta(&root, &old_path)?;
    let new_meta = regular_file_meta(&root, &new_path)?;
    if old_meta.len() > MAX_FILE_SIZE || new_meta.len() > MAX_FILE_SIZE {
        return Err(anyhow!("[FILE_TOO_LARGE] File exceeds the 10 MiB limit."));
    }

    let old_bytes = read_capped(&old_resolved)?;
    let new_bytes = read_capped(&new_resolved)?;

    let identical = old_bytes == new_bytes;
    let binary = !identical && (is_binary(&old_bytes) || is_binary(&new_bytes));

    let mut result = Map::new();
    result.insert("old_path".to_string(), json!(old_path));
    result.insert("new_path".to_string(), json!(new_path));
    result.insert("identical".to_string(), json!(identical));
    result.insert("binary".to_string(), json!(binary));

    if identical {
        result.insert("additions".to_string(), json!(0));
        result.insert("deletions".to_string(), json!(0));
        result.insert("patch".to_string(), json!(""));
        result.insert("truncated".to_string(), json!(false));
        return Ok(Value::Object(result));
    }
    if binary {
        result.insert("truncated".to_string(), json!(false));
        return Ok(Value::Object(result));
    }

    let input = InternedInput::new(old_bytes.as_slice(), new_bytes.as_slice());
    let diff = diff_with_slider_heuristics(Algorithm::Histogram, &input);
    let additions = diff.count_additions();
    let deletions = diff.count_removals();
    let consumer = ConsumeBinaryHunk::new(String::new(), "\n");
    // Inputs are valid UTF-8 here (binary content is rejected above), so the
    // `String` delegate cannot fail; this error is defensive only.
    let body = UnifiedDiff::new(
        &diff,
        &input,
        consumer,
        ContextSize::symmetrical(context as u32),
    )
    .consume()
    .map_err(|_| anyhow!("[FILE_READ_FAILED] Could not render the diff."))?;

    let mut patch = format!("--- {old_path}\n+++ {new_path}\n");
    patch.push_str(&body);
    if !patch.ends_with('\n') {
        patch.push('\n');
    }

    let mut truncated = false;
    if max_result_bytes > 0 {
        let escaped_full = serde_json::to_vec(&json!(patch))
            .map(|v| v.len().saturating_sub(2))
            .unwrap_or(usize::MAX);
        // Serialized size of everything except the patch content, including the
        // empty-patch quotes.
        let base = serde_json::to_vec(&json!({
            "old_path": old_path,
            "new_path": new_path,
            "identical": false,
            "binary": false,
            "additions": additions,
            "deletions": deletions,
            "patch": "",
            "truncated": true,
            "hint": DIFF_TRUNCATED_HINT,
        }))
        .map(|v| v.len())
        .unwrap_or(0);
        if base.saturating_add(escaped_full) > max_result_bytes {
            patch = truncate_patch(&patch, max_result_bytes.saturating_sub(base));
            truncated = true;
        }
    }

    result.insert("additions".to_string(), json!(additions));
    result.insert("deletions".to_string(), json!(deletions));
    result.insert("patch".to_string(), json!(patch));
    result.insert("truncated".to_string(), json!(truncated));
    if truncated {
        result.insert("hint".to_string(), json!(DIFF_TRUNCATED_HINT));
    }
    Ok(Value::Object(result))
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    match args.get(key) {
        None => Err(anyhow!("[MISSING_PARAMETER] {key} is required")),
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(invalid(&format!("'{key}' must be a string."))),
    }
}

fn parse_context(args: &Value) -> Result<usize> {
    match args.get("context") {
        None | Some(Value::Null) => Ok(3),
        Some(Value::Number(n)) => {
            let value = n
                .as_u64()
                .ok_or_else(|| invalid("'context' must be an integer between 0 and 10."))?;
            if value > 10 {
                return Err(invalid("'context' must be an integer between 0 and 10."));
            }
            Ok(value as usize)
        }
        Some(_) => Err(invalid("'context' must be an integer between 0 and 10.")),
    }
}

/// Reject symlinks, directories, FIFOs, devices, and sockets before opening.
fn regular_file_meta(root: &Path, path: &str) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(root.join(path))
        .map_err(|_| invalid("Path does not exist or cannot be inspected."))?;
    if !meta.file_type().is_file() {
        return Err(invalid("Path is not a regular file."));
    }
    Ok(meta)
}

fn read_capped(path: &Path) -> Result<Vec<u8>> {
    let file =
        fs::File::open(path).map_err(|_| anyhow!("[FILE_READ_FAILED] Could not read file."))?;
    let mut buf = Vec::new();
    file.take(MAX_FILE_SIZE + 1)
        .read_to_end(&mut buf)
        .map_err(|_| anyhow!("[FILE_READ_FAILED] Could not read file."))?;
    if buf.len() as u64 > MAX_FILE_SIZE {
        return Err(anyhow!("[FILE_TOO_LARGE] File exceeds the 10 MiB limit."));
    }
    Ok(buf)
}

/// Binary when the full content has a NUL byte or is not valid UTF-8.
fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// Largest whole-line prefix of `patch` whose JSON-escaped length fits
/// `budget` bytes.
fn truncate_patch(patch: &str, budget: usize) -> String {
    let mut kept = String::new();
    let mut used = 0usize;
    for line in patch.split_inclusive('\n') {
        let escaped = serde_json::to_string(line)
            .map(|s| s.len().saturating_sub(2))
            .unwrap_or(usize::MAX);
        if used.saturating_add(escaped) > budget {
            break;
        }
        used += escaped;
        kept.push_str(line);
    }
    kept
}

#[cfg(test)]
#[path = "tests/tools_fileinfo_test.rs"]
mod tools_fileinfo_test;
