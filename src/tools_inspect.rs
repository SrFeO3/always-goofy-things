//! Read-only text inspection for `text_inspect`.
//!
//! Runs in-process (no shell, PATH, or child process) over a workspace file or
//! inline input and returns structured JSON: head/tail/sort/uniq lines,
//! line/word/byte/char counts, or md5/sha256 digests. Line rendering is shared
//! with `grep_search` through [`crate::tools_text`].

use std::fs;
use std::io::Read;

use anyhow::{Result, anyhow};
use md5::Md5;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::tools::resolve_workspace_path;
use crate::tools_text::{fit_items, render_line, split_lines};

/// Inline input and file caps in bytes (`read_file` / `json_query` parity).
const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 1000;
const MAX_OFFSET: usize = 10_000;

fn invalid_args(msg: &str) -> anyhow::Error {
    anyhow!("[INVALID_ARGUMENTS] {msg}")
}

fn inspect_failed() -> anyhow::Error {
    anyhow!("[INSPECT_FAILED] Text inspection failed.")
}

fn security_violation() -> anyhow::Error {
    anyhow!("[SECURITY_VIOLATION] Path is outside the workspace.")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Head,
    Tail,
    Count,
    Hash,
    Sort,
    Uniq,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Tail => "tail",
            Self::Count => "count",
            Self::Hash => "hash",
            Self::Sort => "sort",
            Self::Uniq => "uniq",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Algorithm {
    Sha256,
    Md5,
}

impl Algorithm {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Md5 => "md5",
        }
    }
}

/// Validated request with the input already read (bounded).
struct Request {
    mode: Mode,
    limit: usize,
    offset: usize,
    algorithm: Algorithm,
    reverse: bool,
    unique: bool,
    data: Vec<u8>,
}

impl Request {
    fn parse(args: &Value) -> Result<Self> {
        let mode = match opt_str(args, "mode")? {
            Some("head") => Mode::Head,
            Some("tail") => Mode::Tail,
            Some("count") => Mode::Count,
            Some("hash") => Mode::Hash,
            Some("sort") => Mode::Sort,
            Some("uniq") => Mode::Uniq,
            Some(_) => {
                return Err(invalid_args(
                    "'mode' must be head, tail, count, hash, sort, or uniq.",
                ));
            }
            None => {
                return Err(invalid_args(
                    "'mode' is required (head, tail, count, hash, sort, or uniq).",
                ));
            }
        };

        let has_path = present(args, "path");
        let has_input = present(args, "input");
        if has_path && has_input {
            return Err(invalid_args("Provide only one of 'path' or 'input'."));
        }
        if !has_path && !has_input {
            return Err(invalid_args("Provide 'path' or 'input'."));
        }

        let limit_allowed = matches!(mode, Mode::Head | Mode::Tail | Mode::Sort | Mode::Uniq);
        let offset_allowed = matches!(mode, Mode::Head | Mode::Sort | Mode::Uniq);

        // A mode-inapplicable argument is rejected rather than silently ignored.
        if present(args, "limit") && !limit_allowed {
            return Err(invalid_args(
                "'limit' applies only to head, tail, sort, and uniq.",
            ));
        }
        if present(args, "offset") && !offset_allowed {
            return Err(invalid_args(
                "'offset' applies only to head, sort, and uniq.",
            ));
        }
        if present(args, "algorithm") && mode != Mode::Hash {
            return Err(invalid_args("'algorithm' applies only to hash."));
        }
        // Boolean flags default to false, which is treated as unspecified so a
        // client that serializes defaults is not rejected.
        let reverse = opt_bool_flag(args, "reverse")?;
        if reverse.is_some() && mode != Mode::Sort {
            return Err(invalid_args("'reverse' applies only to sort."));
        }
        let unique = opt_bool_flag(args, "unique")?;
        if unique.is_some() && mode != Mode::Sort {
            return Err(invalid_args("'unique' applies only to sort."));
        }

        let limit = if limit_allowed {
            let limit = opt_usize(args, "limit")?.unwrap_or(DEFAULT_LIMIT);
            if !(1..=MAX_LIMIT).contains(&limit) {
                return Err(invalid_args("'limit' must be between 1 and 1000."));
            }
            limit
        } else {
            DEFAULT_LIMIT
        };
        let offset = if offset_allowed {
            let offset = opt_usize(args, "offset")?.unwrap_or(0);
            if offset > MAX_OFFSET {
                return Err(invalid_args("'offset' must be at most 10000."));
            }
            offset
        } else {
            0
        };
        let algorithm = if mode == Mode::Hash {
            match opt_str(args, "algorithm")? {
                None | Some("sha256") => Algorithm::Sha256,
                Some("md5") => Algorithm::Md5,
                Some(_) => return Err(invalid_args("'algorithm' must be sha256 or md5.")),
            }
        } else {
            Algorithm::Sha256
        };

        let data = if has_path {
            let path = opt_str(args, "path")?.unwrap_or_default();
            if path.is_empty() {
                return Err(invalid_args("'path' must not be empty."));
            }
            read_workspace_file(path)?
        } else {
            let input = opt_str(args, "input")?.unwrap_or_default();
            if input.len() > MAX_INPUT_BYTES {
                return Err(invalid_args("'input' exceeds 10 MiB."));
            }
            input.as_bytes().to_vec()
        };

        Ok(Self {
            mode,
            limit,
            offset,
            algorithm,
            reverse: reverse.unwrap_or(false),
            unique: unique.unwrap_or(false),
            data,
        })
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid_args(&format!("'{key}' must be a string."))),
    }
}

fn opt_usize(args: &Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| invalid_args(&format!("'{key}' must be a non-negative integer."))),
        Some(_) => Err(invalid_args(&format!(
            "'{key}' must be a non-negative integer."
        ))),
    }
}

fn present(args: &Value, key: &str) -> bool {
    !matches!(args.get(key), None | Some(Value::Null))
}

/// Boolean flag where `false` (the default) counts as unspecified.
fn opt_bool_flag(args: &Value, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some(true)),
        Some(_) => Err(invalid_args(&format!("'{key}' must be a boolean."))),
    }
}

/// Resolve a workspace path and read it with a hard cap. `.git` and hidden
/// files are allowed, matching `read_file`.
fn read_workspace_file(path: &str) -> Result<Vec<u8>> {
    let root = crate::tools::workspace_root_or_cwd();
    let resolved = resolve_workspace_path(&root, path).map_err(|_| security_violation())?;
    let meta = fs::metadata(&resolved)
        .map_err(|_| invalid_args("'path' does not exist or is not a file."))?;
    if !meta.is_file() {
        return Err(invalid_args("'path' must be a file."));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(invalid_args("input file exceeds 10 MiB."));
    }
    let file = fs::File::open(&resolved).map_err(|_| inspect_failed())?;
    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| inspect_failed())?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(invalid_args("input file exceeds 10 MiB."));
    }
    Ok(buf)
}

/// Entry point for the `text_inspect` tool.
pub(crate) async fn execute_text_inspect(args: &Value) -> Result<Value> {
    let request = Request::parse(args)?;
    let max_output = crate::tools_process::tool_limits().max_output_bytes;
    // Share the search semaphore so text walks do not stack up behind each other.
    let _permit = crate::tools_search::SEARCH_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| inspect_failed())?;
    tokio::task::spawn_blocking(move || run(request, max_output))
        .await
        .map_err(|_| inspect_failed())?
}

fn run(request: Request, max_output: usize) -> Result<Value> {
    Ok(match request.mode {
        Mode::Head => head(&request, max_output),
        Mode::Tail => tail(&request, max_output),
        Mode::Count => count(&request),
        Mode::Hash => hash(&request),
        Mode::Sort => sort_mode(&request, max_output),
        Mode::Uniq => uniq_mode(&request, max_output),
    })
}

/// Lines in byte order (stable), optionally reversed and/or deduped after
/// sorting (`sort`, `sort -r`, `sort -u`, `sort -r -u`).
fn sort_mode(request: &Request, max_output: usize) -> Value {
    let lines = split_lines(&request.data);
    let mut order: Vec<usize> = (0..lines.len()).collect();
    if request.reverse {
        order.sort_by(|&a, &b| lines[b].cmp(lines[a]));
    } else {
        order.sort_by(|&a, &b| lines[a].cmp(lines[b]));
    }
    if request.unique {
        let mut prev: Option<&[u8]> = None;
        order.retain(|&idx| {
            let line = lines[idx];
            let keep = prev != Some(line);
            if keep {
                prev = Some(line);
            }
            keep
        });
    }
    page_transformed(request, &lines, &order, max_output, Mode::Sort)
}

/// Order-preserving dedupe keeping the first occurrence.
fn uniq_mode(request: &Request, max_output: usize) -> Value {
    use std::collections::HashSet;
    let lines = split_lines(&request.data);
    let mut seen: HashSet<&[u8]> = HashSet::new();
    let mut order: Vec<usize> = Vec::new();
    for (idx, &line) in lines.iter().enumerate() {
        if seen.insert(line) {
            order.push(idx);
        }
    }
    page_transformed(request, &lines, &order, max_output, Mode::Uniq)
}

/// Pages over a transformed line order (source indices). Keeps the page head
/// on the output cap, with the same cursor rules as `head`.
fn page_transformed(
    request: &Request,
    lines: &[&[u8]],
    order: &[usize],
    max_output: usize,
    mode: Mode,
) -> Value {
    let total = order.len();
    let start = request.offset.min(total);
    let end = (start + request.limit).min(total);
    let more = end < total;

    let mut entries: Vec<Value> = order[start..end]
        .iter()
        .map(|&idx| line_entry(idx, lines[idx]))
        .collect();
    let sizes = entry_sizes(&entries);
    let keep = fit_items(
        skeleton_len(&transform_skeleton(mode, request, entries.len(), total)),
        &sizes,
        max_output,
    );
    let mut byte_limit = false;
    let mut omitted = 0usize;
    if keep < entries.len() {
        omitted = sizes[keep..].iter().sum();
        entries.truncate(keep);
        byte_limit = true;
    }

    let returned = entries.len();
    let line_limit = more && !byte_limit && returned == request.limit;
    let next_offset = (byte_limit || line_limit)
        .then(|| request.offset + returned)
        .filter(|_| returned > 0);

    let mut reasons: Vec<&str> = Vec::new();
    if byte_limit {
        reasons.push("byte_limit");
    }
    if line_limit {
        reasons.push("line_limit");
    }

    let mut map = serde_json::Map::new();
    map.insert("mode".to_string(), json!(mode.as_str()));
    if mode == Mode::Sort {
        map.insert("reverse".to_string(), json!(request.reverse));
        map.insert("unique".to_string(), json!(request.unique));
    }
    map.insert("total_lines".to_string(), json!(total));
    map.insert("offset".to_string(), json!(request.offset));
    map.insert("lines".to_string(), Value::Array(entries));
    map.insert("returned".to_string(), json!(returned));
    map.insert("truncated".to_string(), json!(!reasons.is_empty()));
    map.insert("truncated_reasons".to_string(), json!(reasons));
    if let Some(next) = next_offset {
        map.insert("next_offset".to_string(), json!(next));
        map.insert(
            "hint".to_string(),
            json!(format!(
                "Results truncated; continue with offset={next} or raise --max-tool-result-bytes."
            )),
        );
    } else if byte_limit {
        map.insert(
            "hint".to_string(),
            json!("No lines fit in --max-tool-result-bytes; raise it or lower 'limit'."),
        );
    }
    if byte_limit {
        map.insert("output_bytes_omitted".to_string(), json!(omitted));
    }
    Value::Object(map)
}

/// Conservative upper bound of the metadata used to budget a sort/uniq page.
fn transform_skeleton(mode: Mode, request: &Request, page_len: usize, total: usize) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("mode".to_string(), json!(mode.as_str()));
    if mode == Mode::Sort {
        map.insert("reverse".to_string(), json!(request.reverse));
        map.insert("unique".to_string(), json!(request.unique));
    }
    map.insert("total_lines".to_string(), json!(total));
    map.insert("offset".to_string(), json!(u64::MAX));
    map.insert("lines".to_string(), json!([]));
    map.insert("returned".to_string(), json!(page_len));
    map.insert("truncated".to_string(), json!(true));
    map.insert(
        "truncated_reasons".to_string(),
        json!(["line_limit", "byte_limit"]),
    );
    map.insert("next_offset".to_string(), json!(u64::MAX));
    map.insert("output_bytes_omitted".to_string(), json!(u64::MAX));
    map.insert("hint".to_string(), json!("x".repeat(256)));
    Value::Object(map)
}

/// Lines `offset..offset+limit` with a forward cursor. Keeps the first lines
/// when the page exceeds the output cap.
fn head(request: &Request, max_output: usize) -> Value {
    let lines = split_lines(&request.data);
    let total = lines.len();
    let start = request.offset.min(total);
    let end = (start + request.limit).min(total);
    let more = end < total;

    let mut entries: Vec<Value> = (start..end).map(|i| line_entry(i, lines[i])).collect();
    let sizes = entry_sizes(&entries);
    let keep = fit_items(
        skeleton_len(&head_skeleton(entries.len())),
        &sizes,
        max_output,
    );
    let mut byte_limit = false;
    let mut omitted = 0usize;
    if keep < entries.len() {
        omitted = sizes[keep..].iter().sum();
        entries.truncate(keep);
        byte_limit = true;
    }

    let returned = entries.len();
    // `line_limit` means a full window was returned and more lines remain; it
    // never coexists with `byte_limit`.
    let line_limit = more && !byte_limit && returned == request.limit;
    let next_offset = (byte_limit || line_limit)
        .then(|| request.offset + returned)
        .filter(|_| returned > 0);

    let mut reasons: Vec<&str> = Vec::new();
    if byte_limit {
        reasons.push("byte_limit");
    }
    if line_limit {
        reasons.push("line_limit");
    }

    let mut map = serde_json::Map::new();
    map.insert("mode".to_string(), json!("head"));
    map.insert("offset".to_string(), json!(request.offset));
    map.insert("lines".to_string(), Value::Array(entries));
    map.insert("returned".to_string(), json!(returned));
    map.insert("truncated".to_string(), json!(!reasons.is_empty()));
    map.insert("truncated_reasons".to_string(), json!(reasons));
    if let Some(next) = next_offset {
        map.insert("next_offset".to_string(), json!(next));
        map.insert(
            "hint".to_string(),
            json!(format!(
                "Results truncated; continue with offset={next} or raise --max-tool-result-bytes."
            )),
        );
    } else if byte_limit {
        map.insert(
            "hint".to_string(),
            json!("No lines fit in --max-tool-result-bytes; raise it or lower 'limit'."),
        );
    }
    if byte_limit {
        map.insert("output_bytes_omitted".to_string(), json!(omitted));
    }
    Value::Object(map)
}

/// The last `min(limit, total_lines)` lines. Keeps the last lines when the
/// page exceeds the output cap.
fn tail(request: &Request, max_output: usize) -> Value {
    let lines = split_lines(&request.data);
    let total = lines.len();
    let width = request.limit.min(total);
    let start = total - width;

    let mut entries: Vec<Value> = (start..total).map(|i| line_entry(i, lines[i])).collect();
    let sizes = entry_sizes(&entries);
    let keep = fit_items(
        skeleton_len(&tail_skeleton(entries.len(), total)),
        &sizes,
        max_output,
    );
    let mut byte_limit = false;
    let mut omitted = 0usize;
    if keep < entries.len() {
        let drop = entries.len() - keep;
        omitted = sizes[..drop].iter().sum();
        entries.drain(0..drop);
        byte_limit = true;
    }

    let returned = entries.len();
    let mut map = serde_json::Map::new();
    map.insert("mode".to_string(), json!("tail"));
    map.insert("total_lines".to_string(), json!(total));
    map.insert("lines".to_string(), Value::Array(entries));
    map.insert("returned".to_string(), json!(returned));
    map.insert("truncated".to_string(), json!(byte_limit));
    map.insert(
        "truncated_reasons".to_string(),
        json!(if byte_limit {
            vec!["byte_limit"]
        } else {
            Vec::<&str>::new()
        }),
    );
    if byte_limit {
        map.insert("output_bytes_omitted".to_string(), json!(omitted));
        let hint = if returned > 0 {
            format!(
                "Output capped; fetch older lines with mode=head offset={start} limit={} \
                 or raise --max-tool-result-bytes.",
                width - returned
            )
        } else {
            "No lines fit in --max-tool-result-bytes; raise it or lower 'limit'.".to_string()
        };
        map.insert("hint".to_string(), json!(hint));
    }
    Value::Object(map)
}

fn count(request: &Request) -> Value {
    let data = &request.data;
    let line_feeds = data.iter().filter(|&&b| b == b'\n').count();
    let line_count = line_feeds + usize::from(!data.is_empty() && !data.ends_with(b"\n"));
    let word_count = data
        .split(|&b| is_ascii_space(b))
        .filter(|token| !token.is_empty())
        .count();
    let char_count = String::from_utf8_lossy(data).chars().count();
    let max_line_bytes = split_lines(data)
        .iter()
        .map(|line| line.len())
        .max()
        .unwrap_or(0);
    json!({
        "mode": "count",
        "line_count": line_count,
        "word_count": word_count,
        "byte_count": data.len(),
        "char_count": char_count,
        "max_line_bytes": max_line_bytes,
    })
}

fn hash(request: &Request) -> Value {
    let digest: Vec<u8> = match request.algorithm {
        Algorithm::Sha256 => Sha256::digest(&request.data).to_vec(),
        Algorithm::Md5 => Md5::digest(&request.data).to_vec(),
    };
    json!({
        "mode": "hash",
        "algorithm": request.algorithm.as_str(),
        "hex": hex_lower(&digest),
        "bytes": request.data.len(),
    })
}

/// ASCII whitespace as `wc` counts it (includes vertical tab).
fn is_ascii_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn line_entry(idx: usize, line: &[u8]) -> Value {
    let (text, text_truncated, text_lossy) = render_line(line);
    json!({
        "line": idx + 1,
        "text": text,
        "text_truncated": text_truncated,
        "text_lossy": text_lossy,
    })
}

fn entry_sizes(entries: &[Value]) -> Vec<usize> {
    entries
        .iter()
        .map(|entry| serde_json::to_vec(entry).map(|v| v.len()).unwrap_or(0))
        .collect()
}

fn skeleton_len(value: &Value) -> usize {
    serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0)
}

/// Conservative upper bound of the metadata used to budget a head page.
fn head_skeleton(page_len: usize) -> Value {
    json!({
        "mode": "head",
        "offset": u64::MAX,
        "lines": [],
        "returned": page_len,
        "truncated": true,
        "truncated_reasons": ["line_limit", "byte_limit"],
        "next_offset": u64::MAX,
        "output_bytes_omitted": u64::MAX,
        "hint": "x".repeat(256),
    })
}

/// Conservative upper bound of the metadata used to budget a tail page.
fn tail_skeleton(page_len: usize, total: usize) -> Value {
    json!({
        "mode": "tail",
        "total_lines": total,
        "lines": [],
        "returned": page_len,
        "truncated": true,
        "truncated_reasons": ["byte_limit"],
        "output_bytes_omitted": u64::MAX,
        "hint": "x".repeat(256),
    })
}

#[cfg(test)]
#[path = "tests/tools_inspect_test.rs"]
mod tests;
