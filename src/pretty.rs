//! Pretty UI rendering for tool execution.
//!
//! Provides a more user-friendly and human-readable CLI experience
//! during the tool calling process.
//!
//! # Pretty-Printed Tools
//!
//! - `read_file`: Read a file's content, optionally within a specific line range.
//!     - Preview: Show the target path (1 line)
//!     - Success: File size, range, head/tail preview (mime and size for images/audio); adds `, truncated` and a hint when capped (1-2 lines)
//!     - Error: Error reason (1 line)
//! - `write_file`: Create a new file or overwrite an existing one with full content.
//!     - Arguments view (existing UI): Shorten `content` for a compact CLI display.
//!     - Preview: Show a modern, single-pane red/green code diff for user confirmation (multi-line)
//!     - Success: File size and path (1 line)
//!     - Error: Error reason (1 line)
//! - `str_replace_editor`: Replace specific text blocks in a file for code modification.
//!     - Arguments view (existing UI): Shorten `old_string` and `new_string` for a compact CLI display.
//!     - Preview: Show a modern, single-pane red/green code diff for user confirmation (multi-line), on preview error, show full `old_string` and `new_string` with error message.
//!     - Success: Modification summary with changed line numbers and match stage label (1 line)
//!     - Error: Error reason (1 line)
//! - `replace_text`: Replace every regex match across workspace files.
//!     - Preview: Show the pattern, replacement, scope, and `[dry run]` (1 line)
//!     - Success: Changed files with counts and a total (multi-line)
//!     - Error: Error reason (1 line)
//! - `search_text`: Search for text patterns across files in the workspace.
//!     - Preview: Show the pattern, path, and `[files only]` mode (1 line)
//!     - Success: Minimal, `grep`-like terminal output; adds `, truncated` and a hint when capped (multi-line)
//!     - Error: Error reason (1 line)
//! - `list_directory`: List the contents of a directory to explore the project structure.
//!     - Preview: Show the target path plus active scope and filters (1 line)
//!     - Success: Minimal, `ls`-like terminal output; adds `, truncated` and a hint when capped (multi-line)
//!     - Error: Error reason (1 line)
//! - `execute_bash`: Run terminal commands to perform development tasks.
//!     - Preview: Show the command to be executed (1 line)
//!     - Success: Minimal terminal output (multi-line)
//!     - Error: Error reason (1 line)
//! - `fetch_web`: Fetch and extract text content from a specified URL.
//!     - Preview: Show the target URL (1 line)
//!     - Success: Extracted size plus a head/tail preview (1 line)
//!     - Error: Error reason (1 line)
//! - `mini_python_interpreter`: Run a sandboxed Python program in the workspace.
//!     - Preview: Full numbered source, like the `write_file` code preview (multi-line)
//!     - Success: status and stdout/stderr byte summary (1 line)
//!     - Error: error code and message (1 line)
//! - `calc`: Evaluate mathematical expressions.
//!     - Preview: First 3 expressions, then `(+N more)` (1 line)
//!     - Success: One `[id] expr = result` line per expression (multi-line)
//!     - Error: One line per failed expression, or the whole-call error (multi-line)
//! - `data_search` / `data_schema`: Query a remote database (rendering in `pretty_data`).
//!     - Preview: The SQL query, or the target table for `data_schema` (1 line)
//!     - Success: Compact, column-aligned table, or `[0 rows]` (multi-line)
//!     - Error: Error reason (1 line)
//! - `kb_search` / `kb_schema` / `kb_read` / `kb_insert` / `kb_update` (feature `kb`, rendering in `pretty_kb`).
//!     - Preview: One `-- KB ...` line describing the target (1 line)
//!     - Success: Up to 5 CSV lines, or a status summary with counts (multi-line)
//!     - Error: Error reason (1 line)

use serde_json::{Value, json};

use crate::model::ToolCall;
use crate::pretty_data;
#[cfg(feature = "kb")]
use crate::pretty_kb;
use crate::startup::{
    BG_GREEN, BG_RED, C_GRAY, C_GREEN, C_RED, C_YELLOW, EMPTY, ERASE_LINE, HDR_GREEN, HDR_RED,
    RESET,
};
use crate::tools_fuzzy::{
    build_full_fuzzy_pattern, build_full_skip_blank_pattern, build_space_fuzzy_pattern,
    build_tab_fuzzy_pattern, build_tab_skip_blank_pattern,
};

fn truncate_str(s: &str, limit: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= limit * 2 + 3 {
        return s.to_string();
    }
    let first: String = s.chars().take(limit).collect();
    let last: String = s.chars().skip(char_count - limit).collect();
    format!("{}...{}", first, last)
}

fn walk(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(truncate_str(s, 10)),
        Value::Array(arr) => {
            if arr.len() <= 2 {
                Value::Array(arr.iter().map(walk).collect())
            } else {
                let first = walk(&arr[0]);
                let last = walk(arr.last().unwrap());
                Value::Array(vec![first, Value::String("...".to_string()), last])
            }
        }
        Value::Object(map) => {
            let new_map = map
                .iter()
                .map(|(k, v)| (k.clone(), walk(v)))
                .collect::<serde_json::Map<String, Value>>();
            Value::Object(new_map)
        }
        Value::Null => Value::Null,
        Value::Bool(b) => Value::Bool(*b),
        Value::Number(n) => Value::Number(n.clone()),
    }
}

/// Truncate long string values and compress oversized arrays in result JSON for concise display.
/// Walks the entire JSON tree immutably (never mutates `original`), truncating strings over
/// 10 chars and capping arrays at max 3 elements (first, ..., last). Returns a new JSON string.
pub fn truncate(original: &Value) -> String {
    let truncated = walk(original);
    serde_json::to_string(&truncated).unwrap_or_else(|_| original.to_string())
}

// A single line of diff output.
#[derive(Debug, Clone)]
enum DiffLine {
    /// Unchanged context line
    Context(String),
    /// Removed line (from old_string)
    Removed(String),
    /// Added line (from new_string)
    Added(String),
}

fn compute_diff(old_lines: &[&str], new_lines: &[&str]) -> Vec<DiffLine> {
    let m = old_lines.len();
    let n = new_lines.len();

    // Build LCS table
    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in 1..=m {
        for j in 1..=n {
            if old_lines[i - 1] == new_lines[j - 1] {
                dp[i][j] = dp[i - 1][j - 1] + 1;
            } else {
                dp[i][j] = dp[i - 1][j].max(dp[i][j - 1]);
            }
        }
    }

    // Backtrack to produce diff
    let mut result = Vec::new();
    let (mut i, mut j) = (m, n);
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && old_lines[i - 1] == new_lines[j - 1] {
            result.push(DiffLine::Context(old_lines[i - 1].to_string()));
            i -= 1;
            j -= 1;
        } else if j > 0 && (i == 0 || dp[i][j - 1] >= dp[i - 1][j]) {
            result.push(DiffLine::Added(new_lines[j - 1].to_string()));
            j -= 1;
        } else {
            result.push(DiffLine::Removed(old_lines[i - 1].to_string()));
            i -= 1;
        }
    }

    result.reverse();
    result
}

fn show_diff_preview(path: &str, start_line: usize, diff: Vec<DiffLine>, match_type: Option<&str>) {
    println!();
    let match_label = match match_type {
        Some("exact_match") => format!("[{}exact{}] {}", C_GREEN, RESET, "Perfect match."),
        Some("space_fuzzy_match") => format!(
            "[{}space_fuzzy{}] {}",
            C_YELLOW, RESET, "Space count mismatch"
        ),
        Some("tab_fuzzy_match") => {
            format!("[{}tab_fuzzy{}] {}", C_YELLOW, RESET, "Tab/Space mismatch")
        }
        Some("full_fuzzy_match") => format!(
            "[{}fuzzy{}] {}",
            C_RED, RESET, "Line break/Structure mismatch"
        ),
        Some(_) => String::new(),
        None => String::new(),
    };
    if match_label.is_empty() {
        println!("-- Code Preview: {} --", path);
    } else {
        println!("-- Code Preview: {} {} --", path, match_label);
    }

    let mut old_cur = start_line;
    let mut new_cur = start_line;
    let mut added = 0;
    let mut removed = 0;

    for d in &diff {
        const ADD: &str = " +";
        const DEL: &str = " -";
        const NOP: &str = "  ";
        match d {
            DiffLine::Context(c) => {
                println!(
                    " {}{:<5}{}{:<5} {}{} {}{}{}",
                    C_GRAY, old_cur, C_GRAY, new_cur, RESET, NOP, EMPTY, c, RESET
                );
                old_cur += 1;
                new_cur += 1;
            }
            DiffLine::Removed(c) => {
                removed += 1;
                println!(
                    " {}{:<5}{}{:<5} {}{} {}{}{}",
                    HDR_RED, old_cur, EMPTY, EMPTY, BG_RED, DEL, ERASE_LINE, c, RESET
                );
                old_cur += 1;
            }
            DiffLine::Added(c) => {
                added += 1;
                println!(
                    " {}{:<5}{}{:<5} {}{} {}{}{}",
                    HDR_GREEN, EMPTY, EMPTY, new_cur, BG_GREEN, ADD, ERASE_LINE, c, RESET
                );
                new_cur += 1;
            }
        }
    }

    println!(
        "\n[{}+{}{}, {}-{}{}]",
        C_GREEN, added, RESET, C_RED, removed, RESET
    );
}

// Print a numbered source preview for tools that run code instead of editing a file.
fn show_code_preview(label: &str, code: &str) {
    println!();
    println!("-- Code Preview: {} --", label);
    let mut line_no = 0;
    for line in code.lines() {
        line_no += 1;
        println!(" {}{:<5}{} {}", C_GRAY, line_no, RESET, line);
    }
    println!(
        "\n[{} line{}]",
        line_no,
        if line_no == 1 { "" } else { "s" }
    );
}

fn group_diff(input: &[DiffLine]) -> Vec<DiffLine> {
    let mut result = Vec::new();
    let mut removed_buf: Vec<&DiffLine> = Vec::new();

    for item in input {
        match item {
            DiffLine::Removed(_) => removed_buf.push(item),
            _ => {
                if !removed_buf.is_empty() {
                    result.extend(removed_buf.drain(..).cloned());
                }
                result.push(item.clone());
            }
        }
    }
    if !removed_buf.is_empty() {
        result.extend(removed_buf.into_iter().cloned());
    }
    result
}

fn compute_str_replace_diff(args: &Value) -> Option<(String, usize, Vec<DiffLine>, String)> {
    let obj = args.as_object()?;
    let path = obj.get("path")?.as_str()?.to_string();
    let old_s = obj.get("old_string")?.as_str()?;
    let new_s = obj.get("new_string")?.as_str()?;

    if old_s == new_s {
        return None;
    }

    let content = std::fs::read_to_string(&path).ok()?;
    let file_lines: Vec<&str> = content.lines().collect();
    let old_lines: Vec<&str> = old_s.lines().collect();

    // Try exact line-by-line match first
    let mut start: Option<usize> = None;
    for i in 0..file_lines.len() {
        if i + old_lines.len() > file_lines.len() {
            break;
        }
        let mut matched = true;
        for (j, old_l) in old_lines.iter().enumerate() {
            if file_lines[i + j] != *old_l {
                matched = false;
                break;
            }
        }
        if matched {
            start = Some(i);
            break;
        }
    }

    if let Some(start_pos) = start {
        let end = start_pos + old_lines.len();
        let new_lines: Vec<&str> = new_s.lines().collect();
        let diff = group_diff(&compute_diff(&old_lines, &new_lines));

        let ctx_before = ((start_pos as i32).saturating_sub(2)).max(0) as usize;
        let ctx_after = (end + 3).min(file_lines.len());

        let mut result: Vec<DiffLine> = Vec::new();
        for l in file_lines.iter().take(start_pos).skip(ctx_before) {
            result.push(DiffLine::Context(l.to_string()));
        }
        result.extend(diff);
        for line in file_lines.iter().take(ctx_after).skip(end) {
            result.push(DiffLine::Context(line.to_string()));
        }
        // start_line: first visible row number in the preview (before context padding).
        let visible_start = ctx_before.saturating_add(start_pos);
        let line_num = visible_start + 1;
        return Some((path, line_num, result, "exact_match".to_string()));
    }

    // Step 2: Space-fuzzy match - only horizontal space count variation ([ ]*)
    let space_fuzzy_pattern = build_space_fuzzy_pattern(old_s);
    if let Ok(space_re) = regex::Regex::new(&space_fuzzy_pattern)
        && let Some(res) = try_fuzzy_diff(
            &path,
            &content,
            &space_re,
            old_s,
            new_s,
            &file_lines,
            "space_fuzzy_match",
        )
    {
        return Some(res);
    }

    // Step 3: Tab-fuzzy match - tabs in old_s become [ \t]* (space/tab mix)
    let tab_fuzzy_pattern = build_tab_fuzzy_pattern(old_s);
    if let Ok(tab_re) = regex::Regex::new(&tab_fuzzy_pattern)
        && let Some(res) = try_fuzzy_diff(
            &path,
            &content,
            &tab_re,
            old_s,
            new_s,
            &file_lines,
            "tab_fuzzy_match",
        )
    {
        return Some(res);
    }

    // Step 3.5: Tab-fuzzy + blank-line tolerant
    let tab_skip_blank_pattern = build_tab_skip_blank_pattern(old_s);
    if !tab_skip_blank_pattern.is_empty()
        && let Ok(tab_skip_re) = regex::Regex::new(&tab_skip_blank_pattern)
        && let Some(res) = try_fuzzy_diff(
            &path,
            &content,
            &tab_skip_re,
            old_s,
            new_s,
            &file_lines,
            "tab_skip_blank_match",
        )
    {
        return Some(res);
    }

    // Step 4: Full fuzzy match - all whitespace fully flexible
    let full_pattern = build_full_fuzzy_pattern(old_s);
    let re = match regex::Regex::new(&full_pattern) {
        Ok(r) => r,
        Err(_) => {
            println!("{}Could not match old_string in: {}{}", C_RED, path, RESET);
            println!("  old: {}{}{}", HDR_RED, old_s, RESET);
            println!("  new: {}{}{}", HDR_GREEN, new_s, RESET);
            return None;
        }
    };

    if let Some(res) = try_fuzzy_diff(
        &path,
        &content,
        &re,
        old_s,
        new_s,
        &file_lines,
        "full_fuzzy_match",
    ) {
        return Some(res);
    }

    // Step 4.5: Full-fuzzy + blank-line tolerant
    let full_skip_blank_pattern = build_full_skip_blank_pattern(old_s);
    if !full_skip_blank_pattern.is_empty()
        && let Ok(full_skip_re) = regex::Regex::new(&full_skip_blank_pattern)
        && let Some(res) = try_fuzzy_diff(
            &path,
            &content,
            &full_skip_re,
            old_s,
            new_s,
            &file_lines,
            "full_skip_blank_match",
        )
    {
        return Some(res);
    }

    println!("{}Could not match old_string in: {}{}", C_RED, path, RESET);
    println!("  old: {}{}{}", HDR_RED, old_s, RESET);
    println!("  new: {}{}{}", HDR_GREEN, new_s, RESET);
    if let Some(hint) = crate::tools_fuzzy::escape_mismatch_feedback(old_s, new_s, &path, &content)
    {
        println!("{}{}{}", C_YELLOW, hint, RESET);
    }
    None
}

/// Try to fuzzy-match `old_s` in `content` using the given regex,
/// and return a diff preview tuple if a unique match is found.
fn try_fuzzy_diff(
    file_path: &str,
    content: &str,
    re: &regex::Regex,
    _old_s: &str,
    new_s: &str,
    file_lines: &[&str],
    match_type_str: &str,
) -> Option<(String, usize, Vec<DiffLine>, String)> {
    let matches: Vec<_> = re.find_iter(content).collect();
    if matches.is_empty() || matches.len() > 1 {
        return None;
    }

    let m = &matches[0];
    let matched_text = &content[m.start()..m.end()];
    let matched_lines: Vec<&str> = matched_text.lines().collect();
    let start_line_num = content[..m.start()].chars().filter(|c| *c == '\n').count();
    let end_line_num = start_line_num + matched_lines.len();

    let new_lines: Vec<&str> = new_s.lines().collect();
    let diff = group_diff(&compute_diff(matched_lines.as_slice(), &new_lines));

    let ctx_before = ((start_line_num as i32).saturating_sub(2)).max(0) as usize;
    let ctx_after = (end_line_num + 3).min(file_lines.len());

    let mut result: Vec<DiffLine> = Vec::new();
    for l in file_lines.iter().take(start_line_num).skip(ctx_before) {
        result.push(DiffLine::Context(l.to_string()));
    }
    result.extend(diff);
    for line in file_lines.iter().take(ctx_after).skip(end_line_num) {
        result.push(DiffLine::Context(line.to_string()));
    }

    // start_line: position of first line shown in `result`, accounting for context padding.
    let start_line = ctx_before + 1;
    Some((
        file_path.to_string(),
        start_line,
        result,
        match_type_str.to_string(),
    ))
}

fn compute_replace_lines(path: &str, args: &Value) -> Option<(u64, u64)> {
    let new_s = args.get("new_string")?.as_str()?;
    let content = std::fs::read_to_string(path).ok()?;
    let pos = content.find(new_s)?;
    let start_line = content[..pos].chars().filter(|c| *c == '\n').count() as u64 + 1;
    let new_lines = new_s.chars().filter(|c| *c == '\n').count() as u64;
    let end_line = start_line + new_lines;
    Some((start_line, end_line))
}

/// Compact label for a `str_replace_editor` result `match_type` tag.
fn match_stage_label(match_type: Option<&str>) -> String {
    match match_type {
        Some("exact_match") => format!("[{}exact{}] {}", C_GREEN, RESET, "Perfect match."),
        Some("space_fuzzy_match") => format!(
            "[{}space_fuzzy{}] {}",
            C_GREEN, RESET, "Space-only fuzzy match."
        ),
        Some("tab_fuzzy_match") => format!(
            "[{}tab_fuzzy{}] {}",
            C_YELLOW, RESET, "Tab characters detected in indents."
        ),
        Some("full_fuzzy_match") => format!(
            "[{}fuzzy{}] {}",
            C_RED, RESET, "Major mismatch in line breaks or structure. "
        ),
        Some("tab_skip_blank_match") => format!(
            "[{}tab_skip_blank{}] {}",
            C_YELLOW, RESET, "Tab/Space mismatch, blank lines ignored."
        ),
        Some("full_skip_blank_match") => format!(
            "[{}full_skip_blank{}] {}",
            C_RED, RESET, "Major mismatch, blank lines ignored."
        ),
        _ => String::new(),
    }
}

pub fn pretty_print_result(name: &str, result: &Value, args_json: Option<&Value>) {
    // calc returns a JSON array (one element per expression), unlike the
    // object-returning tools below.
    if name == "calc" {
        pretty_print_calc_result(result);
        return;
    }
    let obj = match result.as_object() {
        Some(o) => o,
        None => {
            println!("\x1b[90mResult:\x1b[0m {}", result);
            return;
        }
    };

    // The reasoning loop already reports the failure; only suppress the
    // success-shaped summary here (the message would repeat verbatim).
    if crate::compat_provider::tool_error_message(result).is_some() {
        println!("{}[error]{}", C_RED, RESET);
        return;
    }

    match name {
        "read_file" => {
            let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let content = obj.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let bytes = content.len() as u64;
            // Image/audio results carry an encoded payload instead of a range.
            if let Some(kind) = obj.get("content_type").and_then(|v| v.as_str()) {
                let mime = obj.get("mime").and_then(|v| v.as_str()).unwrap_or(kind);
                println!("[{}, {} bytes ({})]", mime, bytes, path);
                return;
            }
            let total = obj.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            let start = obj.get("start").and_then(|v| v.as_u64()).unwrap_or(0);
            let end = obj.get("end").and_then(|v| v.as_u64()).unwrap_or(0);
            let unit = obj.get("unit").and_then(|v| v.as_str()).unwrap_or("lines");
            let trimmed = content.trim();
            let first = truncate_str(trimmed.split('\n').next().unwrap_or(""), 20);
            let last = {
                let lines: Vec<&str> = trimmed.lines().collect();
                truncate_str(lines.last().unwrap_or(&"").trim_end_matches('\n'), 20)
            };
            let (prefix, total_label) = if unit == "pages" {
                ("P", "pages")
            } else {
                ("L", "lines")
            };
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "[{} bytes, {}{}-{}{} (file total: {} {}) ({}){}] {} ... {}",
                bytes,
                prefix,
                start,
                prefix,
                end,
                total,
                total_label,
                path,
                if truncated { ", truncated" } else { "" },
                first,
                last
            );
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "write_file" => {
            let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let bytes = obj
                .get("bytes_written")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!("[{} bytes ({})]", bytes, path);
        }
        "delete_file" => {
            let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            println!("[deleted ({})]", path);
        }
        "move_file" => {
            let old = obj.get("old_path").and_then(|v| v.as_str()).unwrap_or("?");
            let new = obj.get("new_path").and_then(|v| v.as_str()).unwrap_or("?");
            println!("[moved ({} -> {})]", old, new);
        }
        "str_replace_editor" => {
            let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("?");

            // Extract the match stage tag from the result JSON
            let match_type = obj.get("match_type").and_then(|v| v.as_str());

            // Try to compute changed line numbers from the file and args
            let line_range = if let Some(aj) = args_json {
                compute_replace_lines(path, aj)
            } else {
                None
            };
            let match_label = match_stage_label(match_type);

            match line_range {
                Some((start_l, end_l)) => {
                    println!("[L{}-L{}: {} ({})]", start_l, end_l, match_label, path);
                }
                None => {
                    println!("[: {} ({})]", match_label, path);
                }
            }
        }
        "search_text" => {
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let truncated_suffix = if truncated { ", truncated" } else { "" };
            if let Some(files) = obj.get("files").and_then(|v| v.as_array()) {
                for file in files {
                    println!(" - {}", file.as_str().unwrap_or("?"));
                }
                let total = obj
                    .get("total_files")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(files.len() as u64);
                println!(
                    "[{} file{}{}]",
                    total,
                    if total != 1 { "s" } else { "" },
                    truncated_suffix
                );
            } else {
                let matches_arr = obj.get("matches").and_then(|v| v.as_array());
                let total = obj
                    .get("total_matches")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(m) = matches_arr {
                    for m in m {
                        let path = m.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                        let line = m.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
                        let text = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        println!(" - {}:{}:{}", path, line, text);
                    }
                }
                println!(
                    "[{} match{}{}]",
                    total,
                    if total != 1 { "es" } else { "" },
                    truncated_suffix
                );
            }
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "replace_text" => {
            let changed = obj
                .get("files_changed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let replacements = obj
                .get("replacements")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if let Some(files) = obj.get("files").and_then(|v| v.as_array()) {
                for file in files {
                    let path = file.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                    let hits = file
                        .get("replacements")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    println!(" - {} ({})", path, hits);
                }
            }
            let suffix = if obj
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                " (dry run)"
            } else {
                ""
            };
            println!(
                "[{} {} in {} {}{}]",
                replacements,
                if replacements == 1 {
                    "replacement"
                } else {
                    "replacements"
                },
                changed,
                if changed == 1 { "file" } else { "files" },
                suffix
            );
            for error in obj
                .get("errors")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                let path = error.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                let message = error.get("error").and_then(|v| v.as_str()).unwrap_or("");
                println!("{}! {}: {}{}", C_RED, path, message, RESET);
            }
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "list_directory" => {
            let entries = obj.get("entries").and_then(|v| v.as_array());
            if let Some(entries) = entries {
                for e in entries {
                    let name = e.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                    let kind = e.get("type").and_then(|v| v.as_str()).unwrap_or("?");
                    let suffix = match kind {
                        "directory" => "/",
                        "symlink" => "@",
                        _ => "",
                    };
                    println!(" - {}{}", name, suffix);
                }
            }
            let count = entries.map(|e| e.len()).unwrap_or(0);
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "[{} item{}{}]",
                count,
                if count != 1 { "s" } else { "" },
                if truncated { ", truncated" } else { "" }
            );
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "execute_bash" => {
            let exit = obj.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
            let stdout = obj.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
            let stderr = obj.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
            if !stdout.is_empty() {
                println!("{}stdout:{}", C_GRAY, RESET);
                for line in stdout.lines() {
                    println!("{}", line);
                }
                if !stdout.ends_with('\n') {
                    println!();
                }
            }
            if !stderr.is_empty() {
                println!("{}stderr:{}", C_GRAY, RESET);
                for line in stderr.lines() {
                    println!("{}", line);
                }
                if !stderr.ends_with('\n') {
                    println!();
                }
            }
            let signal_suffix = match obj.get("signal").and_then(|v| v.as_i64()) {
                Some(signal) => format!(", signal {}", signal),
                None => String::new(),
            };
            let color = if exit == 0 { C_GREEN } else { C_RED };
            println!("[exit {}{}{}{}]", color, exit, signal_suffix, RESET);
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "execute_dev_command" => {
            if let Some(post) = obj.get("post_process").and_then(|v| v.as_object()) {
                if let Some(result) = post.get("result") {
                    let tool = post.get("tool").and_then(|v| v.as_str()).unwrap_or("");
                    pretty_print_result(tool, result, None);
                } else if let Some(error) = post.get("error").and_then(|v| v.as_str()) {
                    println!("{}post-process: {}{}", C_RED, error, RESET);
                }
            }
            // The post-processed stream is absent; the other one is raw.
            for key in ["stdout", "stderr"] {
                let text = obj.get(key).and_then(|v| v.as_str()).unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                println!("{}{}:{}", C_GRAY, key, RESET);
                for line in text.lines() {
                    println!("{}", line);
                }
                if !text.ends_with('\n') {
                    println!();
                }
            }
            let exit = obj.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
            let signal_suffix = match obj.get("signal").and_then(|v| v.as_i64()) {
                Some(signal) => format!(", signal {}", signal),
                None => String::new(),
            };
            let color = if exit == 0 { C_GREEN } else { C_RED };
            println!("[exit {}{}{}{}]", color, exit, signal_suffix, RESET);
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "fetch_web" => {
            let url = obj.get("url").and_then(|v| v.as_str()).unwrap_or("?");
            let content = obj.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let bytes = content.len() as u64;
            let trimmed = content.trim();
            let first = truncate_str(trimmed.split('\n').next().unwrap_or(""), 20);
            let last = {
                let lines: Vec<&str> = trimmed.lines().collect();
                truncate_str(lines.last().unwrap_or(&"").trim_end_matches('\n'), 20)
            };

            println!("[{} bytes ({})] {} ... {}", bytes, url, first, last);
        }
        "data_search" | "data_schema" => pretty_data::pretty_print_data_result(result),
        #[cfg(feature = "kb")]
        "kb_search" | "kb_schema" | "kb_read" | "kb_insert" | "kb_update" => {
            pretty_kb::pretty_print_kb_result(result)
        }
        "mini_python_interpreter" => match obj.get("status").and_then(|v| v.as_str()) {
            Some("completed") => {
                let co = obj.get("code_output").and_then(|v| v.as_object());
                let stdout = co
                    .and_then(|c| c.get("stdout"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let stderr = co
                    .and_then(|c| c.get("stderr"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let trunc = co
                    .and_then(|c| c.get("truncated"))
                    .and_then(|v| v.as_object());
                let was_truncated = trunc.is_some_and(|t| {
                    t.get("stdout").and_then(|v| v.as_bool()).unwrap_or(false)
                        || t.get("stderr").and_then(|v| v.as_bool()).unwrap_or(false)
                });
                let mut parts = Vec::new();
                if !stdout.is_empty() {
                    parts.push(format!("stdout {}B", stdout.len()));
                }
                if !stderr.is_empty() {
                    parts.push(format!("stderr {}B", stderr.len()));
                }
                println!(
                    "[{}completed{}: {}{}]",
                    C_GREEN,
                    RESET,
                    if parts.is_empty() {
                        "no output".to_string()
                    } else {
                        parts.join(", ")
                    },
                    if was_truncated { ", truncated" } else { "" }
                );
            }
            Some("error") => {
                let code = obj
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let msg = obj
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                println!("{}[{}] {}{}", C_RED, code, msg, RESET);
            }
            _ => {
                println!("\x1b[90mResult:\x1b[0m {}", result);
            }
        },
        "json_query" => {
            let values = obj.get("values").and_then(|v| v.as_array());
            let count = values.map(|v| v.len()).unwrap_or(0);
            if let Some(values) = values {
                for value in values.iter().take(5) {
                    println!(" - {}", value);
                }
                if count > 5 {
                    println!(" - ... ({} more)", count - 5);
                }
            }
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "[{} value{}{}]",
                count,
                if count != 1 { "s" } else { "" },
                if truncated { ", truncated" } else { "" }
            );
        }
        "text_inspect" => {
            match obj.get("mode").and_then(|v| v.as_str()).unwrap_or("?") {
                "count" => {
                    let get = |key: &str| obj.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
                    println!(
                        "[{} lines, {} words, {} bytes, {} chars, max {}B]",
                        get("line_count"),
                        get("word_count"),
                        get("byte_count"),
                        get("char_count"),
                        get("max_line_bytes")
                    );
                }
                "hash" => {
                    let algorithm = obj.get("algorithm").and_then(|v| v.as_str()).unwrap_or("?");
                    let hex = obj.get("hex").and_then(|v| v.as_str()).unwrap_or("");
                    let bytes = obj.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                    println!("[{} {} ({} bytes)]", algorithm, hex, bytes);
                }
                _ => {
                    if let Some(lines) = obj.get("lines").and_then(|v| v.as_array()) {
                        for entry in lines.iter().take(5) {
                            let number = entry.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
                            let text = entry.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            println!("{:>6}  {}", number, text);
                        }
                        if lines.len() > 5 {
                            println!(" - ... ({} more)", lines.len() - 5);
                        }
                    }
                    let returned = obj.get("returned").and_then(|v| v.as_u64()).unwrap_or(0);
                    let truncated = obj
                        .get("truncated")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    println!(
                        "[{} line{}{}]",
                        returned,
                        if returned != 1 { "s" } else { "" },
                        if truncated { ", truncated" } else { "" }
                    );
                }
            }
            if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()) {
                println!("({})", hint);
            }
        }
        "stat_file" => {
            let count = obj
                .get("entries")
                .and_then(|v| v.as_array())
                .map_or(0, |entries| entries.len());
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "[{} path{}{}]",
                count,
                if count == 1 { "" } else { "s" },
                if truncated { ", truncated" } else { "" }
            );
        }
        "diff_files" => {
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let suffix = if truncated { ", truncated" } else { "" };
            if obj.get("binary").and_then(|v| v.as_bool()).unwrap_or(false) {
                println!("[binary{}]", suffix);
            } else if obj
                .get("identical")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                println!("[identical]");
            } else {
                let additions = obj.get("additions").and_then(|v| v.as_u64()).unwrap_or(0);
                let deletions = obj.get("deletions").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("[+{} -{}{}]", additions, deletions, suffix);
            }
        }
        "repo_status" => {
            let branch = obj
                .get("branch")
                .and_then(|v| v.as_str())
                .unwrap_or("(detached)");
            let counts = ["staged", "unstaged", "conflicted", "untracked"]
                .iter()
                .map(|key| {
                    let count = obj
                        .get(*key)
                        .and_then(|v| v.as_array())
                        .map_or(0, |items| items.len());
                    format!("{key} {count}")
                })
                .collect::<Vec<_>>()
                .join(", ");
            println!("[{}] {}", branch, counts);
            if let Some(upstream) = obj.get("upstream").and_then(|v| v.as_str()) {
                let ahead = obj.get("ahead").and_then(|v| v.as_u64()).unwrap_or(0);
                let behind = obj.get("behind").and_then(|v| v.as_u64()).unwrap_or(0);
                println!(
                    "{}upstream:{} {} (+{} -{})",
                    C_GRAY, RESET, upstream, ahead, behind
                );
            }
        }
        "repo_diff" | "repo_show" => {
            if let Some(patch) = obj.get("patch").and_then(|v| v.as_str())
                && !patch.is_empty()
            {
                for line in patch.lines().take(60) {
                    println!("{}", line);
                }
            }
            let files = obj
                .get("files")
                .and_then(|v| v.as_array())
                .map_or(0, |files| files.len());
            let truncated = obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "[{} file{}{}]",
                files,
                if files == 1 { "" } else { "s" },
                if truncated { ", truncated" } else { "" }
            );
        }
        "repo_log" => {
            let count = obj
                .get("commits")
                .and_then(|v| v.as_array())
                .map_or(0, |commits| commits.len());
            println!("[{} commit{}]", count, if count == 1 { "" } else { "s" });
        }
        "repo_list_branches" => {
            let branches = obj
                .get("branches")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for branch in branches {
                let name = branch.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                let current = branch
                    .get("current")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                println!("{}{}", if current { "* " } else { "  " }, name);
            }
        }
        "repo_commit" => {
            let count = obj
                .get("files")
                .and_then(|v| v.as_array())
                .map_or(0, |files| files.len());
            let short = obj.get("short").and_then(|v| v.as_str()).unwrap_or("?");
            let branch = obj
                .get("branch")
                .and_then(|v| v.as_str())
                .unwrap_or("(detached)");
            println!(
                "[{} on {}: {} file{}{}]",
                short,
                branch,
                count,
                if count == 1 { "" } else { "s" },
                if obj
                    .get("truncated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    ", truncated"
                } else {
                    ""
                }
            );
        }
        "repo_add" | "repo_restore" => {
            let key = if name == "repo_add" {
                "staged"
            } else {
                "restored"
            };
            let paths = obj
                .get(key)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            println!("[{} path(s)]", paths.len());
            for path in paths.iter().take(20) {
                if let Some(path) = path.as_str() {
                    println!("  {path}");
                }
            }
            if name == "repo_add" {
                let removed = obj
                    .get("removed")
                    .and_then(|v| v.as_array())
                    .map_or(0, |items| items.len());
                if removed > 0 {
                    println!("[{removed} deletion(s) staged]");
                }
            }
        }
        "repo_reset" => {
            let mode = obj.get("mode").and_then(|v| v.as_str()).unwrap_or("mixed");
            let previous = obj.get("previous_head").and_then(|v| v.as_str());
            let head = obj.get("head").and_then(|v| v.as_str()).unwrap_or("?");
            println!(
                "[{} reset to {}{}]",
                mode,
                &head[..head.len().min(7)],
                previous
                    .map(|previous| format!(" (was {})", &previous[..previous.len().min(7)]))
                    .unwrap_or_default()
            );
        }
        "repo_create_branch" => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            let sha = obj.get("sha").and_then(|v| v.as_str()).unwrap_or("?");
            let switched = obj
                .get("switched")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "[{name} at {}{}]",
                &sha[..sha.len().min(7)],
                if switched { " (HEAD moved)" } else { "" }
            );
        }
        _ => {
            println!("\x1b[90mResult:\x1b[0m {}", result);
        }
    }
}

/// Pretty-print a calc result array: one line per expression element.
fn pretty_print_calc_result(result: &Value) {
    let Some(arr) = result.as_array() else {
        // Whole-call error (e.g. LIMIT_EXCEEDED); same shape as element errors.
        if let Some(err) = result.get("error") {
            let code = err.get("code").and_then(|v| v.as_str()).unwrap_or("?");
            let msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("");
            println!("{}[{}] {}{}", C_RED, code, msg, RESET);
        } else {
            println!("{}Result:{} {}", C_GRAY, RESET, result);
        }
        return;
    };
    for el in arr {
        let id = el.get("calc_id").and_then(|v| v.as_str()).unwrap_or("?");
        let expr = el.get("expression").and_then(|v| v.as_str()).unwrap_or("?");
        if let Some(err) = el.get("error") {
            let code = err.get("code").and_then(|v| v.as_str()).unwrap_or("?");
            let msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("");
            println!("  {}[{} {}] {}: {}{}", C_RED, id, code, expr, msg, RESET);
        } else if let Some(r) = el.get("result") {
            let unit = el.get("unit").and_then(|v| v.as_str());
            match unit {
                Some(u) => println!("  {}[{}] {} = {} {}{}", C_GREEN, id, expr, r, u, RESET),
                None => println!("  {}[{}] {} = {}{}", C_GREEN, id, expr, r, RESET),
            }
        }
    }
}

/// Displays a diagnostic warning when the LLM returns a malformed / broken tool call.
///
/// Detects these broken states:
/// - Empty function name
/// - Empty tool call ID
/// - Unparseable or missing arguments (parsed to Null)
///
/// Shows raw argument strings, any LLM text content produced alongside,
/// and a full JSON dump of the tool call for debugging.
pub fn pretty_print_broken_tool_call(
    call: &ToolCall,
    parsed_args: &Value,
    args_parse_error: Option<&str>,
    llm_content: &str,
) {
    let tool_name = &call.function.name;
    let tool_id = &call.id;
    let tool_type = &call.tool_type;
    let raw_arguments = &call.function.arguments;
    let thought_signature = call.thought_signature.as_deref();
    let name_empty = tool_name.trim().is_empty();
    let id_empty = tool_id.trim().is_empty();
    let args_is_null = parsed_args.is_null();
    let has_content = !llm_content.trim().is_empty();
    let is_broken = name_empty || id_empty || args_is_null;

    if !is_broken {
        return;
    }

    println!("\x1b[91m--- [BROKEN LLM TOOL CALL DETECTED] ---\x1b[0m");
    if name_empty {
        println!("  - Function name is \x1b[93mempty\x1b[0m (tool call has no name)");
    }
    if id_empty {
        println!("  - Tool call ID is \x1b[93mempty\x1b[0m (cannot match results)");
    }
    if args_is_null {
        println!("  - Arguments are \x1b[93mmalformed\x1b[0m (unparseable or missing)");
        match raw_arguments {
            Value::String(s) if !s.trim().is_empty() => {
                println!("    Raw arguments string ({} chars):", s.len());
                for line in s.lines() {
                    println!("    \x1b[93m{}\x1b[0m", line);
                }
                if let Some(err) = args_parse_error {
                    println!("    \x1b[91mParse error: {}\x1b[0m", err);
                }
            }
            Value::String(_) => {
                println!("    Raw arguments string is \x1b[93mempty\x1b[0m");
            }
            other => {
                println!("    Raw arguments value: \x1b[93m{}\x1b[0m", other);
            }
        }
    }
    if has_content {
        println!("  - \x1b[90mLLM also produced text content alongside tool call:\x1b[0m");
        for line in llm_content.lines() {
            println!("    \x1b[90m{}\x1b[0m", line);
        }
    }
    // Show full serialized tool call for debugging
    if let Ok(full_json) = serde_json::to_string_pretty(&json!({
        "id": tool_id,
        "type": tool_type,
        "function": {
            "name": tool_name,
            "arguments": raw_arguments,
        },
        "thought_signature": thought_signature,
    })) {
        println!("  - \x1b[90mFull tool call JSON:\x1b[0m");
        for line in full_json.lines() {
            println!("    \x1b[90m{}\x1b[0m", line);
        }
    }
    println!("\x1b[91m----------------------------------------------\x1b[0m\n");
}

/// One-line value for the approval preview: control characters are escaped and
/// long text is cut, so an unvalidated argument stays on one terminal line.
fn short_one_line(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
        if out.chars().count() >= 60 {
            out.push_str("...");
            break;
        }
    }
    out
}

/// One-line summary of `list_directory` scope for the approval preview.
/// Returns `None` when no scope flag or filter is set. Values come from the
/// unvalidated LLM call, so names are debug-formatted (no raw control
/// characters reach the terminal) and `entry_type` only ever shows the two
/// known values.
fn list_directory_filter_summary(args: &Value) -> Option<String> {
    let mut filters: Vec<String> = Vec::new();
    if args
        .get("recursive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        filters.push("recursive".to_string());
    }
    if args
        .get("include_hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        filters.push("hidden".to_string());
    }
    for key in [
        "file_name_starts_with",
        "file_name_ends_with",
        "file_name_contains",
    ] {
        if let Some(v) = args
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let label = key
                .strip_prefix("file_name_")
                .unwrap_or(key)
                .replace('_', " ");
            filters.push(format!("{} {:?}", label, v));
        }
    }
    if let Some(arr) = args.get("exclude_dirs").and_then(|v| v.as_array()) {
        let names: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| format!("{:?}", s)))
            .collect();
        if !names.is_empty() {
            filters.push(format!("excluding {}", names.join(", ")));
        }
    }
    if let Some(t) = args.get("entry_type").and_then(|v| v.as_str())
        && matches!(t, "file" | "directory")
    {
        filters.push(format!("{} only", t));
    }
    if filters.is_empty() {
        None
    } else {
        Some(filters.join("; "))
    }
}

// Pretty-print command preview before execution.
pub fn pretty_print_command(name: &str, args: &Value) {
    match name {
        "read_file" => {
            let path = match args.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return,
            };
            println!("-- Read: {}{}{}", C_YELLOW, path, RESET);
        }
        "write_file" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return,
            };
            let path = match obj.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return,
            };
            let content = match obj.get("content").and_then(|v| v.as_str()) {
                Some(c) => c,
                None => return,
            };
            let diff: Vec<DiffLine> = content
                .lines()
                .map(|l| DiffLine::Added(l.to_string()))
                .collect();
            show_diff_preview(&path, 1, diff, None);
        }
        "str_replace_editor" => {
            if let Some((path, start_line, diff, match_type)) = compute_str_replace_diff(args) {
                show_diff_preview(&path, start_line, diff, Some(&match_type));
            }
        }
        "execute_bash" => {
            let cmd = match args.get("command").and_then(|v| v.as_str()) {
                Some(c) => c,
                None => return,
            };
            println!("-- Command: {}{}{}", C_YELLOW, cmd, RESET);
        }
        "execute_dev_command" => {
            let Some(action) = args.get("action").and_then(|v| v.as_str()) else {
                return;
            };
            let mut line = format!("-- Dev: {}{}{}", C_YELLOW, action, RESET);
            if let Some(target) = args.get("target").and_then(|v| v.as_str()) {
                line.push_str(&format!(" {}{}{}", C_YELLOW, target, RESET));
            }
            if let Some(tool) = args
                .get("post_process")
                .and_then(|v| v.get("tool"))
                .and_then(|v| v.as_str())
            {
                line.push_str(&format!(" -> {}", tool));
            }
            println!("{}", line);
        }
        "replace_text" => {
            let Some(pattern) = args.get("pattern").and_then(|v| v.as_str()) else {
                return;
            };
            let replacement = args
                .get("replacement")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut line = format!(
                "-- Replace: {}{}{} -> {}{}{}",
                C_YELLOW,
                short_one_line(pattern),
                RESET,
                C_YELLOW,
                short_one_line(replacement),
                RESET
            );
            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                line.push_str(&format!(" (in {}{}{})", C_YELLOW, path, RESET));
            }
            if args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                line.push_str(" [dry run]");
            }
            println!("{}", line);
        }
        "search_text" => {
            let Some(pattern) = args.get("pattern").and_then(|v| v.as_str()) else {
                return;
            };
            let mut line = format!(
                "-- Search: {}{}{}",
                C_YELLOW,
                short_one_line(pattern),
                RESET
            );
            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                line.push_str(&format!(" (in {}{}{})", C_YELLOW, path, RESET));
            }
            if args
                .get("files_with_matches")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                line.push_str(" [files only]");
            }
            println!("{}", line);
        }
        "json_query" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("?");
            let mut line = format!("-- JSON: {}{}{}", C_YELLOW, query, RESET);
            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                line.push_str(&format!(" (in {}{}{})", C_YELLOW, path, RESET));
            }
            println!("{}", line);
        }
        "text_inspect" => {
            let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("?");
            let mut line = format!("-- Inspect: {}{}{}", C_YELLOW, mode, RESET);
            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                line.push_str(&format!(" (in {}{}{})", C_YELLOW, path, RESET));
            }
            println!("{}", line);
        }
        "list_directory" => {
            let path = match args.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return,
            };
            let mut line = format!("-- List: {}{}{}", C_YELLOW, path, RESET);
            if let Some(summary) = list_directory_filter_summary(args) {
                line.push_str(&format!(" [{}]", summary));
            }
            println!("{}", line);
        }
        "fetch_web" => {
            let url = match args.get("url").and_then(|v| v.as_str()) {
                Some(u) => u.to_string(),
                None => return,
            };
            println!("-- Fetch: {}{}{}", C_YELLOW, url, RESET);
        }
        "data_search" | "data_schema" => pretty_data::pretty_print_data_command(name, args),
        #[cfg(feature = "kb")]
        "kb_search" | "kb_schema" | "kb_read" | "kb_insert" | "kb_update" => {
            pretty_kb::pretty_print_kb_command(name, args)
        }
        "calc" => {
            let exprs = match args.get("expressions").and_then(|v| v.as_array()) {
                Some(a) => a,
                None => return,
            };
            let shown: Vec<&str> = exprs.iter().take(3).filter_map(|e| e.as_str()).collect();
            let more = exprs.len().saturating_sub(shown.len());
            let mut line = format!("-- Calc: {}", shown.join(" | "));
            if more > 0 {
                line.push_str(&format!(" (+{} more)", more));
            }
            println!("{}{}{}", C_YELLOW, line, RESET);
        }
        "mini_python_interpreter" => {
            let code = match args.get("code").and_then(|v| v.as_str()) {
                Some(c) => c,
                None => return,
            };
            show_code_preview("Python", code);
        }
        "repo_status" => println!("-- Git status"),
        "stat_file" => {
            let paths = match args.get("paths").and_then(|v| v.as_array()) {
                Some(paths) => paths,
                None => return,
            };
            let first = paths.first().and_then(|v| v.as_str()).unwrap_or("?");
            let mut line = format!("-- Stat: {}{}{}", C_YELLOW, first, RESET);
            if paths.len() > 1 {
                line.push_str(&format!(" (+{} more)", paths.len() - 1));
            }
            println!("{}", line);
        }
        "diff_files" => {
            let old = args.get("old_path").and_then(|v| v.as_str()).unwrap_or("?");
            let new = args.get("new_path").and_then(|v| v.as_str()).unwrap_or("?");
            println!(
                "-- Diff: {}{}{} {}{}{}",
                C_YELLOW, old, RESET, C_YELLOW, new, RESET
            );
        }
        "delete_file" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            println!("-- Delete: {}{}{}", C_YELLOW, path, RESET);
        }
        "move_file" => {
            let old = args.get("old_path").and_then(|v| v.as_str()).unwrap_or("?");
            let new = args.get("new_path").and_then(|v| v.as_str()).unwrap_or("?");
            println!(
                "-- Move: {}{}{} -> {}{}{}",
                C_YELLOW, old, RESET, C_YELLOW, new, RESET
            );
        }
        "repo_diff" => {
            let mut line = "-- Git diff".to_string();
            if let Some(rev) = args.get("rev").and_then(|v| v.as_str()) {
                line.push_str(&format!(" {rev}"));
            }
            if args
                .get("staged")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                line.push_str(" --staged");
            }
            if let Some(mode) = args.get("mode").and_then(|v| v.as_str()) {
                line.push_str(&format!(" ({mode})"));
            }
            println!("{}", line);
        }
        "repo_log" => {
            let mut line = "-- Git log".to_string();
            if let Some(rev) = args.get("rev").and_then(|v| v.as_str()) {
                line.push_str(&format!(" {rev}"));
            }
            if args.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
                line.push_str(" --all");
            }
            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                line.push_str(&format!(" -- {path}"));
            }
            println!("{}", line);
        }
        "repo_show" => {
            let rev = args.get("rev").and_then(|v| v.as_str()).unwrap_or("?");
            println!("-- Git show: {}{}{}", C_YELLOW, rev, RESET);
        }
        "repo_list_branches" => println!("-- Git branches"),
        "repo_create_branch" => {
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            let switch = args
                .get("switch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "-- Git branch: {}{}{}{}",
                C_YELLOW,
                name,
                RESET,
                if switch { " (switch)" } else { "" }
            );
        }
        "repo_add" | "repo_restore" => {
            let paths = args.get("paths").and_then(|v| v.as_array());
            let first = paths
                .and_then(|paths| paths.first())
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let count = paths.map_or(0, |paths| paths.len());
            let action = if name == "repo_add" {
                "Git add"
            } else {
                "Git unstage"
            };
            println!(
                "-- {}: {}{}{}{}",
                action,
                C_YELLOW,
                first,
                RESET,
                if count > 1 {
                    format!(" (+{} more)", count - 1)
                } else {
                    String::new()
                }
            );
        }
        "repo_reset" => {
            let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("mixed");
            let rev = args.get("rev").and_then(|v| v.as_str()).unwrap_or("HEAD");
            println!("-- Git reset ({mode}) {rev}");
        }
        "repo_commit" => {
            let kind = args.get("type").and_then(|v| v.as_str()).unwrap_or("?");
            let message = args.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let message: String = message.chars().take(60).collect();
            println!("-- Git commit: [AI] {kind}: {message}");
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "tests/pretty_test.rs"]
mod diff_preview_tests;
