//! Tools: `search_text`, `replace_text`.
//!
//! Searches and replaces text in-process with a `.gitignore`-aware walker, so
//! patterns never reach a shell or `PATH`. Patterns cannot match line
//! terminators; replacement is line-local and keeps CRLF and non-UTF-8 bytes
//! intact.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::bytes::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::tools::resolve_workspace_path;
use crate::tools_text::{fit_items, render_line, split_lines};

/// Cap for `pattern` in bytes (regex or literal), for both `search_text` and
/// `replace_text`.
const MAX_SEARCH_PATTERN_BYTES: usize = 1024;
/// Cap for `replacement` in bytes.
const MAX_SEARCH_REPLACEMENT_BYTES: usize = 8 * 1024;
const MAX_GLOB_PATTERNS: usize = 32;
const MAX_GLOB_BYTES: usize = 256;
const MAX_GLOB_TOTAL_BYTES: usize = 4096;
const MAX_CONTEXT: usize = 10;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;
const MAX_OFFSET: usize = 10_000;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Cap for the inline `input` text (post-processing a command's output).
const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_VISITED_ENTRIES: usize = 100_000;
const MAX_FILES_SCANNED: usize = 20_000;
const REGEX_SIZE_LIMIT: usize = 1 << 20;
const REGEX_NEST_LIMIT: usize = 50;
/// Upper bounds for one replacement call; exceeding either aborts before
/// anything is written.
const MAX_REPLACE_FILES: usize = 500;
const MAX_REPLACE_HITS: usize = 20_000;
/// Changed paths listed in one result.
const MAX_LISTED_FILES: usize = 200;
/// Concurrent searches share this many blocking slots.
const SEARCH_CONCURRENCY: usize = 2;

pub(crate) static SEARCH_SEMAPHORE: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(SEARCH_CONCURRENCY));

fn invalid_pattern() -> anyhow::Error {
    anyhow!("[INVALID_PATTERN] pattern is empty, too long, or unsupported.")
}

fn invalid_args(msg: &str) -> anyhow::Error {
    anyhow!("[INVALID_ARGUMENTS] {msg}")
}

fn search_failed() -> anyhow::Error {
    anyhow!("[SEARCH_FAILED] Search failed.")
}

fn security_violation() -> anyhow::Error {
    anyhow!("[SECURITY_VIOLATION] Path is outside the workspace or under .git.")
}

fn timed_out(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

fn compile_pattern(pattern: &str, fixed: bool, case_sensitive: bool) -> Result<Regex> {
    validate_shape(pattern, fixed)?;
    let escaped = if fixed {
        regex::escape(pattern)
    } else {
        pattern.to_string()
    };
    RegexBuilder::new(&escaped)
        .case_insensitive(!case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|_| invalid_pattern())
}

fn validate_shape(pattern: &str, fixed: bool) -> Result<()> {
    if pattern.is_empty() || pattern.len() > MAX_SEARCH_PATTERN_BYTES {
        return Err(invalid_pattern());
    }
    let bytes = pattern.as_bytes();
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err(invalid_pattern());
    }
    if fixed {
        return Ok(());
    }

    let mut depth = 0usize;
    let mut in_class = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let Some(&next) = bytes.get(i + 1) else {
                    return Err(invalid_pattern());
                };
                if matches!(next, b'n' | b'r') {
                    return Err(invalid_pattern());
                }
                i += 2;
                continue;
            }
            b'[' if !in_class => in_class = true,
            b']' if in_class => in_class = false,
            b'(' if !in_class => {
                depth += 1;
                if depth > REGEX_NEST_LIMIT {
                    return Err(invalid_pattern());
                }
                if bytes.get(i + 1) == Some(&b'?') {
                    reject_inline_s_flag(&bytes[i + 2..])?;
                }
            }
            b')' if !in_class => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// Rejects `(?s)`/`(?-s)`/`(?is:...)` while leaving named groups untouched.
fn reject_inline_s_flag(rest: &[u8]) -> Result<()> {
    // `(?P<name>)` / `(?<name>)` may contain an `s` in the name.
    if rest.starts_with(b"P<") {
        return Ok(());
    }
    if rest.first() == Some(&b'<') && !matches!(rest.get(1), Some(b'=') | Some(b'!')) {
        return Ok(());
    }
    for &b in rest {
        match b {
            b':' | b')' => break,
            b's' => return Err(invalid_pattern()),
            _ => {}
        }
    }
    Ok(())
}

/// A compiled include/exclude glob. Patterns without `/` match the basename.
struct Pattern {
    matcher: GlobMatcher,
    has_slash: bool,
}

struct Request {
    regex: Regex,
    scope: Scope,
    /// Inline text to search instead of the workspace (`scope.path` is unused).
    input: Option<String>,
    files_with_matches: bool,
    invert: bool,
    context: usize,
    limit: usize,
    offset: usize,
}

/// Walk scope shared by `search_text` and `replace_text`.
struct Scope {
    path: String,
    include: Arc<Vec<Pattern>>,
    exclude: Arc<Vec<Pattern>>,
    include_hidden: bool,
}

fn parse_scope(args: &serde_json::Value) -> Result<Scope> {
    let path = match args.get("path") {
        None | Some(Value::Null) => ".".to_string(),
        Some(Value::String(s)) if s.is_empty() => {
            return Err(invalid_args("'path' must not be empty."));
        }
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(invalid_args("'path' must be a string.")),
    };
    let include = parse_globs(args, "include")?;
    let exclude = parse_globs(args, "exclude")?;
    if include.1 + exclude.1 > MAX_GLOB_TOTAL_BYTES {
        return Err(invalid_args("'include' and 'exclude' globs exceed 4 KiB."));
    }
    Ok(Scope {
        path,
        include: Arc::new(include.0),
        exclude: Arc::new(exclude.0),
        include_hidden: opt_bool(args, "include_hidden", false)?,
    })
}

impl Request {
    fn parse(args: &serde_json::Value) -> Result<Self> {
        let pattern = match args.get("pattern") {
            Some(Value::String(s)) => s.as_str(),
            None => return Err(anyhow!("[MISSING_PARAMETER] pattern is required")),
            Some(_) => return Err(invalid_args("'pattern' must be a string.")),
        };
        let fixed = opt_bool(args, "fixed_strings", false)?;
        let case_sensitive = opt_bool(args, "case_sensitive", true)?;
        let scope = parse_scope(args)?;
        // Inline mode searches one buffer, so file-scoped arguments make no sense.
        let input = match args.get("input") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                if text.len() > MAX_INPUT_BYTES {
                    return Err(invalid_args("'input' exceeds 10 MiB."));
                }
                Some(text.clone())
            }
            Some(_) => return Err(invalid_args("'input' must be a string.")),
        };
        if input.is_some() {
            for key in [
                "path",
                "include",
                "exclude",
                "include_hidden",
                "files_with_matches",
            ] {
                if args.get(key).is_some_and(|value| !value.is_null()) {
                    return Err(invalid_args(&format!(
                        "'{key}' cannot be combined with 'input'."
                    )));
                }
            }
        }
        let context = opt_usize(args, "context")?.unwrap_or(0);
        if context > MAX_CONTEXT {
            return Err(invalid_args("'context' must be between 0 and 10."));
        }
        let limit = opt_usize(args, "limit")?.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(invalid_args("'limit' must be between 1 and 1000."));
        }
        let offset = opt_usize(args, "offset")?.unwrap_or(0);
        if offset > MAX_OFFSET {
            return Err(invalid_args("'offset' must be at most 10000."));
        }
        Ok(Self {
            regex: compile_pattern(pattern, fixed, case_sensitive)?,
            scope,
            input,
            files_with_matches: opt_bool(args, "files_with_matches", false)?,
            invert: opt_bool(args, "invert", false)?,
            context,
            limit,
            offset,
        })
    }
}

fn opt_bool(args: &serde_json::Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid_args(&format!("'{key}' must be a boolean."))),
    }
}

fn opt_usize(args: &serde_json::Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_u64().and_then(|v| usize::try_from(v).ok()) {
            Some(v) => Ok(Some(v)),
            None => Err(invalid_args(&format!(
                "'{key}' must be a non-negative integer."
            ))),
        },
        Some(_) => Err(invalid_args(&format!(
            "'{key}' must be a non-negative integer."
        ))),
    }
}

/// Parses a glob array and returns the patterns with their total byte size.
fn parse_globs(args: &serde_json::Value, key: &str) -> Result<(Vec<Pattern>, usize)> {
    let items = match args.get(key) {
        None | Some(Value::Null) => return Ok((Vec::new(), 0)),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(invalid_args(&format!(
                "'{key}' must be an array of strings."
            )));
        }
    };
    if items.len() > MAX_GLOB_PATTERNS {
        return Err(invalid_args(&format!(
            "'{key}' accepts at most {MAX_GLOB_PATTERNS} patterns."
        )));
    }
    let mut total = 0usize;
    let mut patterns = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(s) = item.as_str() else {
            return Err(invalid_args(&format!("'{key}[{idx}]' must be a string.")));
        };
        if s.is_empty() || s.len() > MAX_GLOB_BYTES {
            return Err(invalid_args(&format!(
                "'{key}[{idx}]' is empty or too long."
            )));
        }
        total += s.len();
        let glob = GlobBuilder::new(s)
            .literal_separator(true)
            .build()
            .map_err(|_| invalid_args(&format!("'{key}[{idx}]' is not a valid glob.")))?;
        patterns.push(Pattern {
            matcher: glob.compile_matcher(),
            has_slash: s.contains('/'),
        });
    }
    Ok((patterns, total))
}

fn matches_any(patterns: &[Pattern], rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    patterns.iter().any(|p| {
        if p.has_slash {
            p.matcher.is_match(rel)
        } else {
            p.matcher.is_match(base)
        }
    })
}

fn include_ok(include: &[Pattern], rel: &str) -> bool {
    include.is_empty() || matches_any(include, rel)
}

fn has_git_component(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| matches!(c, Component::Normal(n) if n == OsStr::new(".git")))
}

fn workspace_abs() -> PathBuf {
    let root = crate::tools::workspace_root_or_cwd();
    fs::canonicalize(&root).unwrap_or(root)
}

/// Workspace-relative path with `/` separators, or `None` for non-UTF-8 names.
fn rel_str(path: &Path, root: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let s = rel.to_str()?;
    Some(s.replace(std::path::MAIN_SEPARATOR, "/"))
}

#[derive(Default)]
struct Counters {
    large: usize,
    binary: usize,
    symlinks: usize,
    non_utf8: usize,
    unreadable: usize,
}

#[derive(Default)]
struct SearchState {
    counters: Counters,
    timed_out: bool,
    scan_capped: bool,
}

pub(crate) async fn execute_search_text(args: &serde_json::Value) -> Result<Value> {
    let request = Request::parse(args)?;
    let limits = crate::tools_process::tool_limits();
    let deadline = (limits.tool_timeout_secs > 0)
        .then(|| Instant::now() + Duration::from_secs(limits.tool_timeout_secs));
    let max_output = limits.max_output_bytes;
    let _permit = SEARCH_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| search_failed())?;
    tokio::task::spawn_blocking(move || run(request, deadline, max_output))
        .await
        .map_err(|_| search_failed())?
}

fn run(request: Request, deadline: Option<Instant>, max_output: usize) -> Result<Value> {
    let mut state = SearchState::default();
    // Inline mode: one buffer, no workspace walk.
    if let Some(text) = &request.input {
        let lines = split_lines(text.as_bytes());
        return Ok(scan_input(
            &request, &lines, &mut state, deadline, max_output,
        ));
    }
    let candidates = collect_candidates(
        &request.scope.path,
        &request.scope.include,
        &request.scope.exclude,
        request.scope.include_hidden,
        deadline,
        &mut state,
    )?;
    if request.files_with_matches {
        scan_files(&request, &candidates, &mut state, deadline, max_output)
    } else {
        scan_matches(&request, &candidates, &mut state, deadline, max_output)
    }
}

/// Resolve the scope root and collect candidate files, sorted by path.
fn collect_candidates(
    path: &str,
    include: &[Pattern],
    exclude: &Arc<Vec<Pattern>>,
    include_hidden: bool,
    deadline: Option<Instant>,
    state: &mut SearchState,
) -> Result<Vec<(String, PathBuf)>> {
    let root = workspace_abs();
    if has_git_component(path) {
        return Err(security_violation());
    }
    let target = resolve_workspace_path(&root, path).map_err(|_| security_violation())?;
    // Re-check the canonical path so a symlink cannot reach `.git`.
    if target
        .components()
        .any(|c| matches!(c, Component::Normal(n) if n == OsStr::new(".git")))
    {
        return Err(security_violation());
    }
    let meta = fs::metadata(&target).map_err(|_| search_failed())?;
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();

    if meta.is_dir() {
        candidates = collect_dir(
            &root,
            &target,
            include,
            exclude,
            include_hidden,
            deadline,
            state,
        );
    } else if meta.is_file() {
        let rel =
            rel_str(&target, &root).ok_or_else(|| invalid_args("'path' must be valid UTF-8."))?;
        if include_ok(include, &rel) && !matches_any(exclude.as_slice(), &rel) {
            if meta.len() > MAX_FILE_BYTES {
                state.counters.large += 1;
            } else {
                candidates.push((rel, target));
            }
        }
    } else {
        return Err(search_failed());
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(candidates)
}

fn collect_dir(
    root: &Path,
    dir: &Path,
    include: &[Pattern],
    exclude: &Arc<Vec<Pattern>>,
    include_hidden: bool,
    deadline: Option<Instant>,
    state: &mut SearchState,
) -> Vec<(String, PathBuf)> {
    let excluded = exclude.clone();
    // The walker's filter must be `'static`, so it gets its own handle.
    let filter_root = root.to_path_buf();
    let private_roots = crate::tools::app_private_roots();
    let mut builder = WalkBuilder::new(dir);
    builder
        .hidden(!include_hidden)
        .parents(false)
        .ignore(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false);
    // `.git` is never searched; excluded directories are pruned entirely.
    builder.filter_entry(move |entry| {
        if crate::tools::is_path_under_roots(entry.path(), &private_roots) {
            return false;
        }
        if entry.file_name() == OsStr::new(".git") {
            return false;
        }
        if entry.file_type().is_some_and(|t| t.is_dir())
            && let Some(rel) = rel_str(entry.path(), &filter_root)
        {
            return !matches_any(excluded.as_slice(), &rel);
        }
        true
    });

    let mut found = Vec::new();
    let mut visited = 0usize;
    for result in builder.build() {
        if timed_out(deadline) {
            state.timed_out = true;
            break;
        }
        let Ok(entry) = result else { continue };
        visited += 1;
        if visited > MAX_VISITED_ENTRIES {
            state.scan_capped = true;
            break;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            continue;
        }
        if file_type.is_symlink() {
            state.counters.symlinks += 1;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(rel) = rel_str(entry.path(), root) else {
            state.counters.non_utf8 += 1;
            continue;
        };
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if !include_ok(include, &rel) {
            continue;
        }
        if matches_any(exclude.as_slice(), &rel) {
            continue;
        }
        if size > MAX_FILE_BYTES {
            state.counters.large += 1;
            continue;
        }
        found.push((rel, entry.path().to_path_buf()));
    }
    found
}

fn scan_matches(
    request: &Request,
    candidates: &[(String, PathBuf)],
    state: &mut SearchState,
    deadline: Option<Instant>,
    max_output: usize,
) -> Result<Value> {
    let mut page: Vec<Value> = Vec::new();
    let mut hit_index = 0usize;
    let mut more = false;

    'files: for (scanned, (rel, path)) in candidates.iter().enumerate() {
        if state.timed_out {
            break;
        }
        if timed_out(deadline) {
            state.timed_out = true;
            break;
        }
        if scanned >= MAX_FILES_SCANNED {
            state.scan_capped = true;
            break;
        }
        let Ok(bytes) = fs::read(path) else { continue };
        if bytes.contains(&0) {
            state.counters.binary += 1;
            continue;
        }
        let lines = split_lines(&bytes);
        for (idx, line) in lines.iter().enumerate() {
            if idx & 0xfff == 0 && timed_out(deadline) {
                state.timed_out = true;
                break 'files;
            }
            if request.regex.is_match(line) == request.invert {
                continue;
            }
            if hit_index >= request.offset {
                if page.len() == request.limit {
                    more = true;
                    break 'files;
                }
                page.push(make_match(rel, idx, &lines, request.context));
            }
            hit_index += 1;
        }
    }

    Ok(finish_match_page(page, request, state, max_output, more))
}

/// Inline (`input`) variant: the same paging as [`scan_matches`] over one buffer.
fn scan_input(
    request: &Request,
    lines: &[&[u8]],
    state: &mut SearchState,
    deadline: Option<Instant>,
    max_output: usize,
) -> Value {
    let mut page: Vec<Value> = Vec::new();
    let mut hit_index = 0usize;
    let mut more = false;
    for (idx, line) in lines.iter().enumerate() {
        if idx & 0xfff == 0 && timed_out(deadline) {
            state.timed_out = true;
            break;
        }
        if request.regex.is_match(line) == request.invert {
            continue;
        }
        if hit_index >= request.offset {
            if page.len() == request.limit {
                more = true;
                break;
            }
            page.push(make_match("input", idx, lines, request.context));
        }
        hit_index += 1;
    }
    finish_match_page(page, request, state, max_output, more)
}

/// Budget the page against `max_output` and build the `matches` result object.
fn finish_match_page(
    mut page: Vec<Value>,
    request: &Request,
    state: &SearchState,
    max_output: usize,
    more: bool,
) -> Value {
    let mut byte_limit = false;
    let mut omitted = 0usize;
    if max_output > 0 {
        let base = result_skeleton("matches", "total_matches", page.len(), state);
        let base_len = serde_json::to_vec(&base).map(|v| v.len()).unwrap_or(0);
        let sizes: Vec<usize> = page
            .iter()
            .map(|m| serde_json::to_vec(m).map(|v| v.len()).unwrap_or(0))
            .collect();
        let keep = fit_items(base_len, &sizes, max_output);
        if keep < page.len() {
            omitted = sizes[keep..].iter().sum();
            page.truncate(keep);
            byte_limit = true;
        }
    }

    let page_len = page.len();
    let reasons = build_reasons(more, byte_limit, state);
    let next_offset = continue_offset(request, more, byte_limit, state, page_len);
    let truncated = !reasons.is_empty();

    let mut map = serde_json::Map::new();
    map.insert("matches".to_string(), Value::Array(page));
    map.insert("offset".to_string(), json!(request.offset));
    map.insert("total_matches".to_string(), json!(page_len));
    insert_common(
        &mut map,
        truncated,
        reasons,
        next_offset,
        byte_limit,
        omitted,
        state,
    );
    if !truncated && page_len == 0 && (state.counters.large > 0 || state.counters.binary > 0) {
        map.insert(
            "hint".to_string(),
            json!("No matches; skipped binary or oversized files."),
        );
    }
    Value::Object(map)
}

fn scan_files(
    request: &Request,
    candidates: &[(String, PathBuf)],
    state: &mut SearchState,
    deadline: Option<Instant>,
    max_output: usize,
) -> Result<Value> {
    let mut files: Vec<String> = Vec::new();
    let mut file_index = 0usize;
    let mut more = false;

    for (scanned, (rel, path)) in candidates.iter().enumerate() {
        if state.timed_out {
            break;
        }
        if timed_out(deadline) {
            state.timed_out = true;
            break;
        }
        if scanned >= MAX_FILES_SCANNED {
            state.scan_capped = true;
            break;
        }
        let Ok(bytes) = fs::read(path) else { continue };
        if bytes.contains(&0) {
            state.counters.binary += 1;
            continue;
        }
        let lines = split_lines(&bytes);
        if !lines
            .iter()
            .any(|line| request.regex.is_match(line) != request.invert)
        {
            continue;
        }
        if file_index >= request.offset {
            if files.len() == request.limit {
                more = true;
                break;
            }
            files.push(rel.to_string());
        }
        file_index += 1;
    }

    let mut byte_limit = false;
    let mut omitted = 0usize;
    if max_output > 0 {
        let base = result_skeleton("files", "total_files", files.len(), state);
        let base_len = serde_json::to_vec(&base).map(|v| v.len()).unwrap_or(0);
        let sizes: Vec<usize> = files
            .iter()
            .map(|f| serde_json::to_vec(f).map(|v| v.len()).unwrap_or(0))
            .collect();
        let keep = fit_items(base_len, &sizes, max_output);
        if keep < files.len() {
            omitted = sizes[keep..].iter().sum();
            files.truncate(keep);
            byte_limit = true;
        }
    }

    let page_len = files.len();
    let reasons = build_reasons(more, byte_limit, state);
    let next_offset = continue_offset(request, more, byte_limit, state, page_len);
    let truncated = !reasons.is_empty();

    let mut map = serde_json::Map::new();
    map.insert("files".to_string(), json!(files));
    map.insert("offset".to_string(), json!(request.offset));
    map.insert("total_files".to_string(), json!(page_len));
    insert_common(
        &mut map,
        truncated,
        reasons,
        next_offset,
        byte_limit,
        omitted,
        state,
    );
    if !truncated && page_len == 0 && (state.counters.large > 0 || state.counters.binary > 0) {
        map.insert(
            "hint".to_string(),
            json!("No matches; skipped binary or oversized files."),
        );
    }
    Ok(Value::Object(map))
}

/// Conservative upper bound of the result metadata used to budget the page.
fn result_skeleton(page_key: &str, total_key: &str, page_len: usize, state: &SearchState) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(page_key.to_string(), Value::Array(Vec::new()));
    map.insert("offset".to_string(), json!(u64::MAX));
    map.insert(total_key.to_string(), json!(page_len));
    map.insert("truncated".to_string(), json!(true));
    map.insert(
        "truncated_reasons".to_string(),
        json!(["match_limit", "byte_limit", "time_limit", "scan_limit"]),
    );
    map.insert("next_offset".to_string(), json!(u64::MAX));
    map.insert("output_bytes_omitted".to_string(), json!(u64::MAX));
    map.insert(
        "skipped_large_files".to_string(),
        json!(state.counters.large),
    );
    map.insert(
        "skipped_binary_files".to_string(),
        json!(state.counters.binary),
    );
    map.insert(
        "skipped_symlinks".to_string(),
        json!(state.counters.symlinks),
    );
    map.insert(
        "skipped_non_utf8_paths".to_string(),
        json!(state.counters.non_utf8),
    );
    map.insert("hint".to_string(), json!("x".repeat(256)));
    Value::Object(map)
}

fn build_reasons(more: bool, byte_limit: bool, state: &SearchState) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if more {
        reasons.push("match_limit");
    }
    if byte_limit {
        reasons.push("byte_limit");
    }
    if state.timed_out {
        reasons.push("time_limit");
    }
    if state.scan_capped {
        reasons.push("scan_limit");
    }
    reasons
}

/// Continuation cursor. Early termination (`time_limit`/`scan_limit`) cannot
/// resume because the walk was incomplete.
fn continue_offset(
    request: &Request,
    more: bool,
    byte_limit: bool,
    state: &SearchState,
    page_len: usize,
) -> Option<usize> {
    if (more || byte_limit) && page_len > 0 && !state.timed_out && !state.scan_capped {
        Some(request.offset.saturating_add(page_len))
    } else {
        None
    }
}

fn insert_common(
    map: &mut serde_json::Map<String, Value>,
    truncated: bool,
    reasons: Vec<&'static str>,
    next_offset: Option<usize>,
    byte_limit: bool,
    omitted: usize,
    state: &SearchState,
) {
    map.insert("truncated".to_string(), json!(truncated));
    map.insert("truncated_reasons".to_string(), json!(reasons));
    if let Some(next) = next_offset {
        map.insert("next_offset".to_string(), json!(next));
        map.insert(
            "hint".to_string(),
            json!(format!(
                "Results truncated; continue with offset={next} or narrow the query/path."
            )),
        );
    } else if byte_limit {
        map.insert(
            "hint".to_string(),
            json!("Results capped; narrow the query/path or raise --max-tool-result-bytes."),
        );
    } else if truncated {
        map.insert(
            "hint".to_string(),
            json!("Search stopped early; narrow the query/path or exclude directories."),
        );
    }
    if byte_limit {
        map.insert("output_bytes_omitted".to_string(), json!(omitted));
    }
    map.insert(
        "skipped_large_files".to_string(),
        json!(state.counters.large),
    );
    map.insert(
        "skipped_binary_files".to_string(),
        json!(state.counters.binary),
    );
    map.insert(
        "skipped_symlinks".to_string(),
        json!(state.counters.symlinks),
    );
    map.insert(
        "skipped_non_utf8_paths".to_string(),
        json!(state.counters.non_utf8),
    );
}

fn make_match(rel: &str, idx: usize, lines: &[&[u8]], context: usize) -> Value {
    let (text, text_truncated, text_lossy) = render_line(lines[idx]);
    let mut value = json!({
        "path": rel,
        "line": idx + 1,
        "text": text,
        "text_truncated": text_truncated,
        "text_lossy": text_lossy,
    });
    if context > 0 {
        let before_start = idx.saturating_sub(context);
        let before = (before_start..idx)
            .map(|j| render_context(j, lines))
            .collect::<Vec<_>>();
        let after_end = (idx + context + 1).min(lines.len());
        let after = ((idx + 1)..after_end)
            .map(|j| render_context(j, lines))
            .collect::<Vec<_>>();
        value["before"] = json!(before);
        value["after"] = json!(after);
    }
    value
}

fn render_context(idx: usize, lines: &[&[u8]]) -> Value {
    let (text, text_truncated, text_lossy) = render_line(lines[idx]);
    json!({
        "line": idx + 1,
        "text": text,
        "text_truncated": text_truncated,
        "text_lossy": text_lossy,
    })
}

/// Replacement text: `$` references expand only for regular expressions;
/// `fixed_strings` replacements are literal (so `$HOME` stays `$HOME`).
enum Substitution {
    Expand(Vec<u8>),
    Literal(Vec<u8>),
}

impl Substitution {
    fn apply<'h>(&self, regex: &Regex, haystack: &'h [u8]) -> Cow<'h, [u8]> {
        match self {
            Self::Expand(text) => regex.replace_all(haystack, text.as_slice()),
            Self::Literal(text) => {
                regex.replace_all(haystack, regex::bytes::NoExpand(text.as_slice()))
            }
        }
    }
}

struct ReplaceRequest {
    regex: Regex,
    substitution: Substitution,
    scope: Scope,
    dry_run: bool,
}

impl ReplaceRequest {
    fn parse(args: &serde_json::Value) -> Result<Self> {
        // Paging and line filters have no meaning for an in-place rewrite.
        for key in [
            "input",
            "invert",
            "context",
            "files_with_matches",
            "limit",
            "offset",
        ] {
            if args.get(key).is_some_and(|value| !value.is_null()) {
                return Err(invalid_args(&format!(
                    "'{key}' is not supported by replace_text."
                )));
            }
        }
        let pattern = match args.get("pattern") {
            Some(Value::String(s)) => s.as_str(),
            None => return Err(anyhow!("[MISSING_PARAMETER] pattern is required")),
            Some(_) => return Err(invalid_args("'pattern' must be a string.")),
        };
        let replacement = match args.get("replacement") {
            Some(Value::String(s)) => s.as_bytes().to_vec(),
            None => return Err(anyhow!("[MISSING_PARAMETER] replacement is required")),
            Some(_) => return Err(invalid_args("'replacement' must be a string.")),
        };
        if replacement.len() > MAX_SEARCH_REPLACEMENT_BYTES {
            return Err(invalid_args("'replacement' exceeds 8 KiB."));
        }
        let fixed = opt_bool(args, "fixed_strings", false)?;
        let case_sensitive = opt_bool(args, "case_sensitive", true)?;
        let regex = compile_pattern(pattern, fixed, case_sensitive)?;
        let substitution = if fixed {
            Substitution::Literal(replacement)
        } else {
            validate_expansion(&regex, &replacement)?;
            Substitution::Expand(replacement)
        };
        Ok(Self {
            regex,
            substitution,
            scope: parse_scope(args)?,
            dry_run: opt_bool(args, "dry_run", false)?,
        })
    }
}

/// Rejects `$` references to missing capture groups: the `regex` crate expands
/// them to an empty string, which would silently delete the matched text.
fn validate_expansion(regex: &Regex, replacement: &[u8]) -> Result<()> {
    let groups = regex.captures_len();
    let names: Vec<&str> = regex.capture_names().flatten().collect();
    let known = |name: &[u8]| match std::str::from_utf8(name) {
        // Index 0 is the whole match and is always valid.
        Ok(text) if text.bytes().all(|b| b.is_ascii_digit()) => {
            text.parse::<usize>().is_ok_and(|index| index < groups)
        }
        Ok(text) => names.contains(&text),
        Err(_) => false,
    };
    let invalid = || {
        invalid_args(
            "'replacement' references a capture group that 'pattern' does not define; escape a literal `$` as `$$`.",
        )
    };

    let mut i = 0;
    while i + 1 < replacement.len() {
        if replacement[i] != b'$' {
            i += 1;
            continue;
        }
        if replacement[i + 1] == b'$' {
            i += 2;
            continue;
        }
        let (name, next) = if replacement[i + 1] == b'{' {
            let rest = &replacement[i + 2..];
            let Some(end) = rest.iter().position(|&b| b == b'}') else {
                i += 1;
                continue;
            };
            (&rest[..end], i + 2 + end + 1)
        } else {
            let start = i + 1;
            let mut end = start;
            while end < replacement.len()
                && (replacement[end].is_ascii_alphanumeric() || replacement[end] == b'_')
            {
                end += 1;
            }
            if end == start {
                i += 1;
                continue;
            }
            (&replacement[start..end], end)
        };
        if !known(name) {
            return Err(invalid());
        }
        i = next;
    }
    Ok(())
}

pub(crate) async fn execute_replace_text(args: &serde_json::Value) -> Result<Value> {
    let request = ReplaceRequest::parse(args)?;
    let limits = crate::tools_process::tool_limits();
    let deadline = (limits.tool_timeout_secs > 0)
        .then(|| Instant::now() + Duration::from_secs(limits.tool_timeout_secs));
    let max_output = limits.max_output_bytes;
    let _permit = SEARCH_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| search_failed())?;
    tokio::task::spawn_blocking(move || run_replace(request, deadline, max_output))
        .await
        .map_err(|_| search_failed())?
}

fn run_replace(
    request: ReplaceRequest,
    deadline: Option<Instant>,
    max_output: usize,
) -> Result<Value> {
    let mut state = SearchState::default();
    let scope = &request.scope;
    let candidates = collect_candidates(
        &scope.path,
        &scope.include,
        &scope.exclude,
        scope.include_hidden,
        deadline,
        &mut state,
    )?;

    // Pass 1: count matches and enforce the limits before touching anything.
    let mut plan: Vec<(&str, &Path, usize)> = Vec::new();
    let mut counted = 0usize;
    for (scanned, (rel, path)) in candidates.iter().enumerate() {
        if state.timed_out {
            break;
        }
        if timed_out(deadline) {
            state.timed_out = true;
            break;
        }
        if scanned >= MAX_FILES_SCANNED {
            state.scan_capped = true;
            break;
        }
        let Ok(bytes) = read_regular(path) else {
            state.counters.unreadable += 1;
            continue;
        };
        if bytes.contains(&0) {
            state.counters.binary += 1;
            continue;
        }
        let hits = count_hits(&request.regex, &bytes);
        if hits == 0 {
            continue;
        }
        if plan.len() == MAX_REPLACE_FILES {
            return Err(invalid_args(&format!(
                "More than {MAX_REPLACE_FILES} files would change; nothing was written. Narrow 'path' or 'include'."
            )));
        }
        counted += hits;
        if counted > MAX_REPLACE_HITS {
            return Err(invalid_args(&format!(
                "More than {MAX_REPLACE_HITS} matches would change; nothing was written. Narrow 'pattern' or the scope."
            )));
        }
        plan.push((rel.as_str(), path.as_path(), hits));
    }
    // A partial walk would rewrite an unknown subset: refuse instead.
    if state.timed_out || state.scan_capped {
        return Err(invalid_args(
            "Scan stopped early; nothing was written. Narrow the scope, or raise --tool-timeout-secs.",
        ));
    }

    // Pass 2: rewrite. Content is read again so the write matches what was counted.
    let mut errors: Vec<Value> = Vec::new();
    let mut items: Vec<Value> = Vec::new();
    let mut replacements = 0usize;
    for (rel, path, hits) in &plan {
        let written = if request.dry_run {
            *hits
        } else {
            match rewrite_file(&request.regex, &request.substitution, path) {
                Ok(written) => written,
                Err(error) => {
                    errors.push(json!({ "path": rel, "error": error.to_string() }));
                    continue;
                }
            }
        };
        if written > 0 {
            replacements += written;
            items.push(json!({ "path": rel, "replacements": written }));
        }
    }

    let files_changed = items.len();
    let mut truncated = false;
    if items.len() > MAX_LISTED_FILES {
        items.truncate(MAX_LISTED_FILES);
        truncated = true;
    }
    if max_output > 0 {
        let base = serde_json::to_vec(&replace_result(
            &[],
            files_changed,
            replacements,
            &errors,
            &state,
            request.dry_run,
        ))
        .map(|v| v.len())
        .unwrap_or(0);
        let sizes: Vec<usize> = items
            .iter()
            .map(|item| serde_json::to_vec(item).map(|v| v.len()).unwrap_or(0))
            .collect();
        let keep = fit_items(base, &sizes, max_output);
        if keep < items.len() {
            items.truncate(keep);
            truncated = true;
        }
    }

    let mut result = replace_result(
        &items,
        files_changed,
        replacements,
        &errors,
        &state,
        request.dry_run,
    );
    if truncated {
        result["truncated"] = json!(true);
        result["hint"] = json!("Only the first files are listed; the counts are complete.");
    }
    Ok(result)
}

fn replace_result(
    files: &[Value],
    files_changed: usize,
    replacements: usize,
    errors: &[Value],
    state: &SearchState,
    dry_run: bool,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("dry_run".to_string(), json!(dry_run));
    map.insert("files".to_string(), Value::Array(files.to_vec()));
    map.insert("files_changed".to_string(), json!(files_changed));
    map.insert("replacements".to_string(), json!(replacements));
    map.insert("truncated".to_string(), json!(false));
    for (key, value) in [
        ("skipped_large_files", state.counters.large),
        ("skipped_binary_files", state.counters.binary),
        ("skipped_symlinks", state.counters.symlinks),
        ("skipped_non_utf8_paths", state.counters.non_utf8),
        ("skipped_unreadable_files", state.counters.unreadable),
    ] {
        map.insert(key.to_string(), json!(value));
    }
    if !errors.is_empty() {
        map.insert("errors".to_string(), Value::Array(errors.to_vec()));
    }
    if files_changed == 0 && errors.is_empty() {
        map.insert(
            "hint".to_string(),
            json!("Nothing matched, or the content is already up to date; no file was written."),
        );
    } else if dry_run {
        map.insert(
            "hint".to_string(),
            json!("Nothing was written; re-run with dry_run=false to apply."),
        );
    }
    Value::Object(map)
}

/// Read a regular file through a non-following check, so a symlink or FIFO
/// swapped in after the walk is never opened.
fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).map_err(|e| anyhow!("[FILE_READ_FAILED] {e}"))?;
    if !meta.is_file() {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Path is no longer a regular file."
        ));
    }
    fs::read(path).map_err(|e| anyhow!("[FILE_READ_FAILED] {e}"))
}

/// Visit each line as `search_text` sees it: split on `\n`, one trailing `\r`
/// removed. `ending` is the exact bytes that were removed.
fn for_each_line(bytes: &[u8], mut visit: impl FnMut(&[u8], &[u8])) {
    let mut start = 0;
    while start < bytes.len() {
        let next = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |index| start + index + 1);
        let mut content_end = next;
        if content_end > start && bytes[content_end - 1] == b'\n' {
            content_end -= 1;
        }
        if content_end > start && bytes[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        visit(&bytes[start..content_end], &bytes[content_end..next]);
        start = next;
    }
}

/// Match count over the same line view as `search_text`.
fn count_hits(regex: &Regex, bytes: &[u8]) -> usize {
    let mut hits = 0;
    for_each_line(bytes, |line, _| hits += regex.find_iter(line).count());
    hits
}

/// Apply the substitution line by line so `^`/`$` anchor a line, not the file,
/// and the line terminators are copied through untouched.
fn rewrite_lines(regex: &Regex, substitution: &Substitution, bytes: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(bytes.len());
    let mut hits = 0;
    for_each_line(bytes, |line, ending| {
        hits += regex.find_iter(line).count();
        out.extend_from_slice(&substitution.apply(regex, line));
        out.extend_from_slice(ending);
    });
    (out, hits)
}

/// Rewrite one file atomically, keeping its permissions. Returns the number of
/// replacements (0 when the content is already up to date).
fn rewrite_file(regex: &Regex, substitution: &Substitution, path: &Path) -> Result<usize> {
    let original = read_regular(path)?;
    let (replaced, hits) = rewrite_lines(regex, substitution, &original);
    if hits == 0 || replaced == original {
        return Ok(0);
    }
    write_atomic(path, &replaced)?;
    Ok(hits)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let permissions = fs::metadata(path).ok().map(|m| m.permissions());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".agt-tmp.{stamp}"));
    let temp = path.with_file_name(name);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| anyhow!("[FILE_WRITE_FAILED] {e}"))?;
    if let Err(e) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(&temp);
        return Err(anyhow!("[FILE_WRITE_FAILED] {e}"));
    }
    drop(file);
    if let Some(permissions) = permissions {
        let _ = fs::set_permissions(&temp, permissions);
    }
    fs::rename(&temp, path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        anyhow!("[FILE_WRITE_FAILED] {e}")
    })
}

#[cfg(test)]
#[path = "tests/tools_search_test.rs"]
mod tests;
