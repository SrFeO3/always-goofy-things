//! Tools: `read_file`, `write_file`, `str_replace_editor`, `list_directory`.
//!
//! Reads, writes, edits, and lists workspace files. `str_replace_editor` uses
//! an exact match first, then whitespace-tolerant fuzzy fallbacks.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Result, anyhow};
use base64::Engine as _;
use regex::Regex;
use serde_json::json;

use crate::file::{self, FileType};
use crate::path_policy::{PathPolicy, resolve_read_path, validate_read_path, validate_write_path};
use crate::tools::{MAX_FILE_SIZE, workspace_root, workspace_root_or_cwd};
use crate::tools_fuzzy::{
    build_full_fuzzy_pattern, build_full_skip_blank_pattern, build_space_fuzzy_pattern,
    build_tab_fuzzy_pattern, build_tab_skip_blank_pattern,
};

/// Slice `lines[start-1..end]` (1-based inclusive) and cap the joined text to
/// `max_bytes` (`0` = unlimited), ending on a line boundary.
///
/// Returns `(content, last_included_line, capped, partial_line)`. `partial_line`
/// is true only when the first line alone exceeds the cap, in which case
/// `content` is a UTF-8-safe prefix of that line.
pub(crate) fn slice_lines_capped(
    lines: &[&str],
    start: usize,
    end: usize,
    max_bytes: usize,
) -> (String, usize, bool, bool) {
    if max_bytes == 0 {
        return (lines[(start - 1)..end].join("\n"), end, false, false);
    }
    let mut out = String::new();
    let mut last = start - 1;
    let mut first = true;
    for (idx, line) in lines.iter().enumerate().take(end).skip(start - 1) {
        let sep = if first { 0 } else { 1 };
        if out.len() + sep + line.len() > max_bytes {
            if first {
                let mut cut = max_bytes.min(line.len());
                while cut > 0 && !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.push_str(&line[..cut]);
                last = idx;
                return (out, last + 1, true, true);
            }
            return (out, last + 1, true, false);
        }
        if !first {
            out.push('\n');
        }
        out.push_str(line);
        first = false;
        last = idx;
    }
    (out, last + 1, false, false)
}

/// Cap `text` to `max_bytes` (`0` = unlimited) on a UTF-8 boundary.
fn cap_text_bytes(text: String, max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 || text.len() <= max_bytes {
        return (text, false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].to_string(), true)
}

fn ensure_read_size(len: usize, max_bytes: usize, path: &str) -> Result<()> {
    if max_bytes > 0 && len > max_bytes {
        return Err(anyhow!(
            "[FILE_TOO_LARGE] read_file output for '{}' is {} bytes (limit: {}). \
             Use a smaller file or raise --max-tool-result-bytes.",
            path,
            len,
            max_bytes
        ));
    }
    Ok(())
}

pub(crate) fn execute_read_file_with_limit(
    args: &serde_json::Value,
    max_result_bytes: usize,
) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
    validate_read_path(workspace_root(), path)?;

    let metadata = fs::metadata(path)
        .map_err(|e| anyhow!("[FILE_READ_FAILED] Could not stat '{}': {}", path, e))?;
    if !metadata.is_file() {
        return Err(anyhow!(
            "[INVALID_ARGUMENTS] '{}' is not a regular file.",
            path
        ));
    }
    if metadata.len() > MAX_FILE_SIZE {
        return Err(anyhow!("[FILE_TOO_LARGE] File exceeds 10MB limit"));
    }

    let file_type = file::classify_file(path);

    match file_type {
        FileType::Text => {
            let content = fs::read_to_string(path)
                .map_err(|e| anyhow!("[FILE_READ_FAILED] Could not read '{}': {}", path, e))?;
            let lines: Vec<&str> = content.lines().collect();
            let total_lines = lines.len();

            // start/end are 1-based inclusive; invalid ranges are rejected
            // (never clamped) so the LLM can correct them instead of getting
            // a silently widened or empty slice.
            let start = args["start"].as_u64().map(|v| v as usize).unwrap_or(1);
            let requested_end = args["end"]
                .as_u64()
                .map(|v| v as usize)
                .unwrap_or(total_lines);
            if start < 1
                || start > requested_end
                || start > total_lines
                || requested_end > total_lines
            {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] Invalid line range: start/end must satisfy 1 <= start <= end <= total (total lines: {})",
                    total_lines
                ));
            }

            let range_truncated = start > 1 || requested_end < total_lines;
            let (sliced_content, end, capped, partial_line) =
                slice_lines_capped(&lines, start, requested_end, max_result_bytes);
            let mut result = json!({
                "path": path,
                "start": start,
                "end": end,
                "total": total_lines,
                "unit": "lines",
                "content": sliced_content,
                "truncated": range_truncated || capped
            });
            if capped {
                result["hint"] = json!(if partial_line {
                    format!(
                        "Line {} exceeds --max-tool-result-bytes ({}); use search_text for large single-line files.",
                        start, max_result_bytes
                    )
                } else {
                    format!(
                        "Output capped at {} bytes; continue with start={}.",
                        max_result_bytes,
                        end + 1
                    )
                });
            }
            Ok(result)
        }
        FileType::Image { mime } => {
            reject_range(args)?;
            let data_url = file::convert_image_to_data_url(path)
                .map_err(|e| anyhow!("[FILE_READ_FAILED] {}", e))?;
            ensure_read_size(data_url.len(), max_result_bytes, path)?;
            Ok(json!({
                "path": path,
                "content_type": "image",
                "mime": mime,
                "content": data_url
            }))
        }
        FileType::Audio { format } => {
            reject_range(args)?;
            let (_format, b64) = file::convert_audio_to_base64(path)
                .map_err(|e| anyhow!("[FILE_READ_FAILED] {}", e))?;
            let mime = audio_format_to_mime(&format);
            ensure_read_size(b64.len(), max_result_bytes, path)?;
            Ok(json!({
                "path": path,
                "content_type": "audio",
                "mime": mime,
                "content": b64
            }))
        }
        FileType::Document { mime } if mime == "application/pdf" => {
            let total = crate::file_pdf::pdf_page_count(path)
                .map_err(|e| anyhow!("[FILE_READ_FAILED] {}", e))?;
            let start = args["start"].as_u64().map(|v| v as usize).unwrap_or(1);
            let end = args["end"].as_u64().map(|v| v as usize).unwrap_or(total);
            if start < 1 || start > end || start > total || end > total {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] Invalid page range: start/end must satisfy 1 <= start <= end <= total (total pages: {})",
                    total
                ));
            }
            let result = crate::file_pdf::extract_text_from_pdf(path, Some((start, end)))
                .map_err(|e| anyhow!("[FILE_READ_FAILED] {}", e))?;
            let (text, capped) = cap_text_bytes(result.text, max_result_bytes);
            let mut out = json!({
                "path": path,
                "start": result.start,
                "end": result.end,
                "total": result.page_count,
                "unit": "pages",
                "content": text,
                "truncated": result.start > 1 || result.end < result.page_count || capped
            });
            if capped {
                out["hint"] = json!(format!(
                    "Output capped at {} bytes; narrow the page range.",
                    max_result_bytes
                ));
            }
            Ok(out)
        }
        FileType::Document { mime } => {
            reject_range(args)?;
            let bytes = fs::read(path)
                .map_err(|e| anyhow!("[FILE_READ_FAILED] Could not read '{}': {}", path, e))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            ensure_read_size(b64.len(), max_result_bytes, path)?;
            Ok(json!({
                "path": path,
                "content_type": "pdf",
                "mime": mime,
                "content": b64
            }))
        }
    }
}

/// Test helper: unlimited read (the tool path always supplies a limit).
#[cfg(test)]
pub(crate) fn execute_read_file(args: &serde_json::Value) -> Result<serde_json::Value> {
    execute_read_file_with_limit(args, 0)
}

/// Reject start/end for file types without a range concept: images, audio,
/// and non-PDF documents are always read in full.
fn reject_range(args: &serde_json::Value) -> Result<(), anyhow::Error> {
    if args.get("start").is_some() || args.get("end").is_some() {
        return Err(anyhow!(
            "[INVALID_ARGUMENTS] start/end only apply to text and PDF files; this file is read in full"
        ));
    }
    Ok(())
}

fn audio_format_to_mime(format: &str) -> &str {
    match format {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

pub(crate) fn execute_write_file(args: &serde_json::Value) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
    let content = args["content"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] content is required"))?;

    validate_write_path(workspace_root(), path)?;

    if content.len() as u64 > MAX_FILE_SIZE {
        return Err(anyhow!("[FILE_TOO_LARGE] File content exceeds 10MB limit"));
    }
    let bytes = atomic_write_with_dir(path, content)
        .map_err(|e| anyhow!("[FILE_WRITE_FAILED] '{}': {}", path, e))?;

    Ok(json!({
        "path": path,
        "bytes_written": bytes
    }))
}

fn atomic_write_with_dir(path: &str, content: &str) -> Result<usize> {
    let p = std::path::Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = format!(
        "{}.tmp.{}",
        path,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );

    let mut temp = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    if let Err(e) = temp.write_all(content.as_bytes()) {
        drop(temp);
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    drop(temp);

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    Ok(content.len())
}

/// Build a concise mismatch report showing why fuzzy match was needed.
/// For whitespace-only diffs, reports per-line indentation shortages/excesses.
pub(crate) fn build_fuzzy_mismatch_report(provided: &str, actual: &str) -> serde_json::Value {
    // --- Whitespace-only diff: analyze per-line indentation & spacing ---
    let p_lines: Vec<&str> = provided.lines().collect();
    let a_lines: Vec<&str> = actual.lines().collect();

    let mut line_issues: Vec<serde_json::Value> = Vec::new();
    let max_lines = p_lines.len().max(a_lines.len());

    for i in 0..max_lines {
        let p_line = p_lines.get(i).unwrap_or(&"");
        let a_line = a_lines.get(i).unwrap_or(&"");

        if p_line == a_line {
            continue; // identical line, skip
        }

        let line_num = i + 1;

        // Compare leading whitespace (indentation)
        let p_leading = p_line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();
        let a_leading = a_line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();

        // Compare trailing whitespace
        let p_trailing = p_line
            .chars()
            .rev()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();
        let a_trailing = a_line
            .chars()
            .rev()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();

        // Compare internal spacing: count whitespace runs between non-whitespace tokens
        // Strip leading/trailing first, then split to get only internal gaps
        let p_trimmed = p_line.trim_matches(|c| c == ' ' || c == '\t');
        let a_trimmed = a_line.trim_matches(|c| c == ' ' || c == '\t');
        let p_internal_ws: Vec<usize> = p_trimmed
            .split(|c: char| !c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().count())
            .collect();
        let a_internal_ws: Vec<usize> = a_trimmed
            .split(|c: char| !c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().count())
            .collect();
        let mut line_map: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();

        if p_leading != a_leading {
            line_map.insert(
                format!("{}", line_num),
                json!({ "expected_lead": a_leading, "your_lead": p_leading }),
            );
        }

        if p_trailing != a_trailing {
            let entry = line_map.entry(format!("{}", line_num)).or_insert(json!({}));
            entry
                .as_object_mut()
                .unwrap()
                .insert("expected_trail".to_string(), json!(a_trailing));
            entry
                .as_object_mut()
                .unwrap()
                .insert("your_trail".to_string(), json!(p_trailing));
        }

        if p_internal_ws != a_internal_ws {
            // Report each differing internal gap
            let min_w = p_internal_ws.len().min(a_internal_ws.len());
            for j in 0..min_w {
                if p_internal_ws[j] != a_internal_ws[j] {
                    let gap_key = format!("internal_gap_{}", j + 1);
                    let entry = line_map.entry(format!("{}", line_num)).or_insert(json!({}));
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert(format!("expected_{}", gap_key), json!(a_internal_ws[j]));
                    entry
                        .as_object_mut()
                        .unwrap()
                        .insert(format!("your_{}", gap_key), json!(p_internal_ws[j]));
                }
            }
            if p_internal_ws.len() != a_internal_ws.len() {
                let entry = line_map.entry(format!("{}", line_num)).or_insert(json!({}));
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("expected_gap_count".to_string(), json!(a_internal_ws.len()));
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("your_gap_count".to_string(), json!(p_internal_ws.len()));
            }
        }

        if line_map.is_empty() {
            // Lines differ only in newline style or tabs-vs-spaces
            line_map.insert(
                format!("{}", line_num),
                json!({ "note": "unspecified whitespace difference" }),
            );
        }

        for (line_key, data) in line_map {
            line_issues.push(json!({
                "line": line_key,
                "numerical_diff": data,
            }));
        }
    }

    // Detect extra/missing lines (newline mismatch)
    let p_line_count = p_lines.len();
    let a_line_count = a_lines.len();
    let mut newline_issues: Vec<String> = Vec::new();
    if p_line_count != a_line_count {
        let diff = a_line_count as i32 - p_line_count as i32;
        if diff > 0 {
            newline_issues.push(format!(
                "missing {} line(s): provided {} line(s) but file has {} line(s)",
                diff, p_line_count, a_line_count
            ));
        } else {
            newline_issues.push(format!(
                "extra {} line(s): provided {} line(s) but file has {} line(s)",
                -diff, p_line_count, a_line_count
            ));
        }
    } // Build combined issues     // Flatten all issues into a single array
    let mut all_issues: Vec<serde_json::Value> = Vec::new();
    all_issues.extend(line_issues);
    for issue in &newline_issues {
        all_issues.push(json!({
            "line": "extra_line",
            "issues": [issue],
        }));
    }

    json!({
         "kind": "invalid_whitespace_or_indentation",
         "total_lines_compared": max_lines,
         "line_issues": all_issues,
         "hint": "CRITICAL: Fuzzy match applied due to wrong spaces/indentation. Next time, you MUST run `read_file` first and copy the target lines character-for-character to ensure a 100% exact match.",
    })
}

/// str_replace_editor execution.
pub(crate) fn execute_str_replace(args: &serde_json::Value) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
    let old_str = args["old_string"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] old_string is required"))?;
    let new_str = args["new_string"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] new_string is required"))?;

    validate_write_path(workspace_root(), path)?;

    let metadata = fs::metadata(path)
        .map_err(|e| anyhow!("[FILE_READ_FAILED] Could not stat '{}': {}", path, e))?;
    if !metadata.is_file() {
        return Err(anyhow!(
            "[INVALID_ARGUMENTS] '{}' is not a regular file.",
            path
        ));
    }
    if metadata.len() > MAX_FILE_SIZE {
        return Err(anyhow!("[FILE_TOO_LARGE] File exceeds 10MB limit"));
    }

    let content = fs::read_to_string(path)
        .map_err(|e| anyhow!("[FILE_READ_FAILED] Could not read '{}': {}", path, e))?;

    // --- Step 1: Try exact match first (single occurrence) ---
    if content.matches(old_str).count() == 1 {
        let new_content = content.replace(old_str, new_str);
        atomic_write_with_dir(path, &new_content)
            .map_err(|e| anyhow!("[FILE_WRITE_FAILED] '{}': {}", path, e))?;
        return Ok(json!({
            "path": path,
            "occurrences_replaced": 1,
            "match_type": "exact_match"
        }));
    }

    // --- Step 2: Space-fuzzy match (horizontal whitespace only, no tabs/newlines) ---
    let space_fuzzy_pattern = build_space_fuzzy_pattern(old_str);
    if let Ok(re) = Regex::new(&space_fuzzy_pattern) {
        match try_fuzzy_replace(&content, &re, old_str, new_str, path, "space_fuzzy_match") {
            Ok(res) => return Ok(res),
            Err(e)
                if e.to_string().contains("AMBIGUOUS_MATCH")
                    || e.to_string().contains("TOOL_DENIED") =>
            {
                return Err(e);
            }
            _ => {} // Continue to next stage if NO_MATCH
        }
    }

    // --- Step 3: Tab-fuzzy match (horizontal whitespace: spaces + tabs) ---
    let tab_fuzzy_pattern = build_tab_fuzzy_pattern(old_str);
    if let Ok(re) = Regex::new(&tab_fuzzy_pattern) {
        match try_fuzzy_replace(&content, &re, old_str, new_str, path, "tab_fuzzy_match") {
            Ok(res) => return Ok(res),
            Err(e)
                if e.to_string().contains("AMBIGUOUS_MATCH")
                    || e.to_string().contains("TOOL_DENIED") =>
            {
                return Err(e);
            }
            _ => {} // Continue to next stage if NO_MATCH
        }
    }

    // --- Step 3.5: Tab-fuzzy + blank-line tolerant (space/tab-only blank lines ignored) ---
    let tab_skip_blank_pattern = build_tab_skip_blank_pattern(old_str);
    if !tab_skip_blank_pattern.is_empty()
        && let Ok(re) = Regex::new(&tab_skip_blank_pattern)
    {
        match try_fuzzy_replace(
            &content,
            &re,
            old_str,
            new_str,
            path,
            "tab_skip_blank_match",
        ) {
            Ok(res) => return Ok(res),
            Err(e)
                if e.to_string().contains("AMBIGUOUS_MATCH")
                    || e.to_string().contains("TOOL_DENIED") =>
            {
                return Err(e);
            }
            _ => {}
        }
    }

    // --- Step 4: Full fuzzy match (all whitespace incl. line breaks + \r\n / \n differences) ---
    let full_pattern = build_full_fuzzy_pattern(old_str);
    if let Ok(re) = Regex::new(&full_pattern) {
        match try_fuzzy_replace(&content, &re, old_str, new_str, path, "full_fuzzy_match") {
            Ok(res) => return Ok(res),
            Err(e)
                if e.to_string().contains("AMBIGUOUS_MATCH")
                    || e.to_string().contains("TOOL_DENIED") =>
            {
                return Err(e);
            }
            _ => {} // Final stage, let it fall through to the final NO_MATCH error
        }
    }

    // --- Step 4.5: Full-fuzzy + blank-line tolerant (space/tab-only blank lines ignored) ---
    let full_skip_blank_pattern = build_full_skip_blank_pattern(old_str);
    if !full_skip_blank_pattern.is_empty()
        && let Ok(re) = Regex::new(&full_skip_blank_pattern)
    {
        match try_fuzzy_replace(
            &content,
            &re,
            old_str,
            new_str,
            path,
            "full_skip_blank_match",
        ) {
            Ok(res) => return Ok(res),
            Err(e)
                if e.to_string().contains("AMBIGUOUS_MATCH")
                    || e.to_string().contains("TOOL_DENIED") =>
            {
                return Err(e);
            }
            _ => {}
        }
    }

    // All fallbacks were exhausted - old_string truly isn't in file.
    let escape_hint =
        crate::tools_fuzzy::escape_mismatch_feedback(old_str, new_str, path, &content);
    Err(anyhow!(
        "[NO_MATCH] old_string not found in '{}' after trying exact / space-fuzzy / tab-fuzzy / tab-blank-skip / full-fuzzy / full-blank-skip stages{}",
        path,
        escape_hint
            .map(|h| format!("\n\n{}", h))
            .unwrap_or_default(),
    ))
}

/// Shared helper for fuzzy replace attempts (used by tab_fuzzy and full_fuzzy steps).
fn try_fuzzy_replace(
    content: &str,
    re: &Regex,
    old_str: &str,
    new_str: &str,
    path: &str,
    match_type: &str,
) -> Result<serde_json::Value> {
    let matches: Vec<_> = re.find_iter(content).collect();

    if matches.is_empty() {
        return Err(anyhow!("[NO_MATCH] old_string not found in '{}'", path));
    }
    if matches.len() > 1 {
        return Err(anyhow!(
            "[AMBIGUOUS_MATCH] Multiple matches found ({}). Be more specific.",
            matches.len()
        ));
    }
    let actual_matched = matches[0].as_str();
    let new_content = re
        .replace(content, |_caps: &regex::Captures| new_str.to_string())
        .to_string();
    atomic_write_with_dir(path, &new_content)
        .map_err(|e| anyhow!("[FILE_WRITE_FAILED] '{}': {}", path, e))?;

    // Build a mismatch report
    let mismatch_report = build_fuzzy_mismatch_report(old_str, actual_matched);

    let match_message = match match_type {
        "space_fuzzy_match" => "Space count mismatch: matched by allowing flexible space runs.",
        "tab_fuzzy_match" => {
            "Tab/Space mismatch: matched by treating tabs and spaces as equivalent."
        }
        "tab_skip_blank_match" => {
            "Tab/Space mismatch (blank-line tolerant): blank lines ignored for matching."
        }
        "full_fuzzy_match" => {
            "Line break/Structure mismatch: matched by ignoring all whitespace and newlines."
        }
        "full_skip_blank_match" => {
            "Full fuzzy (blank-line tolerant): whitespace flexible, blank lines ignored."
        }
        _ => "Fuzzy match applied.",
    };

    Ok(json!({
         "path": path,
         "occurrences_replaced": 1,
         "match_type": match_type,
         "match_message": match_message,
         "fuzzy_match_detail": mismatch_report
    }))
}

const LIST_DIR_DEFAULT_LIMIT: usize = 200;
const LIST_DIR_MAX_LIMIT: usize = 1000;
/// Safety cap on entries examined per call, bounding pathological trees.
const LIST_DIR_MAX_VISITED: usize = 100_000;
/// Reserved hint budget for `--max-tool-result-bytes`. Sized for the
/// next_offset hint with a max-u64 offset; the longer no-entries hint omits
/// next_offset, so this reserve remains conservative.
const LIST_DIR_HINT_RESERVE: &str =
    "Results truncated; continue with offset=18446744073709551615 or narrow the path.";

/// Entry-kind filter for `list_directory`.
#[derive(Clone, Copy, Default)]
enum ListEntryType {
    File,
    Directory,
    #[default]
    Both,
}

/// DFS pre-order accumulator for `list_directory`. Children are visited in
/// name order at each level, so the output is sorted by relative path.
struct ListWalk {
    include_hidden: bool,
    recursive: bool,
    offset: usize,
    limit: usize,
    /// Filtered entries seen so far (used to apply `offset`).
    index: usize,
    /// Directory entries examined (bounds work on huge trees).
    visited: usize,
    hit_cap: bool,
    entries: Vec<serde_json::Value>,
    name_starts_with: Option<String>,
    name_ends_with: Option<String>,
    name_contains: Option<String>,
    exclude_dirs: Vec<String>,
    entry_type: ListEntryType,
    policy: PathPolicy,
}

impl ListWalk {
    /// True once `limit + 1` entries are buffered (enough to report truncation)
    /// or the visited cap was hit.
    fn has_enough(&self) -> bool {
        self.entries.len() > self.limit || self.hit_cap
    }

    /// Recursively walk `dir`. When `strict` is set (the top-level call), read
    /// errors are returned; deeper unreadable entries are skipped so a single
    /// permission error does not discard the whole listing.
    fn walk(&mut self, dir: &Path, prefix: &str, strict: bool) -> Result<()> {
        if self.has_enough() {
            return Ok(());
        }

        let read_dir = match fs::read_dir(dir) {
            Ok(read_dir) => read_dir,
            Err(_) if strict => {
                return Err(anyhow!("[DIRECTORY_READ_FAILED] Could not read directory."));
            }
            Err(_) => return Ok(()),
        };

        let mut children = Vec::new();
        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) if strict => {
                    return Err(anyhow!(
                        "[DIRECTORY_READ_FAILED] Could not read directory entry."
                    ));
                }
                Err(_) => continue,
            };
            self.visited += 1;
            if self.visited > LIST_DIR_MAX_VISITED {
                self.hit_cap = true;
                return Ok(());
            }
            if !self.include_hidden && entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            children.push(entry);
        }
        children.sort_by_key(|a| a.file_name());

        for entry in children {
            if self.policy.excludes_abs(&entry.path()) {
                continue;
            }
            let name = entry.file_name();
            let base: &str = &name.to_string_lossy();
            let rel = format!("{}{}", prefix, base);
            let is_dir = match entry.file_type() {
                Ok(file_type) => file_type.is_dir(),
                Err(_) if strict => {
                    return Err(anyhow!(
                        "[DIRECTORY_READ_FAILED] Could not read entry type."
                    ));
                }
                Err(_) => continue,
            };
            // Excluded directories are skipped entirely: neither listed
            // nor descended into (they still count toward the visit cap).
            if is_dir && self.exclude_dirs.iter().any(|d| d.as_str() == base) {
                continue;
            }
            // Name and kind filters apply to the listed entries, not to
            // traversal: a filtered-out directory is still descended into
            // (e.g. ends_with ".rs" must look inside "src").
            let name_ok = self
                .name_starts_with
                .as_ref()
                .is_none_or(|s| base.starts_with(s.as_str()))
                && self
                    .name_ends_with
                    .as_ref()
                    .is_none_or(|s| base.ends_with(s.as_str()))
                && self
                    .name_contains
                    .as_ref()
                    .is_none_or(|s| base.contains(s.as_str()));
            let kind_ok = match self.entry_type {
                ListEntryType::Both => true,
                ListEntryType::File => !is_dir,
                ListEntryType::Directory => is_dir,
            };
            if name_ok && kind_ok {
                // Size is only meaningful for files; directories omit it.
                let size = if is_dir {
                    None
                } else {
                    match entry.metadata() {
                        Ok(metadata) => Some(metadata.len()),
                        Err(_) if strict => {
                            return Err(anyhow!(
                                "[DIRECTORY_READ_FAILED] Could not read file metadata."
                            ));
                        }
                        Err(_) => continue,
                    }
                };

                if self.index >= self.offset {
                    let mut item = json!({
                        "name": rel.clone(),
                        "type": if is_dir { "directory" } else { "file" },
                    });
                    if let Some(size) = size {
                        item["size"] = json!(size);
                    }
                    self.entries.push(item);
                }
                self.index += 1;
                if self.has_enough() {
                    return Ok(());
                }
            }
            // Symlinked directories report as files and are never followed,
            // which also prevents traversal cycles.
            if self.recursive && is_dir {
                self.walk(&entry.path(), &format!("{}/", rel), false)?;
                if self.has_enough() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Optional basename filter for `list_directory`: missing/null/empty means
/// no filtering. Values match the entry name only, so a `/` is rejected to
/// keep the name-only contract explicit (a path belongs in `path`).
fn parse_name_filter(args: &serde_json::Value, key: &str) -> Result<Option<String>> {
    match &args[key] {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) if s.is_empty() => Ok(None),
        serde_json::Value::String(s) if s.contains('/') => Err(anyhow!(
            "[INVALID_ARGUMENTS] '{key}' matches the entry name only; must not contain '/'."
        )),
        serde_json::Value::String(s) => Ok(Some(s.clone())),
        _ => Err(anyhow!("[INVALID_ARGUMENTS] '{key}' must be a string.")),
    }
}

/// Directory basenames to skip entirely in `list_directory`.
fn parse_exclude_dirs(value: &serde_json::Value) -> Result<Vec<String>> {
    match value {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Array(items) => {
            if items.len() > 20 {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] 'exclude_dirs' accepts at most 20 entries."
                ));
            }
            let mut dirs = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    anyhow!("[INVALID_ARGUMENTS] 'exclude_dirs' entries must be strings.")
                })?;
                if s.is_empty() || s.contains('/') || s == "." || s == ".." {
                    return Err(anyhow!(
                        "[INVALID_ARGUMENTS] 'exclude_dirs' entries must be plain directory names."
                    ));
                }
                dirs.push(s.to_string());
            }
            Ok(dirs)
        }
        _ => Err(anyhow!(
            "[INVALID_ARGUMENTS] 'exclude_dirs' must be an array of strings."
        )),
    }
}

fn parse_entry_type(value: &serde_json::Value) -> Result<ListEntryType> {
    match value {
        serde_json::Value::Null => Ok(ListEntryType::Both),
        serde_json::Value::String(s) => match s.as_str() {
            "file" => Ok(ListEntryType::File),
            "directory" => Ok(ListEntryType::Directory),
            "both" => Ok(ListEntryType::Both),
            _ => Err(anyhow!(
                "[INVALID_ARGUMENTS] 'entry_type' must be one of: file, directory, both."
            )),
        },
        _ => Err(anyhow!(
            "[INVALID_ARGUMENTS] 'entry_type' must be one of: file, directory, both."
        )),
    }
}

pub(crate) fn execute_list_directory(
    args: &serde_json::Value,
    max_result_bytes: usize,
) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
    let root = workspace_root_or_cwd();
    let target = resolve_read_path(&root, path)?;
    let include_hidden = args["include_hidden"].as_bool().unwrap_or(false);
    let recursive = args["recursive"].as_bool().unwrap_or(false);
    let offset = usize::try_from(args["offset"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(LIST_DIR_DEFAULT_LIMIT as u64)
        .clamp(1, LIST_DIR_MAX_LIMIT as u64) as usize;
    let name_starts_with = parse_name_filter(args, "file_name_starts_with")?;
    let name_ends_with = parse_name_filter(args, "file_name_ends_with")?;
    let name_contains = parse_name_filter(args, "file_name_contains")?;
    let exclude_dirs = parse_exclude_dirs(&args["exclude_dirs"])?;
    let entry_type = parse_entry_type(&args["entry_type"])?;

    let filters_active = name_starts_with.is_some()
        || name_ends_with.is_some()
        || name_contains.is_some()
        || !exclude_dirs.is_empty()
        || !matches!(entry_type, ListEntryType::Both);
    let mut walk = ListWalk {
        include_hidden,
        recursive,
        offset,
        limit,
        index: 0,
        visited: 0,
        hit_cap: false,
        entries: Vec::new(),
        name_starts_with,
        name_ends_with,
        name_contains,
        exclude_dirs,
        entry_type,
        policy: PathPolicy::for_root(&root),
    };
    walk.walk(&target, "", true)?;

    let mut entries = walk.entries;
    let mut truncated = entries.len() > limit || walk.hit_cap;
    entries.truncate(limit);

    // Final guard: keep the serialized result within --max-tool-result-bytes.
    if max_result_bytes > 0 {
        let base = serde_json::to_vec(&json!({
            "path": path,
            "entries": [],
            "truncated": true,
            "next_offset": u64::MAX,
            "hint": LIST_DIR_HINT_RESERVE,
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
            // Always keep one entry so a caller can make progress.
            let new_len = keep.max(1);
            let trimmed = new_len < entries.len();
            entries.truncate(new_len);
            if trimmed {
                truncated = true;
            }
        }
    }

    let next_offset = if truncated && !entries.is_empty() {
        Some(offset.saturating_add(entries.len()))
    } else {
        None
    };

    let mut result = serde_json::Map::new();
    result.insert("path".to_string(), json!(path));
    result.insert("entries".to_string(), json!(entries));
    result.insert("truncated".to_string(), json!(truncated));
    if let Some(next_offset) = next_offset {
        result.insert("next_offset".to_string(), json!(next_offset));
        result.insert(
            "hint".to_string(),
            json!(format!(
                "Results truncated; continue with offset={next_offset} or narrow the path."
            )),
        );
    } else if truncated {
        result.insert(
            "hint".to_string(),
            json!(if filters_active {
                "No entries returned within the visit cap; narrow the path or loosen the filters / exclusions."
            } else {
                "Listing too large; narrow the path."
            }),
        );
    }
    Ok(json!(result))
}
