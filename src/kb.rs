//! Knowledge Base (KB) feature: the `kb_*` tools and the `/kb` command.
//!
//! Executes the five KB tools (read: `kb_search` / `kb_schema` /
//! `kb_read`, write: `kb_insert` / `kb_update`) and the `/kb` command
//! (add / list / delete / sync / backup / restore) against the single SQLite file
//! `<kb>/db/library.sqlite`. KB tools are KB-dedicated, with an approval
//! gate independent of `reflex` (`tools::confirm_execute_tool`).

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Result, anyhow, bail};
use rusqlite::{Connection, Transaction, params, params_from_iter};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::kb_schema;
use crate::startup;

/// Max items per `kb_insert` call (spec: quota).
const KB_INSERT_MAX_ITEMS: usize = 500;
/// Max JSON body bytes per `kb_insert` call (spec: quota).
const KB_INSERT_MAX_BYTES: usize = 1_000_000;
/// Default `kb_search` result truncation (overridden by --kb-max-bytes).
const KB_DEFAULT_MAX_BYTES: usize = 65536;
/// Stale `running` threshold: runs older than this are marked failed.
const STALE_RUN_HOURS: i64 = 24;
/// Machine-extraction label used in unit metadata.
const KB_PARSER_VERSION: &str = "0.3.0";

/// Keys of `documents.metadata` (JSON); single-use unit-metadata keys stay inline.
mod doc_meta {
    pub(super) const SIZE: &str = "size";
    pub(super) const MTIME: &str = "mtime";
    pub(super) const FILE_MISSING: &str = "file_missing";
    pub(super) const MISSING_AT: &str = "missing_at";
    pub(super) const EXTRACTION_ERROR: &str = "extraction_error";
    pub(super) const MACHINE_EXTRACT_OK: &str = "machine_extract_ok";
}

// ---------------------------------------------------------------------------
// Connection lock (single process-wide connection)
// ---------------------------------------------------------------------------

thread_local! {
    /// Same-thread hold flag of the KB connection lock. The std `Mutex` is
    /// non-reentrant: a KB helper called while the lock is already held on
    /// this thread would deadlock silently. `lock_conn()` checks this flag
    /// and rejects re-entrant acquisition with a clear error instead.
    static CONN_LOCK_HELD: Cell<bool> = const { Cell::new(false) };
}

/// RAII guard over the shared connection that keeps `CONN_LOCK_HELD` in sync.
pub(crate) struct ConnGuard<'a>(MutexGuard<'a, Connection>);

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        CONN_LOCK_HELD.with(|h| h.set(false));
    }
}

impl std::ops::Deref for ConnGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl std::ops::DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}

/// Acquire the shared connection lock. Re-entrant acquisition from the same
/// thread (a KB helper called while the lock is held) fails loudly instead of
/// deadlocking; a poisoned mutex maps to the usual `[KB_INTERNAL_ERROR]`.
pub(crate) fn lock_conn(ctx: &KbContext) -> Result<ConnGuard<'_>> {
    CONN_LOCK_HELD.with(|h| -> Result<()> {
        if h.get() {
            bail!(
                "[KB_INTERNAL_ERROR] Re-entrant acquisition of the KB connection lock would \
                 deadlock (std::sync::Mutex is not reentrant): do not call a KB helper while \
                 holding the lock."
            );
        }
        h.set(true);
        Ok(())
    })?;
    let guard = ctx.conn.lock().map_err(|e| {
        CONN_LOCK_HELD.with(|h| h.set(false));
        anyhow!("[KB_INTERNAL_ERROR] {}", e)
    })?;
    Ok(ConnGuard(guard))
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

/// KB run context: the KB directory, the shared SQLite connection, the byte
/// cap for `kb_search` results, and the `analysis_runs` id for this
/// process (run granularity = one process start, per spec).
pub(crate) struct KbContext {
    pub kb_dir: String,
    pub max_bytes: AtomicUsize,
    pub conn: Arc<Mutex<Connection>>,
    pub run_id: Uuid,
}

impl KbContext {
    /// Effective result byte cap (0 is normalised at construction).
    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// Apply a new `--kb-max-bytes` value to the live context.
    pub(crate) fn set_max_bytes(&self, configured: usize) {
        self.max_bytes
            .store(raw_max_bytes(configured), Ordering::Relaxed);
    }
}

/// Default KB root: `<data dir>/kb/kb-<sanitized cwd>-<hash8>`, one library
/// per working directory. The name is derived from the canonical working
/// directory (symlinks resolved, lowercased on Windows) so the same workspace
/// always maps to the same library. Call after the `-w` chdir.
pub(crate) fn default_kb_dir() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let canonical = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    let name_source = {
        let raw = canonical.to_string_lossy();
        if cfg!(windows) {
            raw.to_ascii_lowercase()
        } else {
            raw.into_owned()
        }
    };
    let sanitized: String = name_source
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let hash = {
        let mut hasher = Sha256::new();
        hasher.update(name_source.as_bytes());
        let digest = hasher.finalize();
        digest[..8]
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>()
    };
    crate::paths::get()
        .ok()
        .map(|paths| paths.kb_root().join(format!("kb-{}-{}", sanitized, hash)))
}

/// Build a `KbContext` from CLI config. The KB directory is always the
/// per-workspace default under the data directory (`kb/kb-<workdir>-<hash>`).
/// If the directory cannot be resolved or created, fails with
/// `[KB_CONFIG_ERROR]`; so does directory / DB / migration failure.
pub(crate) fn kb_context_from_config(config: &startup::Config) -> Result<Option<KbContext>> {
    let kb_dir = match default_kb_dir() {
        Some(d) => d.to_string_lossy().into_owned(),
        None => bail!(
            "[KB_CONFIG_ERROR] The application data directory could not be resolved; the KB \
             library cannot be located."
        ),
    };
    let db_dir = Path::new(&kb_dir).join("db");
    fs::create_dir_all(&db_dir).map_err(|e| {
        anyhow!(
            "[KB_CONFIG_ERROR] Knowledge base initialization failed at '{}': {}. \
             Check the directory permissions and that library.sqlite is not corrupted.",
            kb_dir,
            e
        )
    })?;
    let db_path = db_dir.join("library.sqlite");
    let conn = Connection::open(&db_path).map_err(|e| {
        anyhow!(
            "[KB_CONFIG_ERROR] Knowledge base initialization failed at '{}': {}. \
             Check the directory permissions and that library.sqlite is not corrupted.",
            kb_dir,
            e
        )
    })?;
    kb_schema::apply_pragmas(&conn)?;
    kb_schema::migrate(&conn)?;

    // Stale runs from a previous crash: running for > 24h -> failed.
    mark_stale_runs(&conn)?;
    // Run granularity = one KB process start.
    let run_id = Uuid::new_v4();
    conn.execute(
        "INSERT INTO analysis_runs (id, label, status, config) VALUES (?1, ?2, 'running', ?3)",
        params![
            run_id.to_string(),
            format!("auto {} {}", env!("CARGO_PKG_VERSION"), now_iso()),
            "{}"
        ],
    )
    .map_err(|e| anyhow!("[KB_CONFIG_ERROR] Failed to create analysis run: {}", e))?;

    Ok(Some(KbContext {
        kb_dir: kb_dir.to_string(),
        max_bytes: AtomicUsize::new(raw_max_bytes(config.kb_max_bytes)),
        conn: Arc::new(Mutex::new(conn)),
        run_id,
    }))
}

/// Mark any `running` run older than 24h as `failed` (crash recovery).
fn mark_stale_runs(conn: &Connection) -> Result<()> {
    let cutoff =
        jiff::Timestamp::from_second(jiff::Timestamp::now().as_second() - STALE_RUN_HOURS * 3600)
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] Invalid stale-run cutoff: {}", e))?
            .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
    conn.execute(
        "UPDATE analysis_runs SET status = 'failed', finished_at = ?1, summary = ?2 \
         WHERE status = 'running' AND started_at < ?1",
        params![cutoff, "stale run (previous crash)"],
    )
    .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] Failed to mark stale runs: {}", e))?;
    Ok(())
}

/// Mark this process's run as `completed` on normal exit (best effort).
pub(crate) fn kb_finish_run(ctx: &KbContext) {
    if let Ok(conn) = lock_conn(ctx) {
        let _ = conn.execute(
            "UPDATE analysis_runs SET status = 'completed', finished_at = ?1 \
             WHERE id = ?2 AND status = 'running'",
            params![now_iso(), ctx.run_id.to_string()],
        );
    }
}

fn raw_max_bytes(configured: usize) -> usize {
    if configured == 0 {
        KB_DEFAULT_MAX_BYTES
    } else {
        configured
    }
}

pub(crate) fn now_iso() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    let digest = h.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

fn nfkc(s: &str) -> String {
    s.nfkc().collect()
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_json_obj(s: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Ok(Map::new()),
    }
}

/// Merge `patch` into `target`; a null value removes the key (spec).
fn merge_json_obj(target: &mut Map<String, Value>, patch: &Value) -> Result<()> {
    let Some(obj) = patch.as_object() else {
        bail!("[KB_EXEC_ERROR] attributes / annotations must be JSON objects.");
    };
    for (k, v) in obj {
        if v.is_null() {
            target.remove(k);
        } else {
            target.insert(k.clone(), v.clone());
        }
    }
    Ok(())
}

fn json_to_text(v: Option<&Value>) -> Option<String> {
    v.map(|x| serde_json::to_string(x).unwrap_or_else(|_| "{}".to_string()))
}

/// Quote an identifier for safe interpolation into read SQL / PRAGMA.
fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Escape a file-system path for a `VACUUM INTO '...'`.
fn escape_sql_string(s: &str) -> String {
    s.replace('\'', "''")
}

/// Resolve `*_ref` / `*_id` pairs (local references resolved in a prior pass).
fn resolve_id_ref(
    item: &Value,
    id_field: &str,
    ref_field: &str,
    refs: &HashMap<String, (String, String)>,
) -> Result<Option<String>> {
    let id = item.get(id_field).and_then(|v| v.as_str());
    let rf = item.get(ref_field).and_then(|v| v.as_str());
    match (id, rf) {
        (Some(_), Some(_)) => bail!(
            "[KB_CONFLICT] Conflicting reference: specify either '{}' or '{}', not both.",
            id_field,
            ref_field
        ),
        (Some(i), None) => Ok(Some(i.to_string())),
        (None, Some(r)) => {
            let found = refs.get(r).ok_or_else(|| {
                anyhow!(
                    "[KB_REF_NOT_FOUND] Reference not found: '{}'. Refs are local to one kb_insert \
                     call: define the referenced item in the same call, or pass its UUID.",
                    r
                )
            })?;
            Ok(Some(found.1.clone()))
        }
        (None, None) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// kb_search
// ---------------------------------------------------------------------------

/// Build the `kb_search` tool definition (KB-dedicated, read-only).
pub(crate) fn build_kb_search_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "kb_search",
            "description": "Execute read-only SQL queries against the Knowledge Base (entities, claims, relations, conditions, events, and evidence with provenance). Use kb_schema first if you need to discover table structures. Only the single <kb>/db/library.sqlite file is reachable. Always include LIMIT to control the result size. Results are returned as CSV with a header row. Base answers about KB content on these results, not on memory, and cite the source unit(s). Prefer the v_*_current views so superseded document versions do not leak into answers.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "The SQL query to execute. Only read-only SELECT / WITH / EXPLAIN statements are allowed; any statement that may write is rejected. Always include LIMIT to prevent excessive data retrieval."
                    }
                },
                "required": ["query"]
            }
        }
    })
}

/// Read-only query sanitizer: strip leading comments/whitespace, then check
/// the first keyword. Combined with `prepare`-only execution (multi-statement
/// queries are structurally rejected).
fn sanitize_query(query: &str) -> Result<()> {
    let mut s = query.to_string();
    loop {
        let trimmed = s.trim_start().to_string();
        if trimmed.is_empty() {
            bail!(
                "[KB_READONLY_VIOLATION] Empty query. Write operations are not allowed. \
                 Only SELECT/WITH/EXPLAIN are permitted."
            );
        }
        if let Some(rest) = trimmed.strip_prefix("--") {
            if let Some(nl) = rest.find('\n') {
                s = rest[nl + 1..].to_string();
                continue;
            }
            bail!(
                "[KB_READONLY_VIOLATION] Query contains only comments. \
                 Only SELECT/WITH/EXPLAIN are permitted."
            );
        }
        if let Some(rest) = trimmed.strip_prefix("/*") {
            if let Some(end) = rest.find("*/") {
                s = rest[end + 2..].to_string();
                continue;
            }
            bail!("[KB_READONLY_VIOLATION] Unclosed block comment.");
        }
        s = trimmed;
        break;
    }
    let first = s.split_whitespace().next().unwrap_or("").to_uppercase();
    match first.as_str() {
        "SELECT" | "WITH" | "EXPLAIN" => Ok(()),
        _ => bail!(
            "[KB_READONLY_VIOLATION] Write operations are not allowed. \
             Only SELECT/WITH/EXPLAIN are permitted. Rewrite your query as a read-only operation."
        ),
    }
}

/// Execute a read-only query against the single KB sqlite file and return CSV.
pub(crate) fn execute_kb_search(ctx: &KbContext, query: &str) -> Result<Value> {
    sanitize_query(query)?;
    let conn = lock_conn(ctx)?;
    let mut stmt = conn.prepare(query).map_err(|e| {
        anyhow!(
            "[KB_SYNTAX_ERROR] Query syntax error: {}. Check your SQL syntax and try again \
             (use kb_schema to confirm table/column names).",
            e
        )
    })?;
    // Defense in depth: `readonly()` rejects any write; the keyword sanitizer
    // alone would let `WITH ... DELETE/UPDATE/INSERT ... RETURNING` through.
    if !stmt.readonly() {
        bail!(
            "[KB_READONLY_VIOLATION] Write operations are not allowed. \
             Only read-only SELECT/WITH/EXPLAIN statements are permitted."
        );
    }
    let csv = rows_to_csv(&mut stmt).map_err(|e| {
        anyhow!(
            "[KB_EXEC_ERROR] Execution error: {}. Verify table/column names exist \
             (use kb_schema to check) and that you are not writing (INSERT/UPDATE/DELETE).",
            e
        )
    })?;
    let truncated = truncate_body(&csv, ctx.max_bytes());
    Ok(json!({ "content": truncated }))
}

/// Render a prepared statement as CSV with a header row.
fn rows_to_csv(stmt: &mut rusqlite::Statement) -> Result<String> {
    let col_count = stmt.column_count();
    let headers: Vec<String> = (0..col_count)
        .map(|i| stmt.column_name(i).unwrap_or("").to_string())
        .collect();
    let mut out = String::new();
    out.push_str(&csv_join(&headers));
    out.push('\n');
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let mut vals: Vec<String> = Vec::with_capacity(col_count);
        for i in 0..col_count {
            vals.push(match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => String::new(),
                rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                rusqlite::types::ValueRef::Real(f) => f.to_string(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).to_string(),
                rusqlite::types::ValueRef::Blob(b) => format!("<blob {} bytes>", b.len()),
            });
        }
        out.push_str(&csv_join(&vals));
        out.push('\n');
    }
    Ok(out)
}

fn csv_join(fields: &[String]) -> String {
    fields
        .iter()
        .map(|f| {
            if f.contains(',') || f.contains('"') || f.contains('\n') || f.contains('\r') {
                format!("\"{}\"", f.replace('"', "\"\""))
            } else {
                f.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Truncate the CSV at `max_bytes`, cutting at a line boundary (falling back
/// to a UTF-8 boundary) and appending `[KB_TRUNCATED]` when it truncates.
fn truncate_body(body: &str, max_bytes: usize) -> String {
    if body.len() <= max_bytes {
        return body.to_string();
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !body.is_char_boundary(boundary) {
        boundary -= 1;
    }
    // Cut at the last complete line (a quoted field may still span lines).
    if let Some(last_nl) = body[..boundary].rfind('\n') {
        boundary = last_nl;
    }
    format!(
        "{}\n[KB_TRUNCATED] Result truncated at {} bytes. Use tighter WHERE filters, \
         GROUP BY aggregation, or smaller LIMIT to retrieve complete data.",
        &body[..boundary],
        max_bytes
    )
}

// ---------------------------------------------------------------------------
// kb_read
// ---------------------------------------------------------------------------

/// Build the `kb_read` tool definition (KB-dedicated, read-only).
pub(crate) fn build_kb_read_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "kb_read",
            "description": "Read the text of document units (paragraphs) from the Knowledge Base so you can analyze a document's content. Returns units in position order with their id, unit_type, position, page (for PDFs), parent_id, and text, plus a total count of matching units. Prefer this over kb_search for reading a document's body. A PDF paragraph carries its page number in `page`; read paragraphs in position order for the full text. Identify the document by EITHER its exact document_id (UUID) or a source/title key: pass 'source' and it is resolved to the CURRENT version automatically; if it matches several current documents the tool returns the candidate list for you to pick the right document_id.",
            "parameters": {
                "type": "object",
                "properties": {
                    "document_id": {
                        "type": "string",
                        "description": "UUID of the document (documents.id). Get it from /kb list or by querying documents via kb_search. Provide EITHER document_id OR source (not both)."
                    },
                    "source": {
                        "type": "string",
                        "description": "Registered source path or filename to resolve to the current version (superseded_by IS NULL). Accepts the exact source (e.g. 'data/rfc9110.txt'), a bare filename ('rfc9110.txt'), or a title ('rfc9110'). Resolves automatically when exactly one current document matches; otherwise returns a structured note listing the candidates."
                    },
                    "unit_type": {
                        "type": "string",
                        "description": "Optional filter; current documents use \"paragraph\"."
                    },
                    "start_position": {
                        "type": "integer",
                        "description": "Optional inclusive start position (0-based, document-wide paragraph index)."
                    },
                    "end_position": {
                        "type": "integer",
                        "description": "Optional inclusive end position (0-based, document-wide paragraph index)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Optional maximum units to return (default 50, max 500)."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Optional number of units to skip, for paging."
                    }
                },
                "required": []
            }
        }
    })
}

/// Read paragraph units in position order, bounded by `max_bytes` (trailing
/// units are trimmed to keep the JSON valid).
pub(crate) fn execute_kb_read(ctx: &KbContext, args: &Value) -> Result<Value> {
    let doc_id_arg = args
        .get("document_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let doc_id = match (doc_id_arg, source) {
        (Some(_), Some(_)) => {
            bail!("[KB_CONFLICT] Provide exactly one of 'document_id' or 'source', not both.")
        }
        (Some(id), None) => id.to_string(),
        (None, Some(key)) => {
            let conn = lock_conn(ctx)?;
            resolve_document_id(&conn, key)?
        }
        (None, None) => bail!(
            "[KB_MISSING_FIELDS] Provide 'document_id' (UUID) or 'source' (path/filename) to select the document."
        ),
    };
    let unit_type = args.get("unit_type").and_then(|v| v.as_str());
    let start = args.get("start_position").and_then(|v| v.as_i64());
    let end = args.get("end_position").and_then(|v| v.as_i64());
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, 500);
    let offset = args
        .get("offset")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);

    let conn = lock_conn(ctx)?;
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM document_units \
             WHERE document_id = ?1 AND obsolete = 0 \
               AND (?2 IS NULL OR unit_type = ?2) \
               AND (?3 IS NULL OR position >= ?3) \
               AND (?4 IS NULL OR position <= ?4)",
            params![doc_id, unit_type, start, end],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut stmt = conn
        .prepare(
            "SELECT id, unit_type, position, parent_id, text, \
                    json_extract(metadata, '$.source.page') AS page \
             FROM document_units \
             WHERE document_id = ?1 AND obsolete = 0 \
               AND (?2 IS NULL OR unit_type = ?2) \
               AND (?3 IS NULL OR position >= ?3) \
               AND (?4 IS NULL OR position <= ?4) \
             ORDER BY position, unit_type, rowid \
             LIMIT ?5 OFFSET ?6",
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Read failed: {}", e))?;

    let mut units: Vec<Value> = Vec::new();
    {
        let rows = stmt.query_map(params![doc_id, unit_type, start, end, limit, offset], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "unit_type": r.get::<_, String>(1)?,
                "position": r.get::<_, i64>(2)?,
                "parent_id": r.get::<_, Option<String>>(3)?,
                "text": r.get::<_, String>(4)?,
                "page": r.get::<_, Option<i64>>(5)?,
            }))
        })?;
        for row in rows.flatten() {
            units.push(row);
        }
    }

    let mut truncated = false;
    loop {
        let body = json!({ "status": "ok", "units": units.clone(), "total": total, "truncated": truncated });
        if units.is_empty()
            || serde_json::to_string(&body).map(|s| s.len()).unwrap_or(0) <= ctx.max_bytes()
        {
            return Ok(body);
        }
        units.pop();
        truncated = true;
    }
}

/// Resolve a `source`/`title` key to the id of its CURRENT document version.
/// A deterministic single match is resolved automatically; zero or several
/// matches return a structured note so the LLM can disambiguate (never a
/// silent guess, and never a superseded version).
fn resolve_document_id(conn: &Connection, key: &str) -> Result<String> {
    let has_sep = key.contains('/') || key.contains('\\');
    let rows: Vec<(String, String, String, String, String)> = if has_sep {
        // Path form: exact `source` (what /kb list shows).
        let mut stmt = conn
            .prepare(
                "SELECT id, source, title, version, analysis_status FROM documents \
                 WHERE superseded_by IS NULL AND source = ?1 ORDER BY source",
            )
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        stmt.query_map(params![key], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        // Bare filename / title: exact source, exact title, title-without-
        // extension, or a `*/<name>` source suffix.
        let stem = Path::new(key)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(key);
        let suffix = format!("%/{}", key);
        let mut stmt = conn
            .prepare(
                "SELECT id, source, title, version, analysis_status FROM documents \
                 WHERE superseded_by IS NULL \
                   AND (source = ?1 OR title = ?1 OR title = ?2 OR source LIKE ?3) \
                 ORDER BY source",
            )
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        stmt.query_map(params![key, stem, suffix], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    match rows.as_slice() {
        [] => bail!(
            "[KB_NOT_FOUND] No current document matches '{}'. Find the exact id with /kb list or \
             kb_search (SELECT id, source, title, version FROM documents WHERE superseded_by IS NULL), \
             then pass document_id.",
            key
        ),
        [(id, _, _, _, _)] => Ok(id.clone()),
        many => {
            let mut list = String::new();
            for (id, source, title, version, status) in many {
                list.push_str(&format!(
                    "\n  - source='{}' title='{}' version='{}' status='{}' id={}",
                    source, title, version, status, id
                ));
            }
            bail!(
                "[KB_AMBIGUOUS] '{}' matches {} current documents; pass the exact document_id of the \
                 intended one:{}",
                key,
                many.len(),
                list
            );
        }
    }
}

// ---------------------------------------------------------------------------
// kb_schema
// ---------------------------------------------------------------------------

/// Build the `kb_schema` tool definition.
pub(crate) fn build_kb_schema_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "kb_schema",
            "description": "Discover the schema of the Knowledge Base. List all tables, or describe a specific table's columns, types, purpose, sample values, and related tables. Call this BEFORE writing kb_search queries to understand the data structure. Also lists the provided views (e.g. v_claims_with_evidence) and the FTS table units_fts with the Japanese search rules (>=3 chars: MATCH phrase, 1-2 chars: LIKE). Prefer the v_*_current views to query only the current document versions (superseded versions are excluded).",
            "parameters": {
                "type": "object",
                "properties": {
                    "table": {
                        "type": "string",
                        "description": "Optional table or view name to describe. If omitted, lists all tables and views with their purpose and approximate row counts."
                    }
                },
                "required": []
            }
        }
    })
}

/// Approximate row counts from `sqlite_stat1` (never runs COUNT(*) at list
/// time). Falls back to an empty map when unavailable.
fn approx_row_counts(conn: &Connection) -> HashMap<String, i64> {
    let mut counts = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT tbl, stat FROM sqlite_stat1") else {
        return counts;
    };
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    if let Ok(iter) = rows {
        for row in iter.flatten() {
            let first = row.1.split_whitespace().next().unwrap_or("0");
            if let Ok(n) = first.parse::<i64>() {
                counts.entry(row.0).or_insert(n);
            }
        }
    }
    counts
}

/// Discover the schema: all tables/views, or one table in detail.
pub(crate) fn execute_kb_schema(ctx: &KbContext, table: Option<&str>) -> Result<Value> {
    let conn = lock_conn(ctx)?;
    let Some(name) = table.map(str::trim).filter(|s| !s.is_empty()) else {
        // List mode: whitelist the known KB tables / views (KB-dedicated:
        // unknown tables such as FTS shadow tables are never advertised).
        let meta = kb_schema::table_meta();
        let mut tables: Vec<(String, String)> = Vec::new();
        for t in kb_schema::KNOWLEDGE_TABLES {
            tables.push((t.to_string(), "table".to_string()));
        }
        for v in kb_schema::KNOWLEDGE_VIEWS {
            tables.push((v.to_string(), "view".to_string()));
        }
        tables.push((
            kb_schema::FTS_TABLE.to_string(),
            "table (FTS5 trigram)".to_string(),
        ));
        tables.sort();
        let counts = approx_row_counts(&conn);
        let items: Vec<Value> = tables
            .into_iter()
            .map(|(name, typ)| {
                let purpose = meta
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, p)| *p)
                    .unwrap_or("");
                json!({
                    "name": name,
                    "type": typ,
                    "purpose": purpose,
                    "approx_rows": counts.get(&name).copied().unwrap_or(0)
                })
            })
            .collect();
        return Ok(json!({ "status": "ok", "tables": items }));
    };

    // Detail mode.
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1 \
             AND type IN ('table','view'))",
            [name],
            |r| r.get(0),
        )
        .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
    if !exists {
        bail!(
            "[KB_EXEC_ERROR] Table or view not found: '{}'. Verify the name (use kb_schema with no table to list all).",
            name
        );
    }

    let purpose = kb_schema::table_meta()
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, p)| (*p).to_string())
        .unwrap_or_default();
    let notes = kb_schema::table_notes(name).unwrap_or("").to_string();

    let mut columns = Vec::new();
    {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({})", quote_ident(name)))
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] PRAGMA table_info failed: {}", e))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows.flatten() {
            columns.push(json!({ "name": row.0, "type": row.1, "pk": row.2 == 1 }));
        }
    }

    let mut samples: Vec<Value> = Vec::new();
    if !columns.is_empty()
        && let Ok(mut stmt) = conn.prepare(&format!("SELECT * FROM {} LIMIT 3", quote_ident(name)))
    {
        let col_names: Vec<String> = (0..stmt.column_count())
            .map(|i| stmt.column_name(i).unwrap_or("").to_string())
            .collect();
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                let mut rec: Map<String, Value> = Map::new();
                for (i, col) in col_names.iter().enumerate() {
                    rec.insert(
                        col.clone(),
                        match row.get_ref(i) {
                            Ok(rusqlite::types::ValueRef::Null) => Value::Null,
                            Ok(rusqlite::types::ValueRef::Integer(n)) => json!(n),
                            Ok(rusqlite::types::ValueRef::Real(f)) => json!(f),
                            Ok(rusqlite::types::ValueRef::Text(t)) => {
                                json!(String::from_utf8_lossy(t))
                            }
                            Ok(rusqlite::types::ValueRef::Blob(b)) => {
                                json!(format!("<blob {} bytes>", b.len()))
                            }
                            Err(_) => Value::Null,
                        },
                    );
                }
                samples.push(Value::Object(rec));
            }
        }
    }

    Ok(json!({
        "status": "ok",
        "table": name,
        "purpose": purpose,
        "notes": notes,
        "columns": columns,
        "samples": samples
    }))
}

// ---------------------------------------------------------------------------
// kb_insert
// ---------------------------------------------------------------------------

/// Build the `kb_insert` tool definition.
pub(crate) fn build_kb_insert_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "kb_insert",
            "description": "Insert extracted knowledge into the Knowledge Base. All items in one call are inserted atomically in a single transaction. Each item needs no id: new UUIDs are generated and returned. Use \"ref\"/\"*_ref\" local references to link items created in the same call. Every item belongs to the document given by document_id (for cross-document relations, pass \"null\" as document_id). Every claim, relation, and event must be accompanied by an evidence item with verbatim matched_text from its source unit: give the item a ref and add a matching evidence item (target_type + target_ref) in the same call. In a cross-document call, evidence needs source_unit_id so its document_id can be derived. Corrections follow the obsolete model: insert the replacement row, then mark the old row obsolete via kb_update. Entities are deduplicated: re-inserting an entity with the same name (normalized) and entity_type reuses the existing row (reported with reused=true). Relations, conditions, and events are also deduplicated by their full content key (relation: source+type+target, condition: target+type+expression, event: subject+event_type+start+end+sort_key) and reported with reused=true. Keep batches small (e.g. 10-25 items per call): the insert is all-or-nothing, so a single invalid reference rolls back the whole call.",
            "parameters": {
                "type": "object",
                "properties": {
                    "document_id": {
                        "type": "string",
                        "description": "UUID of the registered document (documents.id). Get it from the /kb add result or by querying documents via kb_search. Required. For cross-document relations pass \"null\"."
                    },
                    "entities": {
                        "type": "array",
                        "description": "Entities to insert. Item fields: name (required), entity_type (optional, e.g. organization/person/product/regulation), attributes (optional object), ref (optional local reference, e.g. \"e1\"). Re-inserting the same name + entity_type reuses the existing entity instead of creating a duplicate.",
                        "items": { "type": "object" }
                    },
                    "claims": {
                        "type": "array",
                        "description": "Claims/facts to insert. Item fields (all TOP-LEVEL, not nested): predicate (required); subject_id (UUID) OR subject_ref (local ref) OR subject_value (JSON object for an unextracted subject) - one is required; object_id / object_ref / object_value (optional, same forms); modality (optional, default assertion: fact/assertion/hypothesis/prediction/possibility/requirement/recommendation/opinion); polarity (optional: positive/negative); confidence (optional 0..1); attributes (optional object); ref (required so evidence can target this item).",
                        "items": { "type": "object" }
                    },
                    "relations": {
                        "type": "array",
                        "description": "Relations between knowledge items. Required: source_type + source_id (or source_ref), relation_type, target_type + target_id (or target_ref), and ref. Every relation needs an evidence item in the same call (target_type=\"relation\", target_ref=<ref>). Refs are local to one call: define referenced items in the same call. source_type/target_type: entity/claim/event/document_unit.",
                        "items": { "type": "object" }
                    },
                    "conditions": {
                        "type": "array",
                        "description": "Conditions attached to a claim (or rarely an event). Item fields: target_type (required, claim/event) + target_id (or target_ref), condition_type (required: prerequisite/exception/threshold/temporal/scope), expression (required object, e.g. {\"op\": \">=\", \"field\": \"amount\", \"value\": 1000000}).",
                        "items": { "type": "object" }
                    },
                    "events": {
                        "type": "array",
                        "description": "Events/timeline items. Item fields (TOP-LEVEL): event_type (optional); subject_id (or subject_ref, optional); start_time (optional text, ambiguous allowed e.g. \"around 2026\"); end_time (optional); sort_key (optional normalized key for sorting, e.g. \"2026-00-00\"); precision (optional: year/month/day); ref (required so evidence can target this item).",
                        "items": { "type": "object" }
                    },
                    "evidence": {
                        "type": "array",
                        "description": "Provenance: which source passage supports a target item. Item fields: target_type (required: entity/claim/relation/event/condition) + target_id (or target_ref); source_unit_id (or source_unit_ref; required for unit coverage and in cross-document calls); matched_text (required when source_unit_id is set: an exact verbatim excerpt from the unit BODY, never paraphrase or invent); start_offset/end_offset (optional character offsets; missing or drifted offsets are re-anchored from matched_text automatically); evidence_type (optional). Metadata lines ([pdf-review], [format-facts], [header], [footer], [image], ...) are NOT document content and must not be quoted.",
                        "items": { "type": "object" }
                    },
                    "canonical_entities": {
                        "type": "array",
                        "description": "Canonical entities for cross-document identity resolution. Item fields: name (required), entity_type (optional), aliases (optional array of strings), attributes (optional object), ref (optional). Re-inserting the same name + entity_type reuses the existing canonical entity.",
                        "items": { "type": "object" }
                    },
                    "entity_links": {
                        "type": "array",
                        "description": "Links from a document entity to a canonical entity. Item fields: entity_id (or entity_ref) and canonical_id (or canonical_ref) are required, confidence (optional 0..1), ref (optional).",
                        "items": { "type": "object" }
                    }
                },
                "required": ["document_id"]
            }
        }
    })
}

/// Insert extracted knowledge. All items in one call = one IMMEDIATE
/// transaction. Local `ref`/`*_ref` resolution happens before any INSERT.
pub(crate) fn execute_kb_insert(ctx: &KbContext, args: &Value) -> Result<Value> {
    let doc_id = args
        .get("document_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] Missing required 'document_id'."))?
        .to_string();
    let is_cross_doc = doc_id == "null";

    // Quotas.
    let body_size = serde_json::to_vec(args)
        .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?
        .len();
    if body_size > KB_INSERT_MAX_BYTES {
        bail!(
            "[KB_QUOTA_EXCEEDED] Too many items in one call (limit: {} items / 1MB). Split the insert into smaller calls.",
            KB_INSERT_MAX_ITEMS
        );
    }
    let total_items = [
        "entities",
        "claims",
        "relations",
        "conditions",
        "events",
        "canonical_entities",
        "entity_links",
        "evidence",
    ]
    .iter()
    .map(|k| {
        args.get(*k)
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    })
    .sum::<usize>();
    if total_items > KB_INSERT_MAX_ITEMS {
        bail!(
            "[KB_QUOTA_EXCEEDED] Too many items in one call (limit: {} items / 1MB). Split the insert into smaller calls.",
            KB_INSERT_MAX_ITEMS
        );
    }

    // Pass 1: assign ids and collect local refs (duplicate ref -> conflict).
    let mut refs: HashMap<String, (String, String)> = HashMap::new();
    let mut assigned: HashMap<String, Vec<(String, Value)>> = HashMap::new();
    const KINDS: [&str; 8] = [
        "entities",
        "claims",
        "relations",
        "conditions",
        "events",
        "canonical_entities",
        "entity_links",
        "evidence",
    ];
    for kind in KINDS {
        let items = match args.get(kind) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(items)) => items,
            Some(_) => bail!(
                "[KB_MISSING_FIELDS] '{}' must be an array of objects (do not send a JSON-encoded string).",
                kind
            ),
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let id = Uuid::new_v4().to_string();
            if let Some(r) = item.get("ref").and_then(|v| v.as_str()) {
                if refs.contains_key(r) {
                    bail!(
                        "[KB_CONFLICT] Conflicting reference: duplicate ref '{}'.",
                        r
                    );
                }
                refs.insert(r.to_string(), (kind.to_string(), id.clone()));
            }
            out.push((id.clone(), item.clone()));
        }
        assigned.insert(kind.to_string(), out);
    }

    let mut conn = lock_conn(ctx)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Failed to start transaction: {}", e))?;

    let mut inserted: Map<String, Value> = Map::new();
    let mut total = 0usize;
    // (target_type, final_id, ref_name) of inserted items that must be evidenced.
    let mut to_verify: Vec<(String, String, String)> = Vec::new();

    for kind in KINDS {
        let items = assigned.remove(kind).unwrap_or_default();
        let mut ids: Vec<Value> = Vec::with_capacity(items.len());
        for (id, item) in items {
            let final_id = insert_item(
                &tx,
                kind,
                &id,
                &item,
                &doc_id,
                is_cross_doc,
                &ctx.run_id,
                &refs,
            )?;
            let reused = final_id != id;
            if reused && let Some(r) = item.get("ref").and_then(|v| v.as_str()) {
                refs.insert(r.to_string(), (kind.to_string(), final_id.clone()));
            }
            let ref_name = item.get("ref").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(target_type) = evidence_target_type(kind) {
                to_verify.push((
                    target_type.to_string(),
                    final_id.clone(),
                    ref_name.to_string(),
                ));
            }
            ids.push(json!({
                "ref": if ref_name.is_empty() { Value::Null } else { Value::String(ref_name.to_string()) },
                "id": final_id,
                "reused": reused
            }));
            total += 1;
        }
        if !ids.is_empty() {
            inserted.insert(kind.to_string(), Value::Array(ids));
        }
    }

    // Evidence enforcement: every inserted claim/relation/event must have at
    // least one evidence row (from this call, or from an earlier call for a
    // reused row). Cross-document evidence's document_id is derived at insert.
    for (target_type, id, ref_name) in &to_verify {
        let n: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM evidence \
                 WHERE target_type = ?1 AND target_id = ?2 AND obsolete = 0",
                params![target_type, id],
                |r| r.get(0),
            )
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        if n == 0 {
            let label = if ref_name.is_empty() {
                format!("{} id '{}'", target_type, id)
            } else {
                format!("{} with ref '{}'", target_type, ref_name)
            };
            bail!(
                "[KB_EVIDENCE_REQUIRED] {} has no evidence in this call. Add an evidence item with \
                 target_type=\"{}\" and target_ref/target_id pointing at it.",
                label,
                target_type
            );
        }
    }

    tx.commit()
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Transaction commit failed: {}", e))?;

    Ok(json!({ "status": "ok", "inserted": inserted, "total": total }))
}

/// Map an insert kind to the evidence `target_type` it must carry. Returns
/// `None` for kinds that are not subject to evidence enforcement.
fn evidence_target_type(kind: &str) -> Option<&'static str> {
    match kind {
        "claims" => Some("claim"),
        "relations" => Some("relation"),
        "events" => Some("event"),
        _ => None,
    }
}

/// Insert a single knowledge item (dispatch by kind).
#[allow(clippy::too_many_arguments)]
fn insert_item(
    tx: &Transaction,
    kind: &str,
    id: &str,
    item: &Value,
    doc_id: &str,
    is_cross_doc: bool,
    run_id: &Uuid,
    refs: &HashMap<String, (String, String)>,
) -> Result<String> {
    let run = run_id.to_string();
    match kind {
        "entities" => {
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] entity.name is required."))?;
            let entity_type = item.get("entity_type").and_then(|v| v.as_str());
            let attributes = json_to_text(item.get("attributes")).unwrap_or_else(|| "{}".into());
            let norm = nfkc(name);
            // Dedup: reuse an existing non-obsolete entity (document, name_norm, entity_type).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM entities \
                     WHERE document_id = ?1 AND name_norm = ?2 AND entity_type IS ?3 AND obsolete = 0 \
                     LIMIT 1",
                    params![doc_id, norm, entity_type],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO entities (id, document_id, entity_type, name, name_norm, attributes, annotations, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7, 0)",
                params![id, doc_id, entity_type, name, norm, attributes, run],
            )
            .map_err(sql_insert_err)?;
        }
        "claims" => {
            let predicate = item
                .get("predicate")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] claim.predicate is required."))?;
            let subject_id = resolve_id_ref(item, "subject_id", "subject_ref", refs)?;
            let subject_value = if subject_id.is_none() {
                json_to_text(item.get("subject_value"))
            } else {
                None
            };
            if subject_id.is_none() && subject_value.is_none() {
                return Err(anyhow!(
                    "[KB_MISSING_FIELDS] claim.subject_id / subject_ref / subject_value is required (top-level fields, not nested under \"subject\")."
                ));
            }
            let object_id = resolve_id_ref(item, "object_id", "object_ref", refs)?;
            let object_value = if object_id.is_none() {
                json_to_text(item.get("object_value"))
            } else {
                None
            };
            if object_id.is_none()
                && object_value.is_none()
                && item.get("object").is_some_and(|v| !v.is_null())
            {
                return Err(anyhow!(
                    "[KB_MISSING_FIELDS] claim.object must be expressed as object_id, object_ref, or object_value (top-level); a bare \"object\" field is not stored."
                ));
            }
            let modality = item
                .get("modality")
                .and_then(|v| v.as_str())
                .unwrap_or("assertion");
            let polarity = item
                .get("polarity")
                .and_then(|v| v.as_str())
                .unwrap_or("positive");
            let confidence = item.get("confidence").and_then(|v| v.as_f64());
            let attributes = json_to_text(item.get("attributes")).unwrap_or_else(|| "{}".into());
            let fingerprint = build_claim_fingerprint(
                subject_id.as_deref().unwrap_or(""),
                subject_value.as_deref().unwrap_or(""),
                predicate,
                object_id.as_deref().unwrap_or(""),
                object_value.as_deref().unwrap_or(""),
                modality,
                polarity,
            );
            // Dedup: reuse an existing non-obsolete claim (document, fingerprint).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM claims \
                     WHERE document_id = ?1 AND fingerprint = ?2 AND obsolete = 0 \
                     LIMIT 1",
                    params![doc_id, fingerprint],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO claims (id, document_id, subject_id, subject_value, predicate, object_id, object_value, modality, polarity, fingerprint, confidence, attributes, annotations, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '{}', ?13, 0)",
                params![
                    id, doc_id, subject_id, subject_value, predicate, object_id, object_value,
                    modality, polarity, fingerprint, confidence, attributes, run
                ],
            )
            .map_err(sql_insert_err)?;
        }
        "relations" => {
            let relation_type = item
                .get("relation_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] relation.relation_type is required.")
                })?;
            let source_type = item
                .get("source_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] relation.source_type is required."))?;
            let source_id =
                resolve_id_ref(item, "source_id", "source_ref", refs)?.ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] relation.source_id / source_ref is required.")
                })?;
            let target_type = item
                .get("target_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] relation.target_type is required."))?;
            let target_id =
                resolve_id_ref(item, "target_id", "target_ref", refs)?.ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] relation.target_id / target_ref is required.")
                })?;
            let confidence = item.get("confidence").and_then(|v| v.as_f64());
            let attributes = json_to_text(item.get("attributes")).unwrap_or_else(|| "{}".into());
            let document_col: Option<&str> = if is_cross_doc { None } else { Some(doc_id) };
            // Dedup: reuse an existing non-obsolete relation (document_id, source,
            // relation_type, target).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM relations \
                     WHERE document_id IS ?1 AND source_type = ?2 AND source_id = ?3 \
                       AND relation_type = ?4 AND target_type = ?5 AND target_id = ?6 AND obsolete = 0 \
                     LIMIT 1",
                    params![document_col, source_type, source_id, relation_type, target_type, target_id],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO relations (id, document_id, source_type, source_id, relation_type, target_type, target_id, confidence, attributes, annotations, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '{}', ?10, 0)",
                params![
                    id, document_col, source_type, source_id, relation_type, target_type,
                    target_id, confidence, attributes, run
                ],
            )
            .map_err(sql_insert_err)?;
        }
        "conditions" => {
            let target_type = item
                .get("target_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] condition.target_type is required (claim/event).")
                })?;
            if target_type != "claim" && target_type != "event" {
                bail!("[KB_EXEC_ERROR] condition.target_type must be 'claim' or 'event'.");
            }
            let target_id =
                resolve_id_ref(item, "target_id", "target_ref", refs)?.ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] condition.target_id / target_ref is required.")
                })?;
            let condition_type = item
                .get("condition_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] condition.condition_type is required.")
                })?;
            let expression = json_to_text(item.get("expression"))
                .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] condition.expression is required."))?;
            // document_id auto-completed from the target (spec).
            let doc: Option<String> = tx
                .query_row(
                    "SELECT document_id FROM claims WHERE id = ?1 \
                     UNION SELECT document_id FROM events WHERE id = ?1",
                    [&target_id],
                    |r| r.get(0),
                )
                .ok();
            let doc = doc.filter(|d| !d.is_empty());
            // Dedup: reuse an existing non-obsolete condition (document_id, target, type).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM conditions \
                     WHERE document_id IS ?1 AND target_type = ?2 AND target_id = ?3 \
                       AND condition_type = ?4 AND expression = ?5 AND obsolete = 0 \
                     LIMIT 1",
                    params![doc, target_type, target_id, condition_type, expression],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO conditions (id, document_id, target_type, target_id, condition_type, expression, annotations, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7, 0)",
                params![id, doc, target_type, target_id, condition_type, expression, run],
            )
            .map_err(sql_insert_err)?;
        }
        "events" => {
            let event_type = item.get("event_type").and_then(|v| v.as_str());
            let subject_id = resolve_id_ref(item, "subject_id", "subject_ref", refs)?;
            let start_time = item.get("start_time").and_then(|v| v.as_str());
            let end_time = item.get("end_time").and_then(|v| v.as_str());
            let sort_key = item.get("sort_key").and_then(|v| v.as_str());
            let precision = item
                .get("precision")
                .and_then(|v| v.as_str())
                .unwrap_or("day");
            let attributes = json_to_text(item.get("attributes")).unwrap_or_else(|| "{}".into());
            // Dedup: reuse an existing non-obsolete event (document_id, subject,
            // event_type, sort_key).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM events \
                     WHERE document_id = ?1 AND subject_id IS ?2 AND event_type IS ?3 \
                       AND start_time IS ?4 AND end_time IS ?5 AND sort_key IS ?6 AND obsolete = 0 \
                     LIMIT 1",
                    params![
                        doc_id, subject_id, event_type, start_time, end_time, sort_key
                    ],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO events (id, document_id, event_type, subject_id, start_time, end_time, sort_key, precision, attributes, annotations, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '{}', ?10, 0)",
                params![
                    id, doc_id, event_type, subject_id, start_time, end_time, sort_key, precision,
                    attributes, run
                ],
            )
            .map_err(sql_insert_err)?;
        }
        "canonical_entities" => {
            let name = item.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
                anyhow!("[KB_MISSING_FIELDS] canonical_entities.name is required.")
            })?;
            let entity_type = item.get("entity_type").and_then(|v| v.as_str());
            let aliases = json_to_text(item.get("aliases")).unwrap_or_else(|| "[]".into());
            let attributes = json_to_text(item.get("attributes")).unwrap_or_else(|| "{}".into());
            // Dedup: reuse an existing non-obsolete canonical entity (name, entity_type).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM canonical_entities \
                     WHERE name = ?1 AND entity_type IS ?2 AND obsolete = 0 LIMIT 1",
                    params![name, entity_type],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO canonical_entities (id, name, entity_type, aliases, attributes, annotations, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, '{}', ?6, 0)",
                params![id, name, entity_type, aliases, attributes, run],
            )
            .map_err(sql_insert_err)?;
        }
        "entity_links" => {
            let entity_id =
                resolve_id_ref(item, "entity_id", "entity_ref", refs)?.ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] entity_links.entity_id / entity_ref is required.")
                })?;
            let canonical_id = resolve_id_ref(item, "canonical_id", "canonical_ref", refs)?
                .ok_or_else(|| {
                    anyhow!(
                        "[KB_MISSING_FIELDS] entity_links.canonical_id / canonical_ref is required."
                    )
                })?;
            let confidence = item.get("confidence").and_then(|v| v.as_f64());
            // Dedup: reuse an existing link (entity_id, canonical_id).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM entity_links WHERE entity_id = ?1 AND canonical_id = ?2 LIMIT 1",
                    params![entity_id, canonical_id],
                    |r| r.get(0),
                )
                .ok();
            if let Some(existing_id) = existing {
                return Ok(existing_id);
            }
            tx.execute(
                "INSERT INTO entity_links (id, entity_id, canonical_id, confidence, annotations, analysis_run_id) \
                 VALUES (?1, ?2, ?3, ?4, '{}', ?5)",
                params![id, entity_id, canonical_id, confidence, run],
            )
            .map_err(sql_insert_err)?;
        }
        "evidence" => {
            let target_type = item
                .get("target_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] evidence.target_type is required."))?;
            let target_id =
                resolve_id_ref(item, "target_id", "target_ref", refs)?.ok_or_else(|| {
                    anyhow!("[KB_MISSING_FIELDS] evidence.target_id / target_ref is required.")
                })?;
            let source_unit_id = resolve_id_ref(item, "source_unit_id", "source_unit_ref", refs)?;
            let matched_text = item.get("matched_text").and_then(|v| v.as_str());
            let evidence_type = item.get("evidence_type").and_then(|v| v.as_str());
            // Evidence belongs to a document. A cross-document call has no single
            // document, so derive it from the source unit (required in that case).
            let ev_doc: Option<String> = if is_cross_doc {
                match source_unit_id.as_deref() {
                    Some(suid) => tx
                        .query_row(
                            "SELECT document_id FROM document_units WHERE id = ?1",
                            [suid],
                            |r| r.get(0),
                        )
                        .ok(),
                    None => None,
                }
            } else {
                Some(doc_id.to_string())
            };
            let ev_doc = ev_doc.ok_or_else(|| {
                anyhow!(
                    "[KB_MISSING_FIELDS] evidence in a cross-document call needs a source_unit_id to derive its document_id."
                )
            })?;

            // `matched_text` is the re-anchor key: derive or repair the
            // character offsets here so an omitted or drifted offset never
            // becomes an unusable row. If the excerpt differs only by
            // whitespace/punctuation/markup, snap it to the actual body slice.
            // Inferred evidence (no source unit) has no offsets.
            let mut stored_matched: Option<String> = matched_text.map(str::to_string);
            let (start_offset, end_offset) = match source_unit_id.as_deref() {
                Some(suid) => {
                    let (text, unit_pos, unit_doc): (String, i64, String) = tx
                        .query_row(
                            "SELECT text, position, document_id FROM document_units \
                             WHERE id = ?1 AND obsolete = 0",
                            [suid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .map_err(|_| {
                            if suid.parse::<i64>().is_ok() {
                                anyhow!(
                                    "[KB_REF_NOT_FOUND] evidence.source_unit_id '{}' is a position, not a unit id. Pass the `id` from `<unit id=...>` (a UUID).",
                                    suid
                                )
                            } else {
                                anyhow!(
                                    "[KB_REF_NOT_FOUND] evidence.source_unit_id '{}' is not a current document unit.",
                                    suid
                                )
                            }
                        })?;
                    let excerpt = matched_text
                        .filter(|m| !m.trim().is_empty())
                        .ok_or_else(|| {
                            anyhow!(
                                "[KB_EVIDENCE_REQUIRED] evidence.matched_text is required when source_unit_id is set: copy an exact excerpt from the unit body."
                            )
                        })?;
                    let provided = lenient_i64(item.get("start_offset"))
                        .zip(lenient_i64(item.get("end_offset")))
                        .filter(|(s, e)| slice_matches_chars(&text, *s, *e, excerpt));
                    if let Some((s, e)) = provided {
                        (Some(s), Some(e))
                    } else if let Some((s, e)) = find_body_offsets(&text, excerpt) {
                        (Some(s), Some(e))
                    } else if let Some((s, e, slice)) = find_body_offsets_tolerant(&text, excerpt) {
                        // Keep the actual body text as the verbatim excerpt.
                        stored_matched = Some(slice);
                        (Some(s), Some(e))
                    } else if let Some((other_id, other_pos)) =
                        find_unit_with_excerpt(tx, &unit_doc, suid, excerpt)?
                    {
                        bail!(
                            "[KB_EVIDENCE_REQUIRED] matched_text is not found in source unit '{}' (position {}); it appears in unit '{}' (position {}). Use that unit's id, or quote text from the cited unit.",
                            suid,
                            unit_pos,
                            other_id,
                            other_pos
                        );
                    } else {
                        bail!(
                            "[KB_EVIDENCE_REQUIRED] matched_text is not found in source unit '{}' (position {}). Copy one sentence verbatim from that unit; do not paraphrase or combine units.",
                            suid,
                            unit_pos
                        );
                    }
                }
                None => (None, None),
            };
            tx.execute(
                "INSERT INTO evidence (id, document_id, source_unit_id, target_type, target_id, start_offset, end_offset, matched_text, evidence_type, analysis_run_id, obsolete) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
                params![
                    id, ev_doc, source_unit_id, target_type, target_id, start_offset, end_offset,
                    stored_matched.as_deref(), evidence_type, run
                ],
            )
            .map_err(sql_insert_err)?;
        }
        _ => unreachable!("validated item kind"),
    }
    Ok(id.to_string())
}

fn sql_insert_err(e: rusqlite::Error) -> anyhow::Error {
    let msg = e.to_string();
    if msg.contains("FOREIGN KEY constraint failed") || msg.contains("constraint failed") {
        anyhow!(
            "[KB_REF_NOT_FOUND] Insert failed (constraint): {}. Verify referenced ids exist \
             (query kb_search to find existing ids).",
            msg
        )
    } else {
        anyhow!("[KB_EXEC_ERROR] Insert failed: {}", msg)
    }
}

/// claims.fingerprint = sha256(normalized subject/predicate/object/modality),
/// first 16 hex chars (spec: derived column, auto-generated, no UNIQUE).
fn build_claim_fingerprint(
    subject_id: &str,
    subject_value: &str,
    predicate: &str,
    object_id: &str,
    object_value: &str,
    modality: &str,
    polarity: &str,
) -> String {
    let subject = if subject_id.is_empty() {
        subject_value
    } else {
        subject_id
    };
    let object = if object_id.is_empty() {
        object_value
    } else {
        object_id
    };
    let norm = format!(
        "{}|{}|{}|{}|{}",
        normalize_ws(&nfkc(subject)),
        normalize_ws(&nfkc(predicate)),
        normalize_ws(&nfkc(object)),
        normalize_ws(&nfkc(modality)),
        normalize_ws(&nfkc(polarity))
    );
    sha256_hex(&norm)[..16].to_string()
}

// ---------------------------------------------------------------------------
// kb_update
// ---------------------------------------------------------------------------

/// Build the `kb_update` tool definition.
pub(crate) fn build_kb_update_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "kb_update",
            "description": "Update existing Knowledge Base rows: merge attributes, or append annotations (versioned history is recorded automatically). Use this for analysis results: evaluations, classifications, uncertainty, missing-information findings. Never erase a row; correct by updating annotations (or adding a new row and marking the old one obsolete).",
            "parameters": {
                "type": "object",
                "properties": {
                    "target_type": {
                        "type": "string",
                        "description": "Row kind to update: documents / document_units / entities / claims / relations / conditions / events / evidence / canonical_entities."
                    },
                    "target_id": {
                        "type": "string",
                        "description": "UUID of the row to update."
                    },
                    "attributes": {
                        "type": "object",
                        "description": "Optional. Merged into the knowledge model attributes (existing keys overwritten; a key with null removes it)."
                    },
                    "annotations": {
                        "type": "object",
                        "description": "Optional. Merged into the analysis annotations; the previous value is kept in annotation_versions and the current value is the latest version. Reserved key on documents: \"analysis_status\" (pending/analyzing/analyzed/failed) transitions the document status; transitioning to analyzed also stamps analyzed_at."
                    },
                    "obsolete": {
                        "type": "boolean",
                        "description": "Optional. Set true to mark the row superseded on any knowledge table (replaced by a newer extraction). All knowledge tables support it: document_units / entities / claims / relations / conditions / events / evidence / canonical_entities."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional short reason for the change; recorded in annotation_versions.reason."
                    }
                },
                "required": ["target_type", "target_id"]
            }
        }
    })
}

fn has_attributes_column(target_type: &str) -> bool {
    matches!(
        target_type,
        "entities" | "claims" | "relations" | "events" | "canonical_entities"
    )
}

fn has_obsolete_column(target_type: &str) -> bool {
    matches!(
        target_type,
        "document_units"
            | "entities"
            | "claims"
            | "relations"
            | "conditions"
            | "events"
            | "evidence"
            | "canonical_entities"
    )
}

/// Update attributes / annotations (versioned) / obsolete on one row.
/// One call = one IMMEDIATE transaction; the current value always matches the
/// latest annotation_versions entry.
pub(crate) fn execute_kb_update(ctx: &KbContext, args: &Value) -> Result<Value> {
    let target_type = args
        .get("target_type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] Missing required 'target_type'."))?;
    if !kb_schema::UPDATE_TARGET_TYPES.contains(&target_type) {
        bail!(
            "[KB_EXEC_ERROR] Invalid target_type '{}'. Allowed: {}.",
            target_type,
            kb_schema::UPDATE_TARGET_TYPES.join(" / ")
        );
    }
    let target_id = args
        .get("target_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("[KB_MISSING_FIELDS] Missing required 'target_id'."))?
        .to_string();
    let attributes = args.get("attributes").cloned().filter(|v| !v.is_null());
    let annotations = args.get("annotations").cloned().filter(|v| !v.is_null());
    let obsolete = args
        .get("obsolete")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reason = args
        .get("reason")
        .and_then(|v| v.as_str())
        .map(String::from);
    if attributes.is_none() && annotations.is_none() && !obsolete {
        bail!(
            "[KB_MISSING_FIELDS] No update content: provide attributes, annotations, or obsolete."
        );
    }

    let mut conn = lock_conn(ctx)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Failed to start transaction: {}", e))?;

    // Load the current row generically (columns differ per table).
    let mut cur_attrs = "{}".to_string();
    let mut cur_annos = "{}".to_string();
    let mut doc_id: Option<String> = None;
    {
        let mut stmt = tx
            .prepare(&format!(
                "SELECT * FROM {} WHERE id = ?1",
                quote_ident(target_type)
            ))
            .map_err(|_| {
                anyhow!(
                    "[KB_NOT_FOUND] Target not found: {} '{}'. Verify the id via kb_search.",
                    target_type,
                    target_id
                )
            })?;
        let cols: Vec<String> = (0..stmt.column_count())
            .map(|i| stmt.column_name(i).unwrap_or("").to_string())
            .collect();
        let mut rows = stmt
            .query([&target_id])
            .map_err(|_| anyhow!("[KB_INTERNAL_ERROR] query failed"))?;
        let row = rows.next()?.ok_or_else(|| {
            anyhow!(
                "[KB_NOT_FOUND] Target not found: {} '{}'. Verify the id via kb_search.",
                target_type,
                target_id
            )
        })?;
        for (i, col) in cols.iter().enumerate() {
            if col == "attributes" {
                if let Ok(v) = row.get::<_, String>(i) {
                    cur_attrs = v;
                }
            } else if col == "annotations" {
                if let Ok(v) = row.get::<_, String>(i) {
                    cur_annos = v;
                }
            } else if col == "document_id"
                && let Ok(v) = row.get::<_, Option<String>>(i)
            {
                doc_id = v;
            }
        }
    }

    let mut attrs_obj = parse_json_obj(&cur_attrs)?;
    if let Some(a) = &attributes {
        merge_json_obj(&mut attrs_obj, a)?;
    }
    let new_attrs = serde_json::to_string(&attrs_obj)?;

    let mut anno_obj = parse_json_obj(&cur_annos)?;
    if let Some(a) = &annotations {
        merge_json_obj(&mut anno_obj, a)?;
    }
    if obsolete {
        anno_obj.insert("obsolete".to_string(), Value::Bool(true));
    }
    let new_annos = serde_json::to_string(&anno_obj)?;

    // Versioned history: max(version) + 1 for this target.
    let version: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM annotation_versions \
             WHERE target_type = ?1 AND target_id = ?2",
            params![target_type, target_id],
            |r| r.get(0),
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Failed to read annotation version: {}", e))?;
    tx.execute(
        "INSERT INTO annotation_versions (id, target_type, target_id, version, annotations, analysis_run_id, created_by, reason) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            Uuid::new_v4().to_string(),
            target_type,
            target_id,
            version,
            new_annos,
            ctx.run_id.to_string(),
            "kb_update",
            reason
        ],
    )
    .map_err(|e| anyhow!("[KB_EXEC_ERROR] Failed to append annotation version: {}", e))?;

    // Build the UPDATE (set params first, WHERE id last).
    let mut sets: Vec<String> = Vec::new();
    let mut vals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if has_attributes_column(target_type) {
        sets.push("attributes = ?".to_string());
        vals.push(Box::new(new_attrs));
    }
    sets.push("annotations = ?".to_string());
    vals.push(Box::new(new_annos));
    if obsolete && has_obsolete_column(target_type) {
        sets.push("obsolete = 1".to_string());
    }
    if target_type == "documents"
        && let Some(status) = anno_obj.get("analysis_status").and_then(|v| v.as_str())
    {
        if !matches!(status, "pending" | "analyzing" | "analyzed" | "failed") {
            bail!(
                "[KB_EXEC_ERROR] Invalid analysis_status '{}': allowed values are \
                 pending / analyzing / analyzed / failed.",
                status
            );
        }
        sets.push("analysis_status = ?".to_string());
        vals.push(Box::new(status.to_string()));
        if status == "analyzed" {
            sets.push("analyzed_at = ?".to_string());
            vals.push(Box::new(now_iso()));
        }
    }
    if sets.is_empty() {
        bail!(
            "[KB_MISSING_FIELDS] No update content: provide attributes, annotations, or obsolete."
        );
    }
    let sql = format!(
        "UPDATE {} SET {} WHERE id = ?{}",
        quote_ident(target_type),
        sets.join(", "),
        vals.len() + 1
    );
    vals.push(Box::new(target_id.clone()));
    tx.execute(&sql, params_from_iter(vals.iter().map(|b| b.as_ref())))
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Update failed: {}", e))?;

    // Parent documents.updated_at refresh (conditions / canonical_entities
    // excluded per spec).
    let doc_updated = if target_type == "documents" {
        let ts = now_iso();
        tx.execute(
            "UPDATE documents SET updated_at = ?1 WHERE id = ?2",
            params![ts, target_id],
        )?;
        ts
    } else if let Some(parent) = doc_id {
        if target_type != "conditions" {
            let ts = now_iso();
            tx.execute(
                "UPDATE documents SET updated_at = ?1 WHERE id = ?2",
                params![ts, parent],
            )?;
            ts
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    tx.commit()
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Transaction commit failed: {}", e))?;

    Ok(json!({
        "status": "ok",
        "version": version,
        "document_updated_at": doc_updated
    }))
}

// ---------------------------------------------------------------------------
// /kb command shared operations
// ---------------------------------------------------------------------------

/// Data file root of the KB directory.
fn data_dir(kb_dir: &str) -> PathBuf {
    Path::new(kb_dir).join("data")
}

/// Build the `source` key for a file: its path relative to `<kb>/data/`
/// (forward slashes). The `data/` directory itself is internal to the KB.
fn relative_source(root: &Path, file: &Path) -> Result<String> {
    let data = root.join("data");
    let rel = file.strip_prefix(&data).map_err(|_| {
        anyhow!(
            "[KB_FILE_ERROR] File is outside the KB data directory: '{}'",
            file.display()
        )
    })?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// `/kb add <path>`: register a file (copy into data/ when outside) and run
/// machine extraction. Returns a human-readable summary.
pub(crate) fn kb_add(ctx: &KbContext, path_arg: &str) -> Result<String> {
    let root = Path::new(&ctx.kb_dir);
    let data = data_dir(&ctx.kb_dir);
    fs::create_dir_all(&data)
        .map_err(|e| anyhow!("[KB_FILE_ERROR] Failed to create data dir: {}", e))?;

    let arg = PathBuf::from(path_arg);
    let file_path = if arg.is_absolute() {
        copy_into_data(&data, &arg, path_arg)?
    } else {
        // Relative: prefer a file already under data/; otherwise resolve
        // against the workspace (CWD) and copy it in (spec: files outside
        // data/ are copied into data/ first).
        let under_data = data.join(&arg);
        if under_data.exists() {
            under_data
        } else if arg.exists() {
            copy_into_data(&data, &arg, path_arg)?
        } else if let Some(name) = arg.file_name() {
            let by_name = data.join(name);
            if by_name.exists() {
                by_name
            } else {
                bail!(
                    "[KB_FILE_ERROR] File not found in KB data/ or workspace: '{}'.",
                    path_arg
                );
            }
        } else {
            bail!("[KB_FILE_ERROR] Invalid path: '{}'", path_arg);
        }
    };

    let rel_source = relative_source(root, &file_path)?;
    register_file(ctx, &file_path, &rel_source)
}

/// Copy `src` into `data/` (name collision -> KB_FILE_ERROR); returns the dest.
fn copy_into_data(data: &Path, src: &Path, path_arg: &str) -> Result<PathBuf> {
    if !src.exists() {
        bail!("[KB_FILE_ERROR] File not found: '{}'.", path_arg);
    }
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("[KB_FILE_ERROR] Invalid path: '{}'", path_arg))?;
    let dest = data.join(name);
    if dest.exists() {
        bail!(
            "[KB_FILE_ERROR] File '{}' already exists in {}. Register it or use a different name.",
            name,
            data.display()
        );
    }
    fs::copy(src, &dest).map_err(|e| {
        anyhow!(
            "[KB_FILE_ERROR] Failed to copy '{}' into {}: {}",
            path_arg,
            data.display(),
            e
        )
    })?;
    Ok(dest)
}

/// `/kb list`: all versions summary.
pub(crate) fn kb_list(ctx: &KbContext) -> Result<String> {
    let conn = lock_conn(ctx)?;
    let mut stmt = conn
        .prepare(
            "SELECT source, version, superseded_by, analysis_status, created_at, updated_at, metadata \
             FROM documents ORDER BY source, version",
        )
        .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })
        .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
    let mut lines = vec![format!(
        "{:<32} {:<12} {:<10} {:<12} {:<28} {:<28} missing",
        "source", "version", "status", "analysis", "created_at", "updated_at"
    )];
    let mut pending: Vec<String> = Vec::new();
    for row in rows.flatten() {
        let (source, version, superseded, status, created, updated, metadata) = row;
        let version_label = format!(
            "v{}{}",
            version,
            if superseded.is_some() { "(old)" } else { "" }
        );
        let meta_obj = parse_json_obj(&metadata).unwrap_or_default();
        let missing = meta_obj
            .get(doc_meta::FILE_MISSING)
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let src = source.unwrap_or_default();
        if superseded.is_none() && status == "pending" {
            pending.push(src.clone());
        }
        lines.push(format!(
            "{:<32} {:<12} {:<10} {:<12} {:<28} {:<28} {}",
            src,
            version_label,
            if superseded.is_some() {
                "superseded"
            } else {
                "current"
            },
            status,
            created,
            updated,
            if missing { "[missing]" } else { "" }
        ));
    }
    if lines.len() == 1 {
        lines.push("(no documents registered)".to_string());
    }
    if !pending.is_empty() {
        lines.push(format!(
            "Hint: {} document(s) are pending analysis. Run `/kb extract` (a write job; start \
             with `--kb-auto-confirm rw`). `/kb add` / `/kb sync` only extract paragraphs - they \
             never run the LLM, so the status stays pending until the extract job covers every \
             paragraph unit.",
            pending.len()
        ));
    }
    Ok(lines.join("\n"))
}

/// `/kb delete <path> [--all-versions]`: delete data file + DB rows (cascade),
/// clean up cross-document relations, and promote the previous version.
pub(crate) fn kb_delete(ctx: &KbContext, path_arg: &str, all_versions: bool) -> Result<String> {
    let root = Path::new(&ctx.kb_dir);
    let data = data_dir(&ctx.kb_dir);
    let arg = PathBuf::from(path_arg);
    // `path_arg` is the `source` key (the file's path inside `<kb>/data/`); an
    // absolute path inside data/ is accepted as a convenience. No other form
    // (bare name vs. `data/...`) is treated as equivalent.
    let source = if arg.is_absolute() {
        if !arg.starts_with(&data) {
            bail!(
                "[KB_FILE_ERROR] '{}' is outside the KB data directory. Use the `source` shown by /kb list.",
                path_arg
            );
        }
        relative_source(root, &arg)?
    } else {
        let s = path_arg.trim_start_matches("./").replace('\\', "/");
        if s.split('/').any(|c| c == "..") {
            bail!("[KB_FILE_ERROR] Invalid source '{}'.", path_arg);
        }
        s
    };

    let mut conn = lock_conn(ctx)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;

    let mut ids: Vec<String> = Vec::new();
    {
        let mut stmt = tx
            .prepare("SELECT id FROM documents WHERE source = ?1")
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        let rows = stmt
            .query_map([&source], |r| r.get::<_, String>(0))
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        for row in rows.flatten() {
            ids.push(row);
        }
    }
    if ids.is_empty() {
        bail!(
            "[KB_FILE_ERROR] No registered document for '{}'. Use /kb list to see sources.",
            source
        );
    }

    let current_id: Option<String> = tx
        .query_row(
            "SELECT id FROM documents WHERE source = ?1 AND superseded_by IS NULL",
            [&source],
            |r| r.get(0),
        )
        .ok();

    // Collect every knowledge row of the deleted document(s) so cross-document
    // relations whose endpoint disappears can be removed (spec: endpoint scan).
    let mut endpoint_ids: Vec<String> = Vec::new();
    if let Ok(mut stmt) = tx.prepare(
        "SELECT id FROM entities WHERE document_id IN (SELECT id FROM documents WHERE source = ?1) \
         UNION SELECT id FROM claims WHERE document_id IN (SELECT id FROM documents WHERE source = ?1) \
         UNION SELECT id FROM conditions WHERE document_id IN (SELECT id FROM documents WHERE source = ?1) \
         UNION SELECT id FROM events WHERE document_id IN (SELECT id FROM documents WHERE source = ?1) \
         UNION SELECT id FROM document_units WHERE document_id IN (SELECT id FROM documents WHERE source = ?1)",
    ) {
        let rows = stmt
            .query_map([&source], |r| r.get::<_, String>(0))
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        for row in rows.flatten() {
            endpoint_ids.push(row);
        }
    }

    let deleted = if all_versions {
        tx.execute("DELETE FROM documents WHERE source = ?1", [&source])
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] Delete failed: {}", e))?
    } else {
        let Some(cur) = current_id.as_deref() else {
            bail!(
                "[KB_FILE_ERROR] No current version for '{}'. Use --all-versions to delete old versions.",
                source
            );
        };
        // Promote the immediate predecessor (the row pointing at this one).
        tx.execute(
            "UPDATE documents SET superseded_by = NULL WHERE superseded_by = ?1",
            [cur],
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Promote failed: {}", e))?;
        tx.execute("DELETE FROM documents WHERE id = ?1", [cur])
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] Delete failed: {}", e))?
    };

    // Cross-document relations referencing a deleted endpoint are removed.
    if !endpoint_ids.is_empty() {
        let placeholders = vec!["?"; endpoint_ids.len()].join(",");
        tx.execute(
            &format!(
                "DELETE FROM relations WHERE document_id IS NULL \
                 AND (source_id IN ({}) OR target_id IN ({}))",
                placeholders, placeholders
            ),
            params_from_iter(
                endpoint_ids
                    .iter()
                    .chain(endpoint_ids.iter())
                    .map(|s| s.as_str()),
            ),
        )
        .map_err(|e| {
            anyhow!(
                "[KB_EXEC_ERROR] Cross-document relation cleanup failed: {}",
                e
            )
        })?;
    }

    tx.commit()
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Commit failed: {}", e))?;

    // Delete the data file (ignore missing file).
    let file = data.join(&source);
    if file.exists() {
        fs::remove_file(&file).map_err(|e| {
            anyhow!(
                "[KB_FILE_ERROR] Failed to delete '{}': {}",
                file.display(),
                e
            )
        })?;
    }

    Ok(format!(
        "Deleted {} version(s) of '{}' ({}) and its data file.",
        deleted,
        source,
        if all_versions {
            "all versions"
        } else {
            "current"
        }
    ))
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(dir)
        .map_err(|e| anyhow!("[KB_FILE_ERROR] Failed to read '{}': {}", dir.display(), e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            collect_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// `/kb sync`: rescan data/, register new files, version-update changed ones,
/// mark missing files, and report polymorphic orphan references.
pub(crate) fn kb_sync(ctx: &KbContext) -> Result<String> {
    let data = data_dir(&ctx.kb_dir);
    if !data.exists() {
        fs::create_dir_all(&data)
            .map_err(|e| anyhow!("[KB_FILE_ERROR] Failed to create data dir: {}", e))?;
    }
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut unchanged = 0usize;
    let mut repaired = 0usize;
    let mut files: Vec<PathBuf> = Vec::new();
    collect_files(&data, &mut files)?;
    for f in files {
        let rel = relative_source(Path::new(&ctx.kb_dir), &f)?;
        let conn = lock_conn(ctx)?;
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT id, metadata FROM documents \
                 WHERE source = ?1 AND superseded_by IS NULL",
                [&rel],
                |r| Ok((r.get(0)?, r.get::<_, String>(1)?)),
            )
            .ok();
        drop(conn);

        let meta = existing.as_ref().and_then(|(_, m)| parse_json_obj(m).ok());
        // Set by `run_machine_extract`; absent means an earlier registration was
        // interrupted before its units were written.
        let machine_extracted = meta
            .as_ref()
            .map(|m| {
                m.get(doc_meta::MACHINE_EXTRACT_OK)
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let size = fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
        let mtime = fs::metadata(&f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let changed = meta.as_ref().map(|m| {
            m.get(doc_meta::SIZE).and_then(|v| v.as_u64()).unwrap_or(0) != size
                || m.get(doc_meta::MTIME).and_then(|v| v.as_u64()).unwrap_or(0) != mtime
        });
        match (&existing, changed) {
            (None, _) => {
                if register_file(ctx, &f, &rel)?.contains("registered") {
                    added += 1;
                }
            }
            (Some(_), Some(true)) => {
                let msg = register_file(ctx, &f, &rel)?;
                if msg.contains("registered") {
                    added += 1;
                } else if msg.contains("updated") {
                    updated += 1;
                } else if msg.contains("repaired") {
                    repaired += 1;
                } else {
                    // Hash unchanged (only the mtime moved): no new version.
                    unchanged += 1;
                    update_doc_metadata(ctx, &rel, size, mtime)?;
                }
            }
            (Some((doc_id, _)), _) => {
                // Unchanged content: still repair a unit-less document left by
                // an interrupted registration.
                unchanged += 1;
                update_doc_metadata(ctx, &rel, size, mtime)?;
                if !machine_extracted && maybe_repair_units(ctx, doc_id, &f)? {
                    repaired += 1;
                }
            }
        }
    }

    // Missing detection: mark / unmark every registered source.
    let conn = lock_conn(ctx)?;
    let sources: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT DISTINCT source FROM documents")
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.flatten().collect()
    };
    drop(conn);
    for src in sources {
        let file = data.join(&src);
        mark_missing(ctx, &src, !file.exists())?;
    }

    let report = orphan_report(ctx)?;
    Ok(format!(
        "KB sync done: added {}, updated {}, unchanged {}, repaired {}.{}",
        added, updated, unchanged, repaired, report
    ))
}

/// Set / clear the `file_missing` flag in documents.metadata for a source.
fn mark_missing(ctx: &KbContext, source: &str, missing: bool) -> Result<()> {
    let mut conn = lock_conn(ctx)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    let rows: Vec<(String, String)> = {
        let mut stmt = tx
            .prepare("SELECT id, metadata FROM documents WHERE source = ?1")
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        let iter = stmt.query_map([source], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        iter.flatten().collect()
    };
    let ts = now_iso();
    for (id, metadata) in rows {
        let mut meta = parse_json_obj(&metadata)?;
        if missing {
            meta.insert(doc_meta::FILE_MISSING.to_string(), Value::Bool(true));
            meta.insert(doc_meta::MISSING_AT.to_string(), Value::String(ts.clone()));
        } else {
            meta.remove(doc_meta::FILE_MISSING);
            meta.remove(doc_meta::MISSING_AT);
        }
        let new_meta = serde_json::to_string(&meta)?;
        tx.execute(
            "UPDATE documents SET metadata = ?1 WHERE id = ?2",
            params![new_meta, id],
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Failed to update metadata: {}", e))?;
    }
    tx.commit()
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Commit failed: {}", e))?;
    Ok(())
}

/// Refresh size / mtime in documents.metadata of the current version for a source.
fn update_doc_metadata(ctx: &KbContext, rel: &str, size: u64, mtime: u64) -> Result<()> {
    let mut conn = lock_conn(ctx)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    update_current_meta(&tx, rel, size, mtime)?;
    tx.commit()
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Commit failed: {}", e))?;
    Ok(())
}

/// Initial `documents.metadata` for a new version (keys from `doc_meta`).
fn initial_doc_meta(size: u64, mtime: u64) -> String {
    let mut meta = Map::new();
    meta.insert(doc_meta::SIZE.to_string(), json!(size));
    meta.insert(doc_meta::MTIME.to_string(), json!(mtime));
    Value::Object(meta).to_string()
}

/// Merge size / mtime into the metadata of the current version of `rel`.
fn update_current_meta(tx: &Transaction, rel: &str, size: u64, mtime: u64) -> Result<()> {
    if let Ok((id, metadata)) = tx.query_row(
        "SELECT id, metadata FROM documents WHERE source = ?1 AND superseded_by IS NULL",
        [rel],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ) {
        let mut meta = parse_json_obj(&metadata)?;
        meta.insert(doc_meta::SIZE.to_string(), json!(size));
        meta.insert(doc_meta::MTIME.to_string(), json!(mtime));
        let new_meta = serde_json::to_string(&meta)?;
        tx.execute(
            "UPDATE documents SET metadata = ?1 WHERE id = ?2",
            params![new_meta, id],
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] Failed to update metadata: {}", e))?;
    }
    Ok(())
}

/// `/kb backup [path]`: `VACUUM INTO` snapshot (never VACUUM the live DB).
pub(crate) fn kb_backup(ctx: &KbContext, path_arg: Option<&str>) -> Result<String> {
    let dest = match path_arg {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => {
            let backup_dir = Path::new(&ctx.kb_dir).join("db").join("backup");
            fs::create_dir_all(&backup_dir)
                .map_err(|e| anyhow!("[KB_FILE_ERROR] Failed to create backup dir: {}", e))?;
            backup_dir.join(format!(
                "library-{}.sqlite",
                jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S")
            ))
        }
    };
    if dest.exists() {
        bail!(
            "[KB_FILE_ERROR] Backup destination already exists: '{}'.",
            dest.display()
        );
    }
    let conn = lock_conn(ctx)?;
    conn.execute_batch(&format!(
        "VACUUM INTO '{}'",
        escape_sql_string(&dest.to_string_lossy())
    ))
    .map_err(|e| anyhow!("[KB_FILE_ERROR] Backup failed (VACUUM INTO): {}", e))?;
    Ok(format!("Backup written to {}", dest.display()))
}

/// `/kb restore <snapshot>`: replace the live `library.sqlite` with a backup
/// snapshot and reopen the connection (pragmas + migrate + a fresh run), so
/// the app continues on the restored data.
pub(crate) fn kb_restore(ctx: &KbContext, path_arg: &str) -> Result<String> {
    let snapshot = PathBuf::from(path_arg);
    if !snapshot.is_file() {
        bail!(
            "[KB_FILE_ERROR] Snapshot not found: '{}'.",
            snapshot.display()
        );
    }

    let db_dir = Path::new(&ctx.kb_dir).join("db");
    let db_path = db_dir.join("library.sqlite");
    fs::create_dir_all(&db_dir)
        .map_err(|e| anyhow!("[KB_FILE_ERROR] Failed to create db dir: {}", e))?;

    // Close the live connection (swap in a throwaway in-memory connection).
    {
        let mut guard = ctx
            .conn
            .lock()
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        *guard = Connection::open_in_memory().map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
    }

    // Remove stale WAL/SHM sidecars, then copy the snapshot over the live DB.
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", db_path.to_string_lossy(), suffix));
        if sidecar.exists() {
            fs::remove_file(&sidecar).ok();
        }
    }
    fs::copy(&snapshot, &db_path)
        .map_err(|e| anyhow!("[KB_FILE_ERROR] Restore failed to copy snapshot: {}", e))?;

    // Reopen the restored DB and bring it to a consistent state.
    {
        let mut guard = ctx
            .conn
            .lock()
            .map_err(|e| anyhow!("[KB_INTERNAL_ERROR] {}", e))?;
        let conn = Connection::open(&db_path)
            .map_err(|e| anyhow!("[KB_CONFIG_ERROR] Failed to reopen restored DB: {}", e))?;
        kb_schema::apply_pragmas(&conn)?;
        kb_schema::migrate(&conn)?;
        mark_stale_runs(&conn)?;
        conn.execute(
            "INSERT OR IGNORE INTO analysis_runs (id, label, status, config) VALUES (?1, ?2, 'running', ?3)",
            params![
                ctx.run_id.to_string(),
                format!("restore {} {}", env!("CARGO_PKG_VERSION"), now_iso()),
                "{}"
            ],
        )
        .map_err(|e| anyhow!("[KB_CONFIG_ERROR] Failed to record restore run: {}", e))?;
        *guard = conn;
    }

    Ok(format!(
        "Restored {} from {}.",
        db_path.to_string_lossy(),
        snapshot.to_string_lossy()
    ))
}

/// Register a file: hash check -> insert / version-update -> machine
/// extraction. Returns a summary containing "registered" / "updated" /
/// "skipped".
fn register_file(ctx: &KbContext, file: &Path, rel: &str) -> Result<String> {
    let bytes = fs::read(file)
        .map_err(|e| anyhow!("[KB_FILE_ERROR] Failed to read '{}': {}", file.display(), e))?;
    let hash = sha256_bytes(&bytes);
    let title = file
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("untitled")
        .to_string();
    let document_type = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("txt")
        .to_lowercase();
    let size = bytes.len() as u64;
    let mtime = fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Tx 1: document row upsert (insert new or bump version + supersede).
    let (doc_id, version, kind) = {
        let mut conn = lock_conn(ctx)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
        let existing: Option<(String, String, String)> = tx
            .query_row(
                "SELECT id, version, file_hash FROM documents \
                 WHERE source = ?1 AND superseded_by IS NULL",
                [rel],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();

        let result = match existing {
            Some((old_id, _, fh)) if fh == hash => {
                update_current_meta(&tx, rel, size, mtime)?;
                let v: String = tx
                    .query_row(
                        "SELECT version FROM documents WHERE id = ?1",
                        [&old_id],
                        |r| r.get(0),
                    )
                    .unwrap_or_else(|_| "1".to_string());
                (old_id, v, "skipped".to_string())
            }
            Some((old_id, old_version, _)) => {
                let next: i64 = old_version.parse::<i64>().unwrap_or(0) + 1;
                let new_id = Uuid::new_v4().to_string();
                let new_version = next.to_string();
                tx.execute(
                    "INSERT INTO documents (id, title, source, document_type, version, analysis_status, file_hash, metadata, annotations) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, '{}')",
                    params![
                        new_id,
                        title,
                        rel,
                        document_type,
                        new_version,
                        hash,
                        initial_doc_meta(size, mtime)
                    ],
                )
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] Insert document failed: {}", e))?;
                tx.execute(
                    "UPDATE documents SET superseded_by = ?1 WHERE id = ?2",
                    params![new_id, old_id],
                )
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] Supersede failed: {}", e))?;
                (new_id, new_version, "updated".to_string())
            }
            None => {
                let new_id = Uuid::new_v4().to_string();
                let new_version = "1".to_string();
                tx.execute(
                    "INSERT INTO documents (id, title, source, document_type, version, analysis_status, file_hash, metadata, annotations) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, '{}')",
                    params![
                        new_id,
                        title,
                        rel,
                        document_type,
                        new_version,
                        hash,
                        initial_doc_meta(size, mtime)
                    ],
                )
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] Insert document failed: {}", e))?;
                (new_id, new_version, "registered".to_string())
            }
        };
        tx.commit()
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] Commit failed: {}", e))?;
        result
    };

    // Tx 2: machine extraction (rollback units on failure; document kept).
    let mut conn = lock_conn(ctx)?;

    // Content hash matches the current version. Units may still be missing if
    // an earlier registration was interrupted (document row committed, units
    // not); repair that instead of leaving an empty, permanently-pending document.
    if kind == "skipped" {
        let metadata: String = conn
            .query_row(
                "SELECT metadata FROM documents WHERE id = ?1",
                [&doc_id],
                |r| r.get(0),
            )
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
        let marked = metadata_flag(&metadata, doc_meta::MACHINE_EXTRACT_OK);
        let units: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM document_units \
                 WHERE document_id = ?1 AND obsolete = 0",
                [&doc_id],
                |r| r.get(0),
            )
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;

        if !marked && units == 0 {
            let status = run_machine_extract(&mut conn, &doc_id, file, &document_type)?;
            return Ok(format!(
                "repaired: {} (id {}, v{}, status {}; machine extraction completed after an \
                 interrupted registration)",
                rel, doc_id, version, status
            ));
        }
        if !marked {
            // Registration predates the marker: units exist, so just record it.
            stamp_machine_extract_ok(&conn, &doc_id)?;
        }
        return Ok(format!(
            "skipped: {} (v{}, unchanged content)",
            rel, version
        ));
    }

    let status = run_machine_extract(&mut conn, &doc_id, file, &document_type)?;
    Ok(format!(
        "{}: {} (id {}, v{}, status {})",
        kind, rel, doc_id, version, status
    ))
}

/// Whether `metadata` holds a boolean `key == true`.
fn metadata_flag(metadata: &str, key: &str) -> bool {
    parse_json_obj(metadata)
        .ok()
        .and_then(|m| m.get(key).and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Record (metadata only) that machine extraction completed for `doc_id`.
fn stamp_machine_extract_ok(conn: &Connection, doc_id: &str) -> Result<()> {
    let metadata: String = conn
        .query_row(
            "SELECT metadata FROM documents WHERE id = ?1",
            [doc_id],
            |r| r.get(0),
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    let mut meta = parse_json_obj(&metadata)?;
    meta.insert(doc_meta::MACHINE_EXTRACT_OK.to_string(), Value::Bool(true));
    conn.execute(
        "UPDATE documents SET metadata = ?1 WHERE id = ?2",
        params![serde_json::to_string(&meta)?, doc_id],
    )
    .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    Ok(())
}

/// Run machine extraction (units) in its own transaction and record the outcome
/// in `documents.metadata`. Success resets the document to `pending` (clearing
/// `analyzed_at`) and sets `machine_extract_ok`; failure sets `failed` +
/// `extraction_error`. An interruption after the document-row commit leaves a
/// unit-less document that the sync path repairs.
fn run_machine_extract(
    conn: &mut Connection,
    doc_id: &str,
    file: &Path,
    document_type: &str,
) -> Result<String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    match machine_extract(&tx, doc_id, file, document_type) {
        Ok(()) => {
            let metadata: String = tx
                .query_row(
                    "SELECT metadata FROM documents WHERE id = ?1",
                    [doc_id],
                    |r| r.get(0),
                )
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
            let mut meta = parse_json_obj(&metadata)?;
            meta.insert(doc_meta::MACHINE_EXTRACT_OK.to_string(), Value::Bool(true));
            meta.remove(doc_meta::EXTRACTION_ERROR);
            tx.execute(
                "UPDATE documents SET metadata = ?1, analysis_status = 'pending', \
                 analyzed_at = NULL WHERE id = ?2",
                params![serde_json::to_string(&meta)?, doc_id],
            )
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
            tx.commit()
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] Commit failed: {}", e))?;
            Ok("pending".to_string())
        }
        Err(e) => {
            let msg = e.to_string();
            drop(tx); // rollback partial units
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
            tx.execute(
                "UPDATE documents SET analysis_status = 'failed' WHERE id = ?1",
                [doc_id],
            )
            .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
            if let Ok((_, metadata)) = tx.query_row(
                "SELECT id, metadata FROM documents WHERE id = ?1",
                [doc_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            ) {
                let mut meta = parse_json_obj(&metadata)?;
                meta.insert(doc_meta::EXTRACTION_ERROR.to_string(), Value::String(msg));
                meta.remove(doc_meta::MACHINE_EXTRACT_OK);
                tx.execute(
                    "UPDATE documents SET metadata = ?1 WHERE id = ?2",
                    params![serde_json::to_string(&meta)?, doc_id],
                )
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
            }
            tx.commit()
                .map_err(|e| anyhow!("[KB_EXEC_ERROR] Commit failed: {}", e))?;
            Ok("failed".to_string())
        }
    }
}

/// Repair a document whose registration was interrupted before its units were
/// written (used by `/kb sync` for unchanged content). Returns `true` when
/// extraction was re-run successfully.
fn maybe_repair_units(ctx: &KbContext, doc_id: &str, file: &Path) -> Result<bool> {
    let mut conn = lock_conn(ctx)?;
    let metadata: String = conn
        .query_row(
            "SELECT metadata FROM documents WHERE id = ?1",
            [doc_id],
            |r| r.get(0),
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    if metadata_flag(&metadata, doc_meta::MACHINE_EXTRACT_OK) {
        return Ok(false);
    }
    let units: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM document_units \
             WHERE document_id = ?1 AND obsolete = 0",
            [doc_id],
            |r| r.get(0),
        )
        .map_err(|e| anyhow!("[KB_EXEC_ERROR] {}", e))?;
    if units > 0 {
        stamp_machine_extract_ok(&conn, doc_id)?;
        return Ok(false);
    }
    let document_type = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("txt")
        .to_lowercase();
    let status = run_machine_extract(&mut conn, doc_id, file, &document_type)?;
    Ok(status == "pending")
}

// ---------------------------------------------------------------------------
// PDF "review" text: machine metadata vs. document body
// ---------------------------------------------------------------------------

/// Page-chrome line prefixes `file_pdf` emits inside a page sheet. They are
/// machine metadata, never body text.
const PDF_META_PREFIXES: &[&str] = &[
    "[header]",
    "[page-number]",
    "[footer]",
    "[artifact]",
    "[image]",
    "[link]",
    "[annotation]",
];

/// True when `line` is a page-chrome metadata line.
fn is_pdf_metadata_line(line: &str) -> bool {
    PDF_META_PREFIXES.iter().any(|p| line.starts_with(p))
}

/// Byte offset just after the first `--- page N ---` marker line of a
/// `file_pdf` review text; `None` for anything else.
fn page_body_start(text: &str) -> Option<usize> {
    if !text.starts_with("[pdf-review]") {
        return None;
    }
    let marker = text.find("--- page ")?;
    Some(
        text[marker..]
            .find('\n')
            .map_or(text.len(), |i| marker + i + 1),
    )
}

/// The document body of a `file_pdf` review text: drops the preamble, the
/// `--- page N ---` marker, and every machine-metadata line (`[header]`,
/// `[footer]`, `[image]`, ...). Plain text is returned unchanged.
pub(crate) fn pdf_review_body(text: &str) -> String {
    let Some(start) = page_body_start(text) else {
        return text.to_string();
    };
    let body: String = text[start..]
        .split_inclusive('\n')
        .filter(|line| !is_pdf_metadata_line(line.trim()))
        .collect();
    body.trim_start_matches('\n').to_string()
}

/// Parse an offset that may arrive as a JSON number or a numeric string.
fn lenient_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// True when the character range `[start, end)` slices `text` to `excerpt`.
fn slice_matches_chars(text: &str, start: i64, end: i64, excerpt: &str) -> bool {
    if start < 0 || end <= start {
        return false;
    }
    let len = text.chars().count() as i64;
    if end > len {
        return false;
    }
    let slice: String = text
        .chars()
        .skip(start as usize)
        .take((end - start) as usize)
        .collect();
    slice == excerpt
}

/// First occurrence of `excerpt` in `text`, as character offsets.
fn find_body_offsets(text: &str, excerpt: &str) -> Option<(i64, i64)> {
    let byte = text.find(excerpt)?;
    let start = text[..byte].chars().count() as i64;
    Some((start, start + excerpt.chars().count() as i64))
}

/// Canonicalize to alphanumerics only, with a map to the original char index.
/// This makes matching insensitive to whitespace, punctuation, and markup.
fn canonical_map(text: &str) -> (Vec<char>, Vec<usize>) {
    let mut canon = Vec::new();
    let mut map = Vec::new();
    for (i, c) in text.chars().enumerate() {
        if c.is_alphanumeric() {
            canon.push(c);
            map.push(i);
        }
    }
    (canon, map)
}

/// Find `excerpt` in `text` ignoring whitespace/punctuation/markup; return the
/// original offsets and the actual slice (so `matched_text` stays verbatim).
fn find_body_offsets_tolerant(text: &str, excerpt: &str) -> Option<(i64, i64, String)> {
    let (haystack, map) = canonical_map(text);
    let (needle, _) = canonical_map(excerpt);
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let pos = haystack
        .windows(needle.len())
        .position(|w| w == needle.as_slice())?;
    let start = map[pos];
    let end = map[pos + needle.len() - 1] + 1;
    let slice: String = text.chars().skip(start).take(end - start).collect();
    Some((start as i64, end as i64, slice))
}

/// On an evidence miss, find another unit in the same document that contains
/// `excerpt`, so the error can name the unit the model probably meant. Scans at
/// most 500 units (failure path only).
fn find_unit_with_excerpt(
    tx: &Transaction,
    document_id: &str,
    exclude_unit: &str,
    excerpt: &str,
) -> Result<Option<(String, i64)>> {
    let mut stmt = tx.prepare(
        "SELECT id, position, text FROM document_units \
         WHERE document_id = ?1 AND obsolete = 0 AND id <> ?2 \
         ORDER BY position ASC LIMIT 500",
    )?;
    let rows = stmt.query_map(params![document_id, exclude_unit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, position, text) = row?;
        if find_body_offsets(&text, excerpt).is_some()
            || find_body_offsets_tolerant(&text, excerpt).is_some()
        {
            return Ok(Some((id, position)));
        }
    }
    Ok(None)
}

/// Split text into trimmed, non-empty paragraphs (blank-line separated).
fn split_paragraphs(text: &str) -> Vec<String> {
    let norm = text.replace("\r\n", "\n");
    norm.split("\n\n")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Machine extraction of document_units (natural-key UPSERT, analysis_run_id
/// stays NULL = machine extraction). PDF and text both produce paragraph units;
/// a PDF paragraph records its page number in metadata.
fn machine_extract(tx: &Transaction, doc_id: &str, file: &Path, document_type: &str) -> Result<()> {
    let created = now_iso();
    let unit_meta = |page: Option<usize>| -> String {
        let mut src = serde_json::Map::new();
        src.insert("document_id".to_string(), Value::String(doc_id.to_string()));
        if let Some(p) = page {
            src.insert("page".to_string(), json!(p));
        }
        json!({
            "source": src,
            "extraction": {
                "method": "machine",
                "parser": if page.is_some() { "pdf-text" } else { "text-paragraph" },
                "version": KB_PARSER_VERSION,
                "created_at": created
            }
        })
        .to_string()
    };
    match document_type {
        "pdf" => {
            let path_str = file.to_string_lossy().to_string();
            let total = crate::file_pdf::pdf_page_count(&path_str)
                .map_err(|e| anyhow!("[KB_FILE_ERROR] {}", e))?;
            // One content unit per paragraph. Positions are document-wide so a
            // chunk range is unique; the page number lives in unit metadata.
            let mut para_pos: i64 = 0;
            for p in 1..=total {
                let result = crate::file_pdf::extract_text_from_pdf(&path_str, Some((p, p)))
                    .map_err(|e| anyhow!("[KB_FILE_ERROR] {}", e))?;
                // Unit text is the page body: the review preamble and page
                // chrome are machine metadata, not document text.
                let body = pdf_review_body(&result.text);
                for para in split_paragraphs(&body) {
                    upsert_unit(
                        tx,
                        doc_id,
                        "paragraph",
                        para_pos,
                        None,
                        &para,
                        &unit_meta(Some(p)),
                    )?;
                    para_pos += 1;
                }
            }
        }
        _ => {
            let raw = fs::read_to_string(file).map_err(|e| {
                anyhow!("[KB_FILE_ERROR] Failed to read '{}': {}", file.display(), e)
            })?;
            for (i, para) in split_paragraphs(&raw).into_iter().enumerate() {
                upsert_unit(
                    tx,
                    doc_id,
                    "paragraph",
                    i as i64,
                    None,
                    &para,
                    &unit_meta(None),
                )?;
            }
        }
    }
    Ok(())
}

/// Natural-key UPSERT of a machine-extracted unit; returns its id.
fn upsert_unit(
    tx: &Transaction,
    doc_id: &str,
    unit_type: &str,
    position: i64,
    parent_id: Option<&str>,
    text: &str,
    metadata: &str,
) -> Result<String> {
    let existing: Option<String> = tx
        .query_row(
            "SELECT id FROM document_units WHERE document_id=?1 AND unit_type=?2 AND position=?3 \
             AND ((?4 IS NULL AND parent_id IS NULL) OR parent_id=?4)",
            params![doc_id, unit_type, position, parent_id],
            |r| r.get(0),
        )
        .ok();
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO document_units (id, document_id, parent_id, unit_type, text, position, metadata, annotations, analysis_run_id, obsolete) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '{}', NULL, 0)",
        params![id, doc_id, parent_id, unit_type, text, position, metadata],
    )
    .map_err(|e| anyhow!("[KB_EXEC_ERROR] Unit insert failed: {}", e))?;
    Ok(id)
}

/// Polymorphic orphan reference report (repair is left to a later analysis run).
fn orphan_report(ctx: &KbContext) -> Result<String> {
    let conn = lock_conn(ctx)?;
    let checks: &[(&str, &str)] = &[
        (
            "relations.source_id orphan",
            "SELECT COUNT(*) FROM relations r WHERE NOT EXISTS (SELECT 1 FROM entities e WHERE e.id=r.source_id) AND NOT EXISTS (SELECT 1 FROM claims c WHERE c.id=r.source_id) AND NOT EXISTS (SELECT 1 FROM events ev WHERE ev.id=r.source_id) AND NOT EXISTS (SELECT 1 FROM document_units u WHERE u.id=r.source_id)",
        ),
        (
            "relations.target_id orphan",
            "SELECT COUNT(*) FROM relations r WHERE NOT EXISTS (SELECT 1 FROM entities e WHERE e.id=r.target_id) AND NOT EXISTS (SELECT 1 FROM claims c WHERE c.id=r.target_id) AND NOT EXISTS (SELECT 1 FROM events ev WHERE ev.id=r.target_id) AND NOT EXISTS (SELECT 1 FROM document_units u WHERE u.id=r.target_id)",
        ),
        (
            "conditions.target_id orphan",
            "SELECT COUNT(*) FROM conditions cd WHERE NOT EXISTS (SELECT 1 FROM claims c WHERE c.id=cd.target_id) AND NOT EXISTS (SELECT 1 FROM events ev WHERE ev.id=cd.target_id)",
        ),
        (
            "evidence.target_id orphan",
            "SELECT COUNT(*) FROM evidence ev WHERE NOT EXISTS (SELECT 1 FROM entities e WHERE e.id=ev.target_id) AND NOT EXISTS (SELECT 1 FROM claims c WHERE c.id=ev.target_id) AND NOT EXISTS (SELECT 1 FROM relations r WHERE r.id=ev.target_id) AND NOT EXISTS (SELECT 1 FROM events evt WHERE evt.id=ev.target_id) AND NOT EXISTS (SELECT 1 FROM conditions cd WHERE cd.id=ev.target_id)",
        ),
        (
            "evidence.source_unit_id orphan",
            "SELECT COUNT(*) FROM evidence ev WHERE ev.source_unit_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM document_units u WHERE u.id=ev.source_unit_id)",
        ),
        (
            "claims.subject_id orphan",
            "SELECT COUNT(*) FROM claims c WHERE c.subject_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM entities e WHERE e.id=c.subject_id)",
        ),
        (
            "claims.object_id orphan",
            "SELECT COUNT(*) FROM claims c WHERE c.object_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM entities e WHERE e.id=c.object_id)",
        ),
        (
            "events.subject_id orphan",
            "SELECT COUNT(*) FROM events ev WHERE ev.subject_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM entities e WHERE e.id=ev.subject_id)",
        ),
    ];
    let mut out = String::new();
    for (label, sql) in checks {
        if let Ok(n) = conn.query_row(sql, [], |r| r.get::<_, i64>(0))
            && n > 0
        {
            out.push_str(&format!("\n  orphan {}: {}", label, n));
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "tests/kb_test.rs"]
mod tests;
