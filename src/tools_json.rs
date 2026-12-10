//! Read-only JSON query tool for `json_query`.
//!
//! Runs jq-compatible filters over workspace JSON/NDJSON. The parent validates
//! arguments and reads the input, then self-executes the same binary as a
//! hidden child. The child runs `jaq-core` under OS resource limits (CPU,
//! address space) and a wall-clock timeout, with an empty environment and no
//! file access; an AST deny-list blocks ambient I/O (env/input/debug/time).

use std::io::Read;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::tools_process::{ChildEnv, ChildOutcome, ChildRun, Keep};

/// Hidden subcommand used for the self-exec child.
pub(crate) const CHILD_SUBCOMMAND: &str = "__json_query";

/// Filter cap in bytes.
const MAX_FILTER_BYTES: usize = 4096;
/// Input cap in bytes (`read_file` parity).
const MAX_JSON_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;
const MAX_OFFSET: usize = 10_000;
/// CPU/wall bound for the child, independent of `--tool-timeout-secs` above it.
const CHILD_TIME_LIMIT_SECS: u64 = 10;
/// Extra wall time the parent allows before killing a child.
const PARENT_GRACE_SECS: u64 = 2;
/// Best-effort address-space cap for the child.
const CHILD_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;
/// Slack above `--max-tool-result-bytes` for the protocol envelope.
const SAFETY_VALVE_EXTRA: usize = 64 * 1024;
/// Safety valve when `--max-tool-result-bytes` is unlimited.
const SAFETY_VALVE_UNLIMITED: usize = 16 * 1024 * 1024;

fn invalid_args(msg: &str) -> anyhow::Error {
    anyhow!("[INVALID_ARGUMENTS] {msg}")
}

fn invalid_query() -> anyhow::Error {
    anyhow!("[INVALID_QUERY] query is empty, too long, or not valid jq syntax.")
}

fn json_failed() -> anyhow::Error {
    anyhow!("[JSON_FAILED] JSON query failed.")
}

fn json_timeout() -> anyhow::Error {
    anyhow!("[JSON_TIMEOUT] JSON query timed out.")
}

fn json_resource_limit() -> anyhow::Error {
    anyhow!("[JSON_RESOURCE_LIMIT] JSON query exceeded its resource limit.")
}

fn security_violation() -> anyhow::Error {
    anyhow!("[SECURITY_VIOLATION] Path is outside the workspace.")
}

/// Parent entry point for the `json_query` tool.
pub(crate) async fn execute_json_query(args: &Value) -> Result<Value> {
    let request = Request::parse(args)?;
    let limits = crate::tools_process::tool_limits();
    let max_output = limits.max_output_bytes;
    let envelope = request.envelope(max_output)?;

    let exe = std::env::current_exe().map_err(|_| json_failed())?;
    let argv = [CHILD_SUBCOMMAND];
    let child_secs = child_time_limit(limits.tool_timeout_secs);
    let safety = if max_output == 0 {
        SAFETY_VALVE_UNLIMITED
    } else {
        max_output.saturating_add(SAFETY_VALVE_EXTRA)
    };

    let spec = ChildRun {
        program: exe.as_os_str(),
        args: &argv,
        tool: "JSON",
        env: ChildEnv::Empty,
        stdin: Some(&envelope),
        timeout: Some(Duration::from_secs(child_secs + PARENT_GRACE_SECS)),
        cap: safety,
        keep: Keep::Head,
        cpu_secs: Some(child_secs),
        memory_bytes: Some(CHILD_MEMORY_BYTES),
        cwd: None,
    };

    let out = match crate::tools_process::run_child(spec).await {
        Ok(ChildOutcome::Exited(out)) => out,
        Ok(ChildOutcome::TimedOut) => return Err(json_timeout()),
        Err(_) => return Err(json_failed()),
    };

    if out.signal.is_some() {
        return Err(json_resource_limit());
    }
    if out.stdout_truncated {
        return Err(json_failed());
    }
    interpret_child(&out.stdout)
}

fn child_time_limit(configured: u64) -> u64 {
    if configured == 0 {
        CHILD_TIME_LIMIT_SECS
    } else {
        configured.min(CHILD_TIME_LIMIT_SECS)
    }
}

/// Turn the child's `{ok:...}` envelope into the tool result or an error.
fn interpret_child(stdout: &str) -> Result<Value> {
    let mut value: Value = serde_json::from_str(stdout.trim()).map_err(|_| json_failed())?;
    let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if ok {
        if let Some(obj) = value.as_object_mut() {
            obj.remove("ok");
        }
        Ok(value)
    } else {
        let code = value
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("JSON_FAILED");
        let message = value
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("JSON query failed.");
        Err(anyhow!("[{code}] {message}"))
    }
}

/// Validated parent request, ready to be framed for the child.
struct Request {
    query: String,
    slurp: bool,
    null_input: bool,
    limit: usize,
    offset: usize,
    input: Vec<u8>,
}

impl Request {
    fn parse(args: &Value) -> Result<Self> {
        let query = opt_str(args, "query")?.ok_or_else(|| invalid_args("'query' is required."))?;
        if query.is_empty() || query.len() > MAX_FILTER_BYTES {
            return Err(invalid_query());
        }
        let slurp = opt_bool(args, "slurp", false)?;
        let null_input = opt_bool(args, "null_input", false)?;
        let limit = opt_usize(args, "limit")?.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(invalid_args("'limit' must be between 1 and 1000."));
        }
        let offset = opt_usize(args, "offset")?.unwrap_or(0);
        if offset > MAX_OFFSET {
            return Err(invalid_args("'offset' must be at most 10000."));
        }

        let path = opt_str(args, "path")?;
        let inline = opt_str(args, "input")?;

        let input = if null_input {
            if path.is_some() || inline.is_some() || slurp {
                return Err(invalid_args(
                    "'null_input' cannot be combined with 'path', 'input', or 'slurp'.",
                ));
            }
            Vec::new()
        } else {
            match (path, inline) {
                (Some(_), Some(_)) => {
                    return Err(invalid_args("Provide only one of 'path' or 'input'."));
                }
                (None, None) => {
                    return Err(invalid_args(
                        "Provide 'path', 'input', or set 'null_input'.",
                    ));
                }
                (Some(path), None) => read_workspace_file(path)?,
                (None, Some(input)) => {
                    if input.len() > MAX_JSON_BYTES {
                        return Err(invalid_args("'input' exceeds 10 MiB."));
                    }
                    input.as_bytes().to_vec()
                }
            }
        };

        Ok(Self {
            query: query.to_string(),
            slurp,
            null_input,
            limit,
            offset,
            input,
        })
    }

    /// `[u32 BE meta_len][meta JSON][input bytes]`.
    fn envelope(&self, max_output: usize) -> Result<Vec<u8>> {
        let meta = json!({
            "query": self.query,
            "slurp": self.slurp,
            "null_input": self.null_input,
            "limit": self.limit,
            "offset": self.offset,
            "max_output": max_output,
        });
        let meta = serde_json::to_vec(&meta).map_err(|_| json_failed())?;
        let len = u32::try_from(meta.len()).map_err(|_| invalid_query())?;
        let mut out = Vec::with_capacity(4 + meta.len() + self.input.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&self.input);
        Ok(out)
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid_args(&format!("'{key}' must be a string."))),
    }
}

fn opt_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid_args(&format!("'{key}' must be a boolean."))),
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

/// Resolve a workspace path and read it with a hard cap. `.git` and hidden
/// files are allowed, matching `read_file`.
fn read_workspace_file(path: &str) -> Result<Vec<u8>> {
    let root = crate::tools::workspace_root_or_cwd();
    let resolved =
        crate::tools::resolve_workspace_path(&root, path).map_err(|_| security_violation())?;
    let meta = std::fs::metadata(&resolved)
        .map_err(|_| invalid_args("'path' does not exist or is not a file."))?;
    if !meta.is_file() {
        return Err(invalid_args("'path' must be a file."));
    }
    if meta.len() > MAX_JSON_BYTES as u64 {
        return Err(invalid_args("input file exceeds 10 MiB."));
    }
    let file = std::fs::File::open(&resolved).map_err(|_| json_failed())?;
    let mut buf = Vec::new();
    file.take(MAX_JSON_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| json_failed())?;
    if buf.len() > MAX_JSON_BYTES {
        return Err(invalid_args("input file exceeds 10 MiB."));
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Hidden child
// ---------------------------------------------------------------------------

/// Read the envelope from stdin, run the filter, and write one JSON object to
/// stdout. Handled errors are reported inside that object, so the exit code is
/// always 0; a crash or resource kill is visible to the parent as a signal.
pub(crate) fn run_child() -> Result<()> {
    use std::io::Write;
    let mut bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|_| json_failed())?;
    let response = process_envelope(&bytes);
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(&response);
    let _ = stdout.flush();
    Ok(())
}

/// Pure child logic: decode the envelope, run the filter, and return the
/// response JSON bytes. Kept free of stdin/stdout so it is unit-testable.
pub(crate) fn process_envelope(bytes: &[u8]) -> Vec<u8> {
    match run_filter(bytes) {
        Ok(result) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".to_string(), Value::Bool(true));
            obj.extend(result);
            serde_json::to_vec(&Value::Object(obj))
                .unwrap_or_else(|_| error_response("JSON_FAILED", "serialization failed"))
        }
        Err(err) => error_response(err.code, &err.message),
    }
}

fn error_response(code: &str, message: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({ "ok": false, "code": code, "message": message }))
        .unwrap_or_else(|_| b"{\"ok\":false,\"code\":\"JSON_FAILED\"}".to_vec())
}

struct ChildError {
    code: &'static str,
    message: String,
}

impl ChildError {
    fn new(code: &'static str, message: &str) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

#[derive(serde::Deserialize)]
struct Meta {
    query: String,
    #[serde(default)]
    slurp: bool,
    #[serde(default)]
    null_input: bool,
    limit: usize,
    #[serde(default)]
    offset: usize,
    max_output: usize,
}

fn run_filter(bytes: &[u8]) -> std::result::Result<serde_json::Map<String, Value>, ChildError> {
    if bytes.len() < 4 {
        return Err(ChildError::new("JSON_FAILED", "malformed envelope"));
    }
    let meta_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let meta_end = 4 + meta_len;
    if meta_end > bytes.len() {
        return Err(ChildError::new("JSON_FAILED", "malformed envelope"));
    }
    let meta: Meta = serde_json::from_slice(&bytes[4..meta_end])
        .map_err(|_| ChildError::new("JSON_FAILED", "malformed envelope"))?;
    let input = &bytes[meta_end..];

    if meta.query.is_empty() || meta.query.len() > MAX_FILTER_BYTES {
        return Err(ChildError::new(
            "INVALID_QUERY",
            "query is empty or too long",
        ));
    }
    if !(1..=MAX_LIMIT).contains(&meta.limit) || meta.offset > MAX_OFFSET {
        return Err(ChildError::new("JSON_FAILED", "invalid pagination"));
    }

    // Reject ambient I/O before compiling, so a denied call never runs.
    let ast = jaq_core::load::parse(&meta.query, |p| p.term())
        .ok_or_else(|| ChildError::new("INVALID_QUERY", "query is not valid jq syntax"))?;
    if term_denied(&ast) {
        return Err(ChildError::new(
            "INVALID_QUERY",
            "query uses a blocked filter (env/input/debug/time)",
        ));
    }

    let defs = jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs());
    let funs = jaq_core::funs()
        .chain(jaq_std::funs())
        .chain(jaq_json::funs());
    let loader = jaq_core::load::Loader::new(defs);
    let arena = jaq_core::load::Arena::default();
    let modules = loader
        .load(
            &arena,
            jaq_core::load::File {
                code: &meta.query,
                path: (),
            },
        )
        .map_err(|_| ChildError::new("INVALID_QUERY", "query failed to load"))?;
    let filter = jaq_core::Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|_| ChildError::new("INVALID_QUERY", "query failed to compile"))?;

    let mut collector = Collector::new(&meta);
    let run = |input: jaq_json::Val, collector: &mut Collector| {
        let ctx = jaq_core::Ctx::<jaq_core::data::JustLut<jaq_json::Val>>::new(
            &filter.lut,
            jaq_core::Vars::new([]),
        );
        for item in filter.id.run((ctx, input)) {
            match item {
                Ok(value) => collector.accept(value),
                // Normal runtime errors surface here; halt is denied, so this
                // is never a process exit.
                Err(_) => return Err(ChildError::new("JSON_FAILED", "filter failed at runtime")),
            }
            if collector.stop {
                break;
            }
        }
        Ok(())
    };

    if meta.null_input {
        collector.input_values = 0;
        run(jaq_json::Val::Null, &mut collector)?;
    } else {
        let values = parse_input(input)?;
        collector.input_values = values.len();
        if meta.slurp {
            let array: jaq_json::Val = values.into_iter().collect();
            run(array, &mut collector)?;
        } else {
            for value in values {
                run(value, &mut collector)?;
                if collector.stop {
                    break;
                }
            }
        }
    }

    Ok(collector.finish(&meta))
}

fn parse_input(bytes: &[u8]) -> std::result::Result<Vec<jaq_json::Val>, ChildError> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    // serde_json enforces a 128-level recursion limit and rejects non-standard
    // JSON, so a deeply nested input cannot overflow the recursive parser.
    let stream = serde_json::Deserializer::from_slice(bytes).into_iter::<Value>();
    for value in stream {
        value.map_err(|_| ChildError::new("INVALID_JSON", "input is not valid JSON"))?;
    }
    let mut values = Vec::new();
    for value in jaq_json::read::parse_many(bytes) {
        values.push(value.map_err(|_| ChildError::new("INVALID_JSON", "input is not valid JSON"))?);
    }
    Ok(values)
}

/// Accumulates output values across inputs while honoring `offset`, `limit`,
/// and the byte budget.
struct Collector {
    limit: usize,
    offset: usize,
    budget: usize,
    index: usize,
    input_values: usize,
    values: Vec<Value>,
    bytes: usize,
    more: bool,
    byte_limit: bool,
    omitted: usize,
    stop: bool,
}

impl Collector {
    fn new(meta: &Meta) -> Self {
        let budget = if meta.max_output > 0 {
            meta.max_output.saturating_sub(skeleton_len())
        } else {
            usize::MAX
        };
        Self {
            limit: meta.limit,
            offset: meta.offset,
            budget,
            index: 0,
            input_values: 0,
            values: Vec::new(),
            bytes: 0,
            more: false,
            byte_limit: false,
            omitted: 0,
            stop: false,
        }
    }

    fn accept(&mut self, value: jaq_json::Val) {
        if self.stop {
            return;
        }
        let index = self.index;
        self.index += 1;
        if index < self.offset {
            return;
        }
        if self.values.len() >= self.limit {
            self.more = true;
            self.stop = true;
            return;
        }
        let value = val_to_json(&value);
        let size = serde_json::to_vec(&value).map(|v| v.len()).unwrap_or(0);
        let cost = size.saturating_add(1);
        if self.bytes.saturating_add(cost) > self.budget {
            if self.values.is_empty() {
                // Never return an empty page for a byte limit: that would make
                // pagination loop forever on a single oversized value.
                self.bytes = self.bytes.saturating_add(cost);
                self.values.push(value);
            } else {
                self.omitted = size;
            }
            self.byte_limit = true;
            self.stop = true;
            return;
        }
        self.bytes = self.bytes.saturating_add(cost);
        self.values.push(value);
    }

    fn finish(self, meta: &Meta) -> serde_json::Map<String, Value> {
        let truncated = self.more || self.byte_limit;
        let page_len = self.values.len();
        let mut reasons = Vec::new();
        if self.more {
            reasons.push("value_limit");
        }
        if self.byte_limit {
            reasons.push("byte_limit");
        }

        let mut map = serde_json::Map::new();
        map.insert("values".to_string(), Value::Array(self.values));
        map.insert("input_values".to_string(), json!(self.input_values));
        map.insert("offset".to_string(), json!(meta.offset));
        map.insert("total_values".to_string(), json!(page_len));
        map.insert("truncated".to_string(), json!(truncated));
        map.insert("truncated_reasons".to_string(), json!(reasons));
        if truncated && page_len > 0 {
            map.insert(
                "next_offset".to_string(),
                json!(meta.offset.saturating_add(page_len)),
            );
        }
        if self.byte_limit {
            map.insert("output_bytes_omitted".to_string(), json!(self.omitted));
        }
        map
    }
}

/// Conservative size of the response envelope, used to budget the page.
fn skeleton_len() -> usize {
    let skeleton = json!({
        "ok": true,
        "values": [],
        "input_values": u64::MAX,
        "offset": u64::MAX,
        "total_values": u64::MAX,
        "truncated": true,
        "truncated_reasons": ["value_limit", "byte_limit"],
        "next_offset": u64::MAX,
        "output_bytes_omitted": u64::MAX,
    });
    serde_json::to_vec(&skeleton).map(|v| v.len()).unwrap_or(0)
}

/// Convert a jaq value to standard JSON. Non-finite numbers become null and
/// byte strings are decoded lossily, so the result always parses as JSON.
fn val_to_json(value: &jaq_json::Val) -> Value {
    use jaq_json::Val;
    match value {
        Val::Null => Value::Null,
        Val::Bool(b) => Value::Bool(*b),
        Val::Num(n) => serde_json::from_str(&n.to_string()).unwrap_or(Value::Null),
        Val::BStr(b) | Val::TStr(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        Val::Arr(items) => Value::Array(items.iter().map(val_to_json).collect()),
        Val::Obj(entries) => {
            let mut map = serde_json::Map::new();
            for (key, value) in entries.iter() {
                map.insert(key_to_string(key), val_to_json(value));
            }
            Value::Object(map)
        }
    }
}

fn key_to_string(key: &jaq_json::Val) -> String {
    use jaq_json::Val;
    match key {
        Val::TStr(b) | Val::BStr(b) => String::from_utf8_lossy(b).into_owned(),
        Val::Null => "null".to_string(),
        Val::Bool(b) => b.to_string(),
        Val::Num(n) => n.to_string(),
        other => serde_json::to_string(&val_to_json(other)).unwrap_or_default(),
    }
}

/// Filters with ambient I/O, time, or process exit. Everything else is allowed
/// and bounded by the OS limits.
const DENY_FILTERS: &[&str] = &[
    "env",
    "getenv",
    "$ENV",
    "input",
    "inputs",
    "input_filename",
    "input_line_number",
    "debug",
    "stderr",
    "debug_empty",
    "stderr_empty",
    "now",
    "localtime",
    "strflocaltime",
    "halt",
    "halt_error",
];

fn is_denied_name(name: &str) -> bool {
    DENY_FILTERS.contains(&name)
}

/// Walk the parsed filter and reject denied calls or `$ENV` references. Path
/// keys such as `.env` are string terms, so they are not affected.
fn term_denied(term: &jaq_core::load::parse::Term<&str>) -> bool {
    use jaq_core::load::lex::StrPart;
    use jaq_core::load::parse::{BinaryOp, Term};
    use jaq_core::path::Part;

    match term {
        Term::Id | Term::Recurse | Term::Num(_) | Term::Break(_) => false,
        Term::Str(_, parts) => parts.iter().any(|part| match part {
            StrPart::Term(inner) => term_denied(inner),
            StrPart::Str(_) | StrPart::Char(_) => false,
        }),
        Term::Arr(None) => false,
        Term::Arr(Some(inner)) | Term::Neg(inner) | Term::Label(_, inner) => term_denied(inner),
        Term::Obj(pairs) => pairs
            .iter()
            .any(|(key, value)| term_denied(key) || value.as_ref().is_some_and(term_denied)),
        Term::BinOp(left, op, right) => {
            term_denied(left)
                || matches!(op, BinaryOp::Pipe(Some(pattern)) if pattern_denied(pattern))
                || term_denied(right)
        }
        Term::Fold(_, init, pattern, updates) => {
            term_denied(init) || pattern_denied(pattern) || updates.iter().any(term_denied)
        }
        Term::TryCatch(body, catch) => {
            term_denied(body) || catch.as_ref().is_some_and(|c| term_denied(c))
        }
        Term::IfThenElse(branches, otherwise) => {
            branches
                .iter()
                .any(|(cond, then)| term_denied(cond) || term_denied(then))
                || otherwise.as_ref().is_some_and(|e| term_denied(e))
        }
        Term::Def(defs, body) => defs.iter().any(|def| term_denied(&def.body)) || term_denied(body),
        Term::Call(name, args) => is_denied_name(name) || args.iter().any(term_denied),
        Term::Var(name) => is_denied_name(name),
        Term::Path(inner, path) => {
            term_denied(inner)
                || path.0.iter().any(|(part, _)| match part {
                    Part::Index(inner) => term_denied(inner),
                    Part::Range(start, end) => {
                        start.as_ref().is_some_and(term_denied)
                            || end.as_ref().is_some_and(term_denied)
                    }
                })
        }
    }
}

fn pattern_denied(pattern: &jaq_core::load::parse::Pattern<&str>) -> bool {
    use jaq_core::load::parse::Pattern;
    match pattern {
        Pattern::Var(_) => false,
        Pattern::Arr(items) => items.iter().any(pattern_denied),
        Pattern::Obj(pairs) => pairs
            .iter()
            .any(|(key, value)| term_denied(key) || pattern_denied(value)),
    }
}

#[cfg(test)]
#[path = "tests/tools_json_test.rs"]
mod tests;
