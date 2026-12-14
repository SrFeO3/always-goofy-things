//! Tool implementations for the LLM assistant.
//!
//! Implements capabilities such as shell command execution, fuzzy text replacement,
//! and URL fetching.
//!
//! # Safety Warning
//!
//! The following tools perform direct operations on the local system
//! and network, such as file modification, command execution, and internet access.
//! Use only in a secure environment to prevent unintended data loss or security breaches.
//!
//! # Available Tools
//!
//! - `read_file`: Read a text or binary file's content. start/end select a
//!   1-based range (lines for text, pages for PDF).
//! - `write_file`: Create a new file or overwrite an existing one with full content.
//! - `str_replace_editor`: Replace specific text blocks in a file for code modification.
//! - `replace_text`: Replace every regex match across workspace files.
//! - `search_text`: Search for text patterns across files in the workspace.
//! - `json_query`: Query workspace JSON / NDJSON with jq syntax.
//! - `text_inspect`: Inspect text head/tail/sort/uniq lines, counts, or hashes without bash.
//! - `stat_file`: Report path metadata and a text/binary/empty content hint.
//! - `diff_files`: Render a unified diff between two workspace files.
//! - `list_directory`: List the contents of a directory to explore the project structure.
//! - `execute_bash`: Run user-allowed terminal commands (not registered while the built-in allowlist is empty).
//! - `fetch_web`: Fetch and extract text content from a specified URL.

use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine as _;
use clap::ValueEnum;
use regex::Regex;
use reqwest::redirect;
use serde_json::json;

use crate::file::{self, FileType};
use crate::grant::{Class, Level, Mask, decide};
#[cfg(feature = "kb")]
use crate::kb;
use crate::startup::{C_CYAN, RESET};
use crate::tools_calc;
use crate::tools_data;
use crate::tools_fuzzy::{
    build_full_fuzzy_pattern, build_full_skip_blank_pattern, build_space_fuzzy_pattern,
    build_tab_fuzzy_pattern, build_tab_skip_blank_pattern,
};

/// KB context reference passed into the tool dispatcher and loops. When the
/// `kb` feature is compiled out this is a `()` placeholder, so call
/// signatures stay stable without pulling in rusqlite.
#[cfg(feature = "kb")]
pub(crate) type KbCtx<'a> = &'a crate::kb::KbContext;
#[cfg(not(feature = "kb"))]
pub(crate) type KbCtx<'a> = &'a ();
#[cfg(feature = "kb")]
pub(crate) type KbCtxOpt<'a> = Option<KbCtx<'a>>;
#[cfg(not(feature = "kb"))]
pub(crate) type KbCtxOpt<'a> = Option<KbCtx<'a>>;

/// Run-scoped dependencies and policy required to execute one tool call.
///
/// The context is built once per reasoning-loop invocation. It deliberately
/// contains only values consumed by tool dispatch; LLM/provider/settings state
/// remains in `reasoning::LoopCtx`.
pub(crate) struct ToolExecutionContext<'a, F>
where
    F: Fn(&str) -> bool,
{
    db_ctx: Option<&'a tools_data::DbContext>,
    kb_ctx: KbCtxOpt<'a>,
    calc_ledger: Option<&'a tools_calc::CalcLedger>,
    /// Byte cap for `read_file` output; `0` = unlimited.
    max_result_bytes: usize,
    is_enabled: F,
}

impl<'a, F> ToolExecutionContext<'a, F>
where
    F: Fn(&str) -> bool,
{
    pub(crate) fn new(
        db_ctx: Option<&'a tools_data::DbContext>,
        kb_ctx: KbCtxOpt<'a>,
        calc_ledger: Option<&'a tools_calc::CalcLedger>,
        is_enabled: F,
    ) -> Self {
        Self {
            db_ctx,
            kb_ctx,
            calc_ledger,
            max_result_bytes: 0,
            is_enabled,
        }
    }

    /// Cap `read_file` output (`0` = unlimited). Defaults to unlimited so
    /// tests and non-CLI callers keep the previous behaviour.
    pub(crate) fn with_max_result_bytes(mut self, max_result_bytes: usize) -> Self {
        self.max_result_bytes = max_result_bytes;
        self
    }
}

/// Allowed bash command patterns. Empty: bash is retired for now and will be
/// re-enabled later.
pub const ALLOW_COMMAND_LIST: &[&str] = &[];

/// Whether `execute_bash` has any allowed command; false while the list is empty.
pub(crate) fn bash_available() -> bool {
    !ALLOW_COMMAND_LIST.is_empty()
}

pub(crate) const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10MB

/// Rejected shell metacharacters (including `|`, so pipelines are disallowed).
const DENY_SHELL_METACHAR_LIST: &[char] = &[
    ';', '&', '|', '<', '>', '$', '`', '(', ')', '{', '}', '~', '\'', '"', '\\', '\n', '\r',
];

/// Programs that must never run (interactive / session-taking).
const INTERACTIVE_COMMAND_LIST: &[&str] = &[
    "nano", "vim", "vi", "emacs", "less", "more", "top", "htop", "ssh", "tmux", "screen",
];

static ALLOW_COMMAND_LIST_RE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    ALLOW_COMMAND_LIST
        .iter()
        .map(|&pattern| {
            // Require a word boundary so `^diff` does not also match `diffstat`.
            let regex = match pattern.strip_suffix('$') {
                Some(stem) => format!("{stem}\\s*$"),
                None => format!("{pattern}(\\s|$)"),
            };
            Regex::new(&regex).unwrap()
        })
        .collect()
});

static ABSOLUTE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|[\s=])/").unwrap());

static PATH_TRAVERSAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[\s=])\.\.($|[\s/])|/\.\.($|[\s/])").unwrap());

fn has_shell_metachar(command: &str) -> bool {
    command
        .chars()
        .any(|c| DENY_SHELL_METACHAR_LIST.contains(&c))
}

fn is_allowed_command(command: &str) -> bool {
    ALLOW_COMMAND_LIST_RE.iter().any(|re| re.is_match(command))
}

/// A leading `NAME=value` can hijack `PATH` (or another lookup) for the command.
fn has_env_assignment(command: &str) -> bool {
    let head = command.split_whitespace().next().unwrap_or("");
    match head.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

fn is_interactive_command(command: &str) -> bool {
    command
        .split_whitespace()
        .next()
        .is_some_and(|program| INTERACTIVE_COMMAND_LIST.contains(&program))
}

/// Canonicalized workspace root, registered once at startup (CLI / GUI).
static WORKSPACE_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn set_workspace_root(root: PathBuf) {
    let _ = WORKSPACE_ROOT.set(root);
}

pub(crate) fn workspace_root() -> &'static PathBuf {
    WORKSPACE_ROOT
        .get()
        .expect("workspace root not set: set_workspace_root must be called at startup")
}

/// Canonical names of all AI tools. Used by `--only-tools`, tool definition
/// filtering, and startup display so the list stays in one place.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
pub enum ToolName {
    ListDirectory,
    ReadFile,
    WriteFile,
    StrReplaceEditor,
    ReplaceText,
    SearchText,
    JsonQuery,
    TextInspect,
    StatFile,
    DiffFiles,
    ExecuteBash,
    ExecuteDevCommand,
    FetchWeb,
    DataSearch,
    DataSchema,
    Calc,
    KbSearch,
    KbSchema,
    KbRead,
    KbInsert,
    KbUpdate,
    MiniPythonInterpreter,
    RepoStatus,
    RepoDiff,
    RepoLog,
    RepoShow,
    RepoListBranches,
    RepoCreateBranch,
    RepoAdd,
    RepoReset,
    RepoRestore,
    RepoCommit,
}

impl ToolName {
    /// The tool name as it appears in tool definitions and LLM calls.
    pub fn as_str(self) -> &'static str {
        match self {
            ToolName::ListDirectory => "list_directory",
            ToolName::ReadFile => "read_file",
            ToolName::WriteFile => "write_file",
            ToolName::StrReplaceEditor => "str_replace_editor",
            ToolName::ReplaceText => "replace_text",
            ToolName::SearchText => "search_text",
            ToolName::JsonQuery => "json_query",
            ToolName::TextInspect => "text_inspect",
            ToolName::StatFile => "stat_file",
            ToolName::DiffFiles => "diff_files",
            ToolName::ExecuteBash => "execute_bash",
            ToolName::ExecuteDevCommand => "execute_dev_command",
            ToolName::FetchWeb => "fetch_web",
            ToolName::DataSearch => "data_search",
            ToolName::DataSchema => "data_schema",
            ToolName::Calc => "calc",
            ToolName::KbSearch => "kb_search",
            ToolName::KbSchema => "kb_schema",
            ToolName::KbRead => "kb_read",
            ToolName::KbInsert => "kb_insert",
            ToolName::KbUpdate => "kb_update",
            ToolName::MiniPythonInterpreter => "mini_python_interpreter",
            ToolName::RepoStatus => "repo_status",
            ToolName::RepoDiff => "repo_diff",
            ToolName::RepoLog => "repo_log",
            ToolName::RepoShow => "repo_show",
            ToolName::RepoListBranches => "repo_list_branches",
            ToolName::RepoCreateBranch => "repo_create_branch",
            ToolName::RepoAdd => "repo_add",
            ToolName::RepoReset => "repo_reset",
            ToolName::RepoRestore => "repo_restore",
            ToolName::RepoCommit => "repo_commit",
        }
    }
}

/// Records how a tool execution was approved (or denied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRunDecisionKind {
    UserConfirm,
    UserCancel,
    AutoConfirm,
    SystemError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRunDecision {
    pub proceed: bool,
    pub kind: ToolRunDecisionKind,
    pub reason: Option<String>,
    /// `Some(write)` when a `mini_python_interpreter` call is approved,
    /// `None` for all other tools. Filled by the dedicated mini gate only.
    pub mini_python_write: Option<bool>,
}

impl ToolRunDecision {
    /// A decision that carries no mini-python mount mode.
    fn new(proceed: bool, kind: ToolRunDecisionKind, reason: Option<String>) -> Self {
        Self {
            proceed,
            kind,
            reason,
            mini_python_write: None,
        }
    }
}

/// Tool definitions sent to the LLM API.
/// Order matters: `compat::infer_tool_name_from_args` picks the first
/// highest-scoring match, so list more generic tools earlier.
/// Tools for which `is_enabled` returns false are omitted entirely, so the
/// LLM never learns about (and normally never calls) disabled tools.
pub fn get_tool_definitions(
    db_type: Option<&str>,
    kb_enabled: bool,
    policy: &crate::runtime::Policy,
    is_enabled: impl Fn(&str) -> bool,
) -> Vec<serde_json::Value> {
    let mut tools = vec![
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "List files and directories in a directory. Results are sorted by path and capped; when truncated, continue with the returned `next_offset` or narrow the path. Prefer file_name_ends_with / file_name_contains over listing everything when looking for a file by name.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root. Do not start with '/' or '../'." },
                        "recursive": { "type": "boolean", "default": false, "description": "Descend into subdirectories (like ls -R)." },
                        "include_hidden": { "type": "boolean", "default": false, "description": "Include dot-entries such as .git and .env (like ls -a)." },
                        "offset": { "type": "integer", "default": 0, "description": "Number of entries to skip (for pagination). Counts filtered entries." },
                        "limit": { "type": "integer", "default": 200, "description": "Maximum entries to return (1-1000, after filtering)." },
                        "file_name_starts_with": { "type": "string", "description": "Match against the entry name only (not the path), case-sensitively. Empty or omitted means no filtering." },
                        "file_name_ends_with": { "type": "string", "description": "Same matching rule. Example: \".rs\" lists only Rust sources; with \"recursive\": true, \"Cargo.toml\" matches that suffix at every level." },
                        "file_name_contains": { "type": "string", "description": "Same matching rule. Example: \"test\". The three file_name_* conditions combine with AND; call again for OR." },
                        "exclude_dirs": { "type": "array", "items": { "type": "string" }, "maxItems": 20, "description": "Directory names to skip entirely at any depth (exact match, no wildcards; at most 20). Example: [\"target\", \".git\"]. Pruned before walking, not just hidden." },
                        "entry_type": { "type": "string", "enum": ["file", "directory", "both"], "default": "both", "description": "Filter by entry kind. \"file\" avoids spending the limit on directories." }
                    },
                    "required": ["path"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read the contents of a file, including text, images, audio, and PDFs. start/end form a 1-based inclusive range: line numbers for text files, page numbers for PDF files. Omit start/end to read the whole file; large reads are capped, so prefer start/end for large files. Use this tool before editing files or investigating code.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root. Do not start with '/' or '../'." },
                        "start": { "type": "integer", "description": "Optional 1-based range start: line number for text files, page number for PDF files." },
                        "end": { "type": "integer", "description": "Optional 1-based range end (inclusive): line number for text files, page number for PDF files." }
                    },
                    "required": ["path"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Create a new file or completely replace an existing file. The content must represent the entire final file; missing parent directories are created automatically. Do not provide partial edits.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root. Do not start with '/' or '../'." },
                        "content": { "type": "string", "description": "The full content to write to the file." }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "str_replace_editor",
                "description": "Edit an existing file by replacing one exact string with another. Prefer this tool over rewriting entire files with write_file. The old_string must match the file contents exactly, including whitespace and newlines.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root. Do not start with '/' or '../'." },
                        "old_string": { "type": "string", "description": "The exact string block to be replaced. Must match the target file content perfectly, including all whitespaces and newlines." },
                        "new_string": { "type": "string", "description": "The new string block to insert." }
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "replace_text",
                "description": "Replace every match of a regex across workspace files, like `sed -i` but line-local: a pattern never matches across lines. Use it for mechanical edits in many files (renames, constant changes) and for replacing all occurrences in one file; use str_replace_editor for a single block. Respects .gitignore, skips .git, hidden and binary files, and symlinks. Set dry_run=true to count the changes without writing.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Rust regex (max 1024 bytes). With fixed_strings=true it is literal text." },
                        "replacement": { "type": "string", "description": "Replacement text (max 8 KiB, may be empty to delete). `$1` / `${name}` expand capture groups; write `$$` for a literal `$`. With fixed_strings=true the text is literal." },
                        "path": { "type": "string", "description": "File or directory relative to the workspace root. Defaults to the whole workspace." },
                        "include": { "type": "array", "items": { "type": "string" }, "description": "Workspace-relative globs to include (for example src/**/*.rs). Exclude wins on conflict." },
                        "exclude": { "type": "array", "items": { "type": "string" }, "description": "Workspace-relative globs to exclude." },
                        "case_sensitive": { "type": "boolean", "default": true, "description": "Set false for a case-insensitive match." },
                        "fixed_strings": { "type": "boolean", "default": false, "description": "Treat pattern as a literal string instead of a regex." },
                        "include_hidden": { "type": "boolean", "default": false, "description": "Include hidden files and directories. .git is always excluded." },
                        "dry_run": { "type": "boolean", "default": false, "description": "Report the files and counts that would change without writing." }
                    },
                    "required": ["pattern", "replacement"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "search_text",
                "description": "Search workspace files with a Rust (RE2-like) regular expression; no lookaround or backreferences. Respects .gitignore and skips .git, hidden files, and binary files. Use include/exclude for globs, context for surrounding lines, and fixed_strings for literal text. Set invert=true for lines that do not match.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Rust regex (max 1024 bytes). With fixed_strings=true it is literal text." },
                        "path": { "type": "string", "description": "File or directory relative to the workspace root. Defaults to the whole workspace." },
                        "files_with_matches": { "type": "boolean", "default": false, "description": "Return only the paths of files with a match (like grep -l)." },
                        "case_sensitive": { "type": "boolean", "default": true, "description": "Set false for a case-insensitive search." },
                        "fixed_strings": { "type": "boolean", "default": false, "description": "Treat pattern as a literal string instead of a regex." },
                        "invert": { "type": "boolean", "default": false, "description": "Return lines that do NOT match the pattern." },
                        "include": { "type": "array", "items": { "type": "string" }, "description": "Workspace-relative globs to include (for example src/**/*.rs). Exclude wins on conflict." },
                        "exclude": { "type": "array", "items": { "type": "string" }, "description": "Workspace-relative globs to exclude." },
                        "context": { "type": "integer", "default": 0, "description": "Lines of context before and after each match (0-10)." },
                        "limit": { "type": "integer", "default": 200, "description": "Maximum matches (or files) to return (1-1000)." },
                        "offset": { "type": "integer", "default": 0, "description": "Matches (or files) to skip for pagination (0-10000)." },
                        "include_hidden": { "type": "boolean", "default": false, "description": "Include hidden files and directories. .git is always excluded." }
                    },
                    "required": ["pattern"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "json_query",
                "description": "Query JSON/NDJSON with jq syntax. Use path or inline input; returns structured values. Ambient I/O (env/input/debug/now) is blocked. Use mini_python for complex logic.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "jq-compatible filter (max 4096 bytes)." },
                        "path": { "type": "string", "description": "Workspace-relative JSON/NDJSON file. Cannot be combined with input." },
                        "input": { "type": "string", "description": "Inline JSON; multiple values allowed (max 10 MiB). Cannot be combined with path." },
                        "null_input": { "type": "boolean", "default": false, "description": "Run once with null input (like jq -n). Exclusive with path, input, and slurp." },
                        "slurp": { "type": "boolean", "default": false, "description": "Read all input values into one array (like jq -s)." },
                        "limit": { "type": "integer", "default": 200, "description": "Maximum output values to return (1-1000)." },
                        "offset": { "type": "integer", "default": 0, "description": "Output values to skip for pagination (0-10000)." }
                    },
                    "required": ["query"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "text_inspect",
                "description": "Inspect text without bash: head/tail lines, sort/uniq lines, line/word/byte/char counts, or md5/sha256. Use path or inline input. Read-only. For sort/uniq the array order is the result order and each item's `line` is its original input line number.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["head", "tail", "count", "hash", "sort", "uniq"], "description": "head/tail/sort/uniq = lines; count = wc-style counts; hash = digest." },
                        "path": { "type": "string", "description": "Workspace-relative file. Cannot be combined with input." },
                        "input": { "type": "string", "description": "Inline text to inspect (max 10 MiB). Cannot be combined with path." },
                        "limit": { "type": "integer", "default": 20, "description": "head/tail/sort/uniq only: maximum lines to return (1-1000)." },
                        "offset": { "type": "integer", "default": 0, "description": "head/sort/uniq only: lines to skip for pagination (0-10000)." },
                        "algorithm": { "type": "string", "enum": ["sha256", "md5"], "default": "sha256", "description": "hash only: digest algorithm." },
                        "reverse": { "type": "boolean", "default": false, "description": "sort only: descending order." },
                        "unique": { "type": "boolean", "default": false, "description": "sort only: remove duplicate lines after sorting (like sort -u)." }
                    },
                    "required": ["mode"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "stat_file",
                "description": "Read metadata for workspace paths: type, size, mtime, mode, symlink target, and whether the content is text, binary, or empty (with a format hint). Read-only. Use before read_file when the file type is unknown.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64, "description": "Workspace-relative paths (1-64). Do not start with '/' or '../'." }
                    },
                    "required": ["paths"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "diff_files",
                "description": "Compare two workspace files and return a unified diff (like `diff -u`) with addition/deletion counts. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "old_path": { "type": "string", "description": "Original file, relative to the workspace root." },
                        "new_path": { "type": "string", "description": "New file, relative to the workspace root." },
                        "context": { "type": "integer", "minimum": 0, "maximum": 10, "default": 3, "description": "Lines of context around each change (0-10)." }
                    },
                    "required": ["old_path", "new_path"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "execute_bash",
                "description": "Execute a user-allowed shell command in a non-interactive bash environment. Build and test commands belong to execute_dev_command when available. Output is capped; use targeted commands or redirect large output to a file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "The shell command to execute. Only commands matching the configured allowlist are allowed; shell operators including `|` are rejected." }
                    },
                    "required": ["command"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "fetch_web",
                "description": "Fetch the textual content of a web page and return it in an LLM-friendly format. Use this tool to read documentation, API references, articles, and other web resources.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "The URL of the web page to fetch (http/https only)." }
                    },
                    "required": ["url"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "calc",
                "description": "Deterministic, side-effect-free expression evaluator for arithmetic, percentages, rates, byte/unit conversion, epoch (ns/s/ms) to UTC datetime conversion, decoding (base64/hex/url/json), and string normalization. Accepts a LIST of expressions in a single call and returns one result per expression in the same order. Use this for ALL computations and conversions: never compute or convert values by mental arithmetic or timezone guesswork, and never repeat a value from a tool result with modified numbers. When several calculations are needed, pass them all in this one call instead of calling calc repeatedly.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "expressions": {
                            "type": "array",
                            "description": "All expressions to evaluate in this batch, in the order the results should be returned. Pass every needed calculation in this single call (up to 50).",
                            "items": {
                                "type": "string",
                                "description": "One expression to evaluate. Operators: + - * / % with parentheses; numbers are IEEE 754 doubles (integer literals are kept exact). Functions: percent(part, whole), rate(count, seconds), round(value, digits), sum(...), avg(...), bytes_to_human(bytes), bytes_unit(bytes, unit), epoch_ns_to_utc(ns), epoch_s_to_utc(seconds), epoch_ms_to_utc(ms), utc_to_epoch(iso), duration_between(from, to), tz_convert(datetime, zone), base64_encode(s), base64_decode(s), hex_encode(s), hex_decode(s), url_encode(s), url_decode(s), json_get(json, path), normalize(s). Times are expressed as 'YYYY-MM-DD HH:MM:SS UTC' or with a fixed offset like '... +09:00' (tz_convert accepts UTC and fixed offsets only). Examples: \"1425 * 32\", \"(100 + 50) / 3\", \"percent(17121, 17267)\", \"round(percent(17121, 17267), 2)\", \"epoch_ns_to_utc(1472057364542756000)\", \"bytes_to_human(71176704)\", \"base64_decode('aHR0cHM6Ly8=')\". Each result element carries a calc_id; when quoting a computed value in artifacts or reports, cite its calc_id as [C-XXXX]."
                            }
                        }
                    },
                    "required": ["expressions"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_status",
                "description": "Report git branch, upstream, ahead/behind, and changed paths (staged, unstaged, conflicted, untracked). Paths default to the workspace subtree. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "maxItems": 64, "description": "Optional workspace-relative paths to limit the status." }
                    },
                    "required": []
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_diff",
                "description": "Show git differences. Unstaged by default; staged=true compares index vs HEAD; rev=A compares A vs worktree; rev=A..B compares A to B. mode=patch|stat|name. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "maxItems": 64, "description": "Optional workspace-relative paths to limit the diff." },
                        "staged": { "type": "boolean", "default": false, "description": "Compare the index to HEAD instead of the worktree to the index. Cannot be combined with rev." },
                        "rev": { "type": "string", "description": "A single revision A (A vs worktree) or a range A..B. Cannot be combined with staged." },
                        "mode": { "type": "string", "enum": ["patch", "stat", "name"], "default": "patch", "description": "patch = unified diff, stat = line counts, name = changed paths only." }
                    },
                    "required": []
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_log",
                "description": "List git commits newest first as {sha, short, author, date, subject}. rev=A or A..B; path limits to commits touching a path; grep matches the full message; all searches all local branches. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "rev": { "type": "string", "description": "A single revision A or a range A..B. Cannot be combined with all." },
                        "path": { "type": "string", "description": "Limit to commits that change this workspace-relative path." },
                        "grep": { "type": "string", "description": "Case-sensitive substring match over the full commit message (1-128 bytes)." },
                        "all": { "type": "boolean", "default": false, "description": "Search all local branches. Cannot be combined with rev." },
                        "limit": { "type": "integer", "default": 20, "description": "Maximum commits to return (1-100)." }
                    },
                    "required": []
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_show",
                "description": "Show one git commit's metadata and diff. path limits the diff to that workspace-relative path. Merge commits show metadata only. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "rev": { "type": "string", "description": "A single revision (no range)." },
                        "path": { "type": "string", "description": "Limit the diff to this workspace-relative path." },
                        "mode": { "type": "string", "enum": ["full", "stat"], "default": "full", "description": "full = files + patch, stat = files with line counts only." }
                    },
                    "required": ["rev"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_list_branches",
                "description": "List local git branches and mark the current one. Read-only.",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_create_branch",
                "description": "Create a new local branch. switch=true moves HEAD to it only when start_point resolves to the current HEAD (no worktree change). Call repo_list_branches first.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "New branch name without the refs/heads/ prefix." },
                        "start_point": { "type": "string", "default": "HEAD", "description": "Commit to start the branch at (single revision, no range)." },
                        "switch": { "type": "boolean", "default": false, "description": "Move HEAD to the new branch. Requires start_point to resolve to the current HEAD." }
                    },
                    "required": ["name"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_add",
                "description": "Stage workspace-relative files. Directories, submodules, FIFOs, devices, and untracked ignored paths are rejected; list files with list_directory first.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64, "description": "Workspace-relative paths to stage (1-64). A missing tracked path stages its deletion." }
                    },
                    "required": ["paths"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_reset",
                "description": "Move the current branch and reset the index to rev. soft moves the branch only; mixed also resets the index. hard and paths are not supported.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["soft", "mixed"], "default": "mixed", "description": "soft = branch only, mixed = branch and index." },
                        "rev": { "type": "string", "default": "HEAD", "description": "Commit to reset to (single revision)." }
                    },
                    "required": []
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_restore",
                "description": "Unstage paths with staged=true. Restoring the worktree (staged=false) is not supported yet.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64, "description": "Workspace-relative paths or directories to unstage (1-64)." },
                        "staged": { "type": "boolean", "default": false, "description": "Must be true; it unstages the paths from source." },
                        "source": { "type": "string", "default": "HEAD", "description": "Commit to restore the index entries from (single revision)." }
                    },
                    "required": ["paths"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "repo_commit",
                "description": "Commit the index as `[AI] <type>: <message>`. stage_all=true also stages tracked modifications, deletions, type changes and mode changes. Does not run hooks. Identity comes from this repository's local config only.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "type": { "type": "string", "enum": ["feat", "fix", "refactor", "docs", "test", "chore", "perf", "build", "ci", "style"], "description": "Conventional commit type." },
                        "message": { "type": "string", "description": "One line, 1-200 bytes, no control characters." },
                        "stage_all": { "type": "boolean", "default": false, "description": "Also stage tracked modifications, deletions, type and mode changes under the workspace before committing." }
                    },
                    "required": ["type", "message"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "mini_python_interpreter",
                "description": crate::tools_pymini::tool_description(
                    policy.python.allows(Class::Write)
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": crate::tools_pymini::CODE_PARAM_DESCRIPTION
                        }
                    },
                    "required": ["code"]
                }
            }
        }),
    ];

    // Conditionally append data tools when db_type is configured
    if let Some(dt) = db_type {
        if let Ok(def) = tools_data::build_data_search_def(dt) {
            tools.push(def);
        }
        tools.push(tools_data::build_data_schema_def());
    }

    // Conditionally append KB tools when the `kb` feature resolved a
    // library at startup. KB tools are KB-dedicated: they only ever touch the
    // single <kb>/db/library.sqlite file (never a generic SQL target).
    #[cfg(feature = "kb")]
    if kb_enabled {
        tools.push(kb::build_kb_search_def());
        tools.push(kb::build_kb_schema_def());
        tools.push(kb::build_kb_read_def());
        tools.push(kb::build_kb_insert_def());
        tools.push(kb::build_kb_update_def());
    }
    #[cfg(not(feature = "kb"))]
    let _ = kb_enabled;

    // Development commands exist only when a profile was granted at startup.
    if let Some(def) = crate::tools_dev::tool_definition() {
        tools.push(def);
    }

    // Hide disabled tools, and tools whose capability is denied by the mask.
    tools.retain(|def| {
        def.get("function")
            .and_then(|f| f.get("name"))
            .and_then(|n| n.as_str())
            .is_some_and(|name| is_enabled(name) && tool_allowed(policy, name))
    });
    tools
}

pub(crate) async fn execute_tool<F>(
    name: &str,
    args: &serde_json::Value,
    context: &ToolExecutionContext<'_, F>,
    mini_python_write: Option<bool>,
) -> Result<serde_json::Value>
where
    F: Fn(&str) -> bool,
{
    #[cfg(not(feature = "kb"))]
    let _ = context.kb_ctx;
    // Refuse disabled tools even if the LLM calls them anyway (defense in depth).
    if !(context.is_enabled)(name) {
        return Err(anyhow!(
            "[TOOL_DISABLED] Tool '{}' is disabled in this configuration.",
            name
        ));
    }

    // Path security check for tools that take 'path'. Git tools validate
    // their own paths (and map failures to [GIT_PATH_OUTSIDE]).
    if !crate::tools_git::is_git_tool(name)
        && let Some(path) = args.get("path").and_then(|v| v.as_str())
    {
        validate_path(path)?;
    }

    match name {
        "read_file" => execute_read_file_with_limit(args, context.max_result_bytes),
        "write_file" => execute_write_file(args),
        "str_replace_editor" => execute_str_replace(args),
        "replace_text" => crate::tools_search::execute_replace_text(args).await,
        "search_text" => crate::tools_search::execute_search_text(args).await,
        "json_query" => crate::tools_json::execute_json_query(args).await,
        "text_inspect" => crate::tools_inspect::execute_text_inspect(args).await,
        "stat_file" => crate::tools_fileinfo::execute_stat_file(args, context.max_result_bytes),
        "diff_files" => crate::tools_fileinfo::execute_diff_files(args, context.max_result_bytes),
        "list_directory" => execute_list_directory(args, context.max_result_bytes),
        "execute_bash" => execute_bash(args).await,
        "execute_dev_command" => crate::tools_dev::execute(args).await,
        "fetch_web" => execute_fetch_web(args).await,
        "data_search" => {
            let ctx = context.db_ctx.ok_or_else(|| {
                anyhow::anyhow!(
                    "[DB_CONFIG_ERROR] --db-url is required when --db-type is set. Provide the database HTTP endpoint URL."
                )
            })?;
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("[DB_INTERNAL_ERROR] Missing 'query' parameter."))?;
            tools_data::execute_data_search(ctx, query).await
        }
        "data_schema" => {
            let ctx = context.db_ctx.ok_or_else(|| {
                anyhow::anyhow!(
                    "[DB_CONFIG_ERROR] --db-url is required when --db-type is set. Provide the database HTTP endpoint URL."
                )
            })?;
            let table = args.get("table").and_then(|v| v.as_str());
            tools_data::execute_data_schema(ctx, table).await
        }
        #[cfg(feature = "kb")]
        "kb_search" => {
            let ctx = context.kb_ctx.ok_or_else(|| {
                anyhow::anyhow!("[KB_CONFIG_ERROR] The knowledge base is not initialized.")
            })?;
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("[KB_INTERNAL_ERROR] Missing 'query' parameter."))?;
            kb::execute_kb_search(ctx, query)
        }
        #[cfg(feature = "kb")]
        "kb_schema" => {
            let ctx = context.kb_ctx.ok_or_else(|| {
                anyhow::anyhow!("[KB_CONFIG_ERROR] The knowledge base is not initialized.")
            })?;
            let table = args.get("table").and_then(|v| v.as_str());
            kb::execute_kb_schema(ctx, table)
        }
        #[cfg(feature = "kb")]
        "kb_read" => {
            let ctx = context.kb_ctx.ok_or_else(|| {
                anyhow::anyhow!("[KB_CONFIG_ERROR] The knowledge base is not initialized.")
            })?;
            kb::execute_kb_read(ctx, args)
        }
        #[cfg(feature = "kb")]
        "kb_insert" => {
            let ctx = context.kb_ctx.ok_or_else(|| {
                anyhow::anyhow!("[KB_CONFIG_ERROR] The knowledge base is not initialized.")
            })?;
            kb::execute_kb_insert(ctx, args)
        }
        #[cfg(feature = "kb")]
        "kb_update" => {
            let ctx = context.kb_ctx.ok_or_else(|| {
                anyhow::anyhow!("[KB_CONFIG_ERROR] The knowledge base is not initialized.")
            })?;
            kb::execute_kb_update(ctx, args)
        }
        #[cfg(not(feature = "kb"))]
        "kb_search" | "kb_schema" | "kb_read" | "kb_insert" | "kb_update" => Err(anyhow::anyhow!(
            "[KB_CONFIG_ERROR] This binary was built without the 'kb' feature. Rebuild with --features kb to use kb_* tools."
        )),
        "calc" => Ok(tools_calc::execute_calc(args, context.calc_ledger)),
        "repo_status" | "repo_diff" | "repo_log" | "repo_show" | "repo_list_branches"
        | "repo_create_branch" | "repo_add" | "repo_reset" | "repo_restore" | "repo_commit" => {
            crate::tools_git::execute(
                name,
                args,
                &workspace_root_or_cwd(),
                context.max_result_bytes,
            )
        }
        "mini_python_interpreter" => {
            // Mount mode comes from the per-call approval decision, never the
            // request; a missing decision is an internal bug.
            let Some(write) = mini_python_write else {
                return Ok(serde_json::to_value(
                    crate::tools_pymini::MiniPythonResponse::internal_error_response(),
                )?);
            };
            Ok(serde_json::to_value(
                crate::tools_pymini::execute(args, write).await,
            )?)
        }
        _ => Err(anyhow::anyhow!("[INVALID_TOOL] Unknown tool: {}", name)),
    }
}

/// Workspace root for verification paths: the registered root, or the current
/// directory when none was registered (unit tests). Production always
/// registers it at startup.
pub(crate) fn workspace_root_or_cwd() -> PathBuf {
    WORKSPACE_ROOT
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Resolve a workspace-relative path to an absolute path, enforcing the same
/// containment policy as the tools: relative only, no escaping `..`, and the
/// canonicalized result must stay under `root` (symlinks are resolved).
/// Missing files are allowed as long as their parent resolves inside `root`.
pub(crate) fn resolve_workspace_path(root: &Path, path: &str) -> Result<PathBuf> {
    let mut depth: i32 = 0;
    for component in Path::new(path).components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                return Err(anyhow!(
                    "[SECURITY_VIOLATION] Absolute paths are forbidden."
                ));
            }
            std::path::Component::ParentDir => {
                depth -= 1;
            }
            std::path::Component::Normal(_) => {
                depth += 1;
            }
            std::path::Component::CurDir => {}
        }
        if depth < 0 {
            return Err(anyhow!(
                "[SECURITY_VIOLATION] Directory traversal outside workspace is forbidden."
            ));
        }
    }

    let p = Path::new(path);
    // Relative paths are interpreted under `root` (not the process CWD), so the
    // check is self-contained and tests can use any root.
    let abs = root.join(p);
    let resolved = match fs::canonicalize(&abs) {
        Ok(r) => r,
        Err(_) => {
            let Some(parent) = abs.parent() else {
                return Ok(abs);
            };
            match fs::canonicalize(parent) {
                Ok(parent_resolved) => parent_resolved.join(abs.file_name().unwrap_or_default()),
                Err(_) => return Ok(abs), // no existing ancestor: lexically safe
            }
        }
    };

    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    // Both sides are canonicalized, so on Windows the casing matches as well.
    if !resolved.starts_with(&root) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Path resolves outside the workspace: '{}'",
            path
        ));
    }
    Ok(resolved)
}

/// Validate a path stays inside the workspace: lexical fast reject, then
/// canonicalize (resolving symlinks; parent for not-yet-existing paths) and
/// check against the workspace root.
fn validate_path(path: &str) -> Result<()> {
    resolve_workspace_path(workspace_root(), path).map(|_| ())
}

/// Tool family a call belongs to; selects the mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    File,
    Net,
    Data,
    Kb,
    Python,
    Git,
    Bash,
}

impl Family {
    fn label(self) -> &'static str {
        match self {
            Family::File => "file",
            Family::Net => "net",
            Family::Data => "data",
            Family::Kb => "kb",
            Family::Python => "python",
            Family::Git => "git",
            Family::Bash => "bash",
        }
    }
}

/// Family and base class of a tool. Unknown names are denied: a new tool
/// must declare its class here before it can run.
fn family_and_class(name: &str) -> Option<(Family, Class)> {
    match name {
        "read_file" | "list_directory" | "search_text" | "json_query" | "text_inspect"
        | "stat_file" | "diff_files" => Some((Family::File, Class::Read)),
        "write_file" | "str_replace_editor" | "replace_text" => Some((Family::File, Class::Write)),
        "calc" => Some((Family::File, Class::Exec)),
        "fetch_web" => Some((Family::Net, Class::Read)),
        "data_search" | "data_schema" => Some((Family::Data, Class::Read)),
        "kb_search" | "kb_schema" | "kb_read" => Some((Family::Kb, Class::Read)),
        "kb_insert" | "kb_update" => Some((Family::Kb, Class::Write)),
        "mini_python_interpreter" => Some((Family::Python, Class::Exec)),
        "execute_bash" => Some((Family::Bash, Class::Exec)),
        "repo_status" | "repo_diff" | "repo_log" | "repo_show" | "repo_list_branches" => {
            Some((Family::Git, Class::Read))
        }
        name if crate::tools_git::GIT_WRITE_TOOL_NAMES.contains(&name) => {
            Some((Family::Git, Class::Write))
        }
        _ => None,
    }
}

/// Whether a tool needs the `Class::Write` capability.
pub(crate) fn is_write_tool(name: &str) -> bool {
    matches!(family_and_class(name), Some((_, Class::Write)))
}

fn mask_of(policy: &crate::runtime::Policy, family: Family) -> Mask {
    match family {
        Family::File => policy.file,
        Family::Net => policy.net,
        Family::Data => policy.data,
        Family::Kb => policy.kb,
        Family::Python => policy.python,
        Family::Git => policy.git,
        Family::Bash => policy.bash,
    }
}

/// Whether the policy lets this tool exist at all (registration filter).
/// Bash is additionally gated by `bash_available()`: with an empty allowlist
/// there is nothing to run, so it is not registered.
pub(crate) fn tool_allowed(policy: &crate::runtime::Policy, name: &str) -> bool {
    if name == "execute_dev_command" {
        return crate::tools_dev::enabled();
    }
    let Some((family, class)) = family_and_class(name) else {
        return false;
    };
    let mask = mask_of(policy, family);
    match family {
        Family::Bash => {
            bash_available()
                && (mask.allows(Class::Read)
                    || mask.allows(Class::Write)
                    || mask.allows(Class::Exec))
        }
        _ => mask.allows(class),
    }
}

/// Confirms tool execution (via user interaction or auto-rules).
/// This function encapsulates the approval logic for tool execution.
/// Returns `ToolRunDecision` - whether to proceed and how it was decided.
/// I/O errors are handled internally and returned as `SystemError`.
pub async fn confirm_execute_tool(
    name: &str,
    args: &serde_json::Value,
    policy: &crate::runtime::Policy,
    is_enabled: impl Fn(&str) -> bool,
) -> ToolRunDecision {
    // Disabled tools are rejected before any prompt or confirmation:
    // no user interaction, just a system error result fed back to the LLM.
    if !is_enabled(name) {
        return ToolRunDecision::new(
            false,
            ToolRunDecisionKind::SystemError,
            Some(format!(
                "[TOOL_DISABLED] Tool '{}' is disabled in this configuration.",
                name
            )),
        );
    }

    // json_query / text_inspect are read-only and side-effect free, so they
    // never prompt (unless the read capability is denied).
    let always_auto = matches!(name, "json_query" | "text_inspect");

    // Development commands use the grant of the profile that owns the action.
    let (level, python_write, family_label, mask_text) = if name == "execute_dev_command" {
        let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
        match crate::tools_dev::decision(action) {
            Some((mask, level)) => (level, None, "dev", mask.to_string()),
            None => {
                return ToolRunDecision::new(
                    false,
                    ToolRunDecisionKind::SystemError,
                    Some(format!("[INVALID_ARGUMENTS] Unknown action '{action}'.")),
                );
            }
        }
    } else {
        let Some((family, base_class)) = family_and_class(name) else {
            return ToolRunDecision::new(
                false,
                ToolRunDecisionKind::SystemError,
                Some(format!(
                    "[TOOL_DENIED] '{name}' has no permission class; add it to the grant table."
                )),
            );
        };
        let mut classes = vec![base_class];
        let mut python_write = None;
        match family {
            Family::Bash => {
                let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                classes = vec![crate::reflex_literal::classify_command(command)];
            }
            Family::Python => {
                // `w` decides the sandbox mount: read-only or read-write.
                let write = policy.python.allows(Class::Write);
                if write {
                    classes.push(Class::Write);
                }
                python_write = Some(write);
            }
            _ => {}
        }

        let mask = mask_of(policy, family);
        let level = match decide(mask, &classes) {
            Level::Ask if always_auto => Level::Auto,
            level => level,
        };
        (level, python_write, family.label(), mask.to_string())
    };
    match level {
        Level::Deny => {
            return ToolRunDecision::new(
                false,
                ToolRunDecisionKind::SystemError,
                Some(format!(
                    "[TOOL_DENIED] '{name}' is denied by the {family_label} grant ({mask_text})."
                )),
            );
        }
        Level::Auto => {
            return ToolRunDecision {
                proceed: true,
                kind: ToolRunDecisionKind::AutoConfirm,
                reason: Some(format!(
                    "allowed automatically by the {family_label} grant ({mask_text})"
                )),
                mini_python_write: python_write,
            };
        }
        Level::Ask => {}
    }

    // Tool approval is read from the child's stdin. In the GUI build this is
    // the GUI input field, which writes `y`/`n` to the CLI process.
    print!(
        "      {}Execute this tool ({})? (y/N) {}",
        C_CYAN, name, RESET
    );
    if io::stdout().flush().is_err() {
        return ToolRunDecision::new(
            false,
            ToolRunDecisionKind::SystemError,
            Some("Failed to flush stdout".to_string()),
        );
    }

    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return ToolRunDecision::new(
            false,
            ToolRunDecisionKind::SystemError,
            Some("Failed to read stdin".to_string()),
        );
    }
    #[cfg(feature = "gui")]
    let input = crate::gui::decode_child_input(input);

    if input.trim().eq_ignore_ascii_case("y") {
        ToolRunDecision {
            proceed: true,
            kind: ToolRunDecisionKind::UserConfirm,
            reason: None,
            mini_python_write: python_write,
        }
    } else {
        ToolRunDecision::new(false, ToolRunDecisionKind::UserCancel, None)
    }
}

/// Slice `lines[start-1..end]` (1-based inclusive) and cap the joined text to
/// `max_bytes` (`0` = unlimited), ending on a line boundary.
///
/// Returns `(content, last_included_line, capped, partial_line)`. `partial_line`
/// is true only when the first line alone exceeds the cap, in which case
/// `content` is a UTF-8-safe prefix of that line.
fn slice_lines_capped(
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

fn execute_read_file_with_limit(
    args: &serde_json::Value,
    max_result_bytes: usize,
) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;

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
fn execute_read_file(args: &serde_json::Value) -> Result<serde_json::Value> {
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

fn execute_write_file(args: &serde_json::Value) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
    let content = args["content"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] content is required"))?;

    validate_path(path)?;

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

    if let Err(e) = fs::write(&tmp_path, content) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    Ok(content.len())
}

/// Build a concise mismatch report showing why fuzzy match was needed.
/// For whitespace-only diffs, reports per-line indentation shortages/excesses.
fn build_fuzzy_mismatch_report(provided: &str, actual: &str) -> serde_json::Value {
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
fn execute_str_replace(args: &serde_json::Value) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
    let old_str = args["old_string"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] old_string is required"))?;
    let new_str = args["new_string"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] new_string is required"))?;

    validate_path(path)?;

    let metadata = fs::metadata(path)
        .map_err(|e| anyhow!("[FILE_READ_FAILED] Could not stat '{}': {}", path, e))?;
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

fn execute_list_directory(
    args: &serde_json::Value,
    max_result_bytes: usize,
) -> Result<serde_json::Value> {
    let path = args["path"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] path is required"))?;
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
    };
    walk.walk(Path::new(path), "", true)?;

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

/// Cap one `execute_bash` stream for display, keeping the tail. `cap` = 0
/// means unlimited; the marker is still added when the capture layer already
/// truncated the stream. Returns `(text, bytes dropped from raw, marker_added)`.
fn cap_bash_stream(
    raw: String,
    cap: usize,
    marker: &str,
    force_marker: bool,
) -> (String, usize, bool) {
    let over = cap > 0 && raw.len() > cap;
    if !over && !force_marker {
        return (raw, 0, false);
    }
    if cap == 0 {
        return (format!("{marker}\n{raw}"), 0, true);
    }
    let marker_len = marker.len() + 1; // marker + newline
    let keep = cap.saturating_sub(marker_len).min(raw.len());
    let mut start = raw.len() - keep;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    let omitted = start;
    (format!("{marker}\n{}", &raw[start..]), omitted, true)
}

async fn execute_bash(args: &serde_json::Value) -> Result<serde_json::Value> {
    let command = args["command"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] command is required"))?;
    let cmd_trim = command.trim();

    if is_interactive_command(cmd_trim) {
        return Err(anyhow!(
            "[BASH_INTERACTIVE] Interactive commands are not allowed."
        ));
    }

    let allowed = !has_shell_metachar(cmd_trim)
        && !has_env_assignment(cmd_trim)
        && is_allowed_command(cmd_trim);

    if !allowed {
        return Err(anyhow!("[BASH_NOT_WHITELISTED] Command not in whitelist."));
    }

    // Robust check for absolute paths and directory traversal
    if ABSOLUTE_PATH_RE.is_match(cmd_trim) || PATH_TRAVERSAL_RE.is_match(cmd_trim) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Absolute paths or directory traversal detected in bash command."
        ));
    }

    // `-f` disables globbing so a filename cannot become an option.
    let output =
        crate::tools_process::run_captured("bash", &["-f", "-c", cmd_trim], "BASH").await?;
    let crate::tools_process::CapturedOutput {
        stdout: stdout_raw,
        stderr: stderr_raw,
        exit_code,
        signal,
        stdout_truncated,
        stderr_truncated,
        stdout_omitted,
        stderr_omitted,
    } = output;

    // The capture layer keeps the tail; apply the smaller bash display cap so
    // a short visible tail is not mistaken for a clean EOF.
    let limits = crate::tools_process::tool_limits();
    let (stdout, stdout_display_omitted, stdout_marked) = cap_bash_stream(
        stdout_raw,
        limits.bash_visible_bytes,
        "[... Output truncated ...]",
        stdout_truncated,
    );
    let (stderr, stderr_display_omitted, stderr_marked) = cap_bash_stream(
        stderr_raw,
        limits.bash_visible_bytes,
        "[... stderr truncated ...]",
        stderr_truncated,
    );

    let capture_truncated = stdout_truncated || stderr_truncated;
    let display_truncated = stdout_display_omitted > 0 || stderr_display_omitted > 0;
    let truncated = stdout_marked || stderr_marked;
    let mut result = json!({
        "stdout": stdout,
        "stderr": stderr,
        "exit_code": exit_code,
        "signal": signal,
        "truncated": truncated,
    });
    if stdout_truncated || stdout_display_omitted > 0 {
        result["stdout_bytes_omitted"] = json!(stdout_omitted + stdout_display_omitted as u64);
    }
    if stderr_truncated || stderr_display_omitted > 0 {
        result["stderr_bytes_omitted"] = json!(stderr_omitted + stderr_display_omitted as u64);
    }
    if truncated {
        let mut parts: Vec<String> = Vec::new();
        if capture_truncated {
            parts.push(format!(
                "capture limit {} bytes (--max-tool-result-bytes)",
                limits.max_output_bytes
            ));
        }
        if display_truncated {
            parts.push(format!(
                "display limit {} bytes (--max-bash-output-bytes)",
                limits.bash_visible_bytes
            ));
        }
        result["hint"] = json!(format!(
            "Output was truncated by the {}. Narrow the command or raise the relevant --max option.",
            parts.join(" and ")
        ));
    }
    Ok(result)
}

async fn execute_fetch_web(args: &serde_json::Value) -> Result<serde_json::Value> {
    let url = args["url"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] url is required"))?;
    validate_url_deep(url).await?;

    // Re-validate every redirect hop instead of following blindly.
    // Policy::none() is not used because docs.rs crate links redirect to
    // the latest version (https://docs.rs/<crate> -> /<crate>/latest/<crate>/).
    let redirect_policy = redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.stop(); // hop cap
        }
        let target = attempt.url();
        if let Some(prev) = attempt.previous().last()
            && prev.scheme() == "https"
            && target.scheme() == "http"
        {
            return attempt.stop(); // no https -> http downgrade
        }
        match validate_url_sync(target) {
            Ok(()) => attempt.follow(),
            Err(_) => attempt.stop(),
        }
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| {
            anyhow!(
                "[NETWORK_REQUEST_FAILED] Failed to build HTTP client: {}",
                e
            )
        })?;

    let res = client.get(url).send().await.map_err(|e| {
        anyhow!(
            "[NETWORK_REQUEST_FAILED] Failed to send request to '{}': {}",
            url,
            e
        )
    })?;
    let content_type = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();
    let body = res.text().await.map_err(|e| {
        anyhow!(
            "[NETWORK_REQUEST_FAILED] Failed to read response from '{}': {}",
            url,
            e
        )
    })?;

    let clean_text = strip_html_tags(&body);
    let truncated_content = if clean_text.len() > 20480 {
        // Walk back to a valid UTF-8 char boundary
        let mut end = 20000;
        while !clean_text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}... [Output truncated]", &clean_text[..end])
    } else {
        clean_text
    };

    Ok(json!({
        "url": url,
        "title": "Web Page Content", // Placeholder as full HTML parsing is heavy
        "content": truncated_content,
        "content_type": content_type
    }))
}

/// Scheme and host-level SSRF checks without DNS. Used at entry and for each
/// redirect hop.
fn validate_url_sync(url: &reqwest::Url) -> Result<()> {
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(anyhow!(
            "[INVALID_URL] Invalid scheme '{}'. Only http/https allowed.",
            url.scheme()
        ));
    }
    // Use the typed host (url::Host), not host_str(): the url crate stores
    // IPv6 hosts in bracketed canonical form ("[::ffff:7f00:1]"), which
    // IpAddr cannot parse and which is_ip_literal_form misses.
    let host = url
        .host()
        .ok_or_else(|| anyhow!("[INVALID_URL] Missing host: {}", url))?;
    match host {
        url::Host::Ipv4(v4) => reject_blocked_ip(&IpAddr::V4(v4))?,
        url::Host::Ipv6(v6) => reject_blocked_ip(&IpAddr::V6(v6))?,
        url::Host::Domain(domain) => {
            // Decimal / octal / hex / short IP notations that IpAddr cannot parse
            // (e.g. 2130706433, 0177.0.0.1, 0x7f.0.0.1, 127.1) all resolve to
            // loopback or private addresses; reject them outright.
            if is_ip_literal_form(domain) {
                return Err(anyhow!(
                    "[SECURITY_VIOLATION] IP literal host is not allowed: {}",
                    domain
                ));
            }
        }
    }
    Ok(())
}

/// validate_url_sync plus a DNS pre-resolution check (DNS rebinding mitigation;
/// a full fix requires a network namespace / proxy).
async fn validate_url_deep(url: &str) -> Result<()> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| anyhow!("[INVALID_URL] Malformed URL: {}", url))?;
    validate_url_sync(&parsed)?;

    // Literal hosts (IPv4, IPv6, and mapped IPv6) were fully checked by
    // validate_url_sync; only domain names need a DNS pre-resolution check.
    let url::Host::Domain(domain) = parsed
        .host()
        .ok_or_else(|| anyhow!("[INVALID_URL] Missing host: {}", url))?
    else {
        return Ok(());
    };
    let port = parsed
        .port()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });
    let addrs = tokio::net::lookup_host((domain, port)).await.map_err(|e| {
        anyhow!(
            "[NETWORK_REQUEST_FAILED] DNS resolution failed for '{}': {}",
            domain,
            e
        )
    })?;
    for addr in addrs {
        if is_blocked_ip(&addr.ip()) {
            return Err(anyhow!(
                "[SECURITY_VIOLATION] '{}' resolves to a private/local address.",
                domain
            ));
        }
    }
    Ok(())
}

fn reject_blocked_ip(ip: &IpAddr) -> Result<()> {
    if is_blocked_ip(ip) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Access to private/local network is forbidden."
        ));
    }
    Ok(())
}

fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            // IPv4-mapped IPv6 (::ffff:127.0.0.1 etc.) must be checked as IPv4:
            // it is neither loopback nor ULA in v6 terms but connects to the
            // mapped IPv4 address.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified();
            }
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// True when the host looks like an IP literal in an unusual notation that
/// `IpAddr` cannot parse (decimal / octal / hex / short form). Note that this
/// also matches short all-hex hostnames (rare, and rejected by design).
fn is_ip_literal_form(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == 'x' || c == 'X')
        })
}

fn strip_html_tags(html: &str) -> String {
    // 1. Remove non-content blocks entirely
    let html = Regex::new(r"(?is)<script.*?>.*?</script>")
        .unwrap()
        .replace_all(html, "");
    let html = Regex::new(r"(?is)<style.*?>.*?</style>")
        .unwrap()
        .replace_all(&html, "");
    let html = Regex::new(r"(?is)<head.*?>.*?</head>")
        .unwrap()
        .replace_all(&html, "");
    let html = Regex::new(r"(?is)<nav.*?>.*?</nav>")
        .unwrap()
        .replace_all(&html, "");
    let html = Regex::new(r"(?is)<footer.*?>.*?</footer>")
        .unwrap()
        .replace_all(&html, "");

    // 2. Convert links to Markdown: [text](url)
    // Using a simple regex to capture href and inner text
    let html = Regex::new(r#"(?i)<a\s+[^>]*href=["']([^"']*)["'][^>]*>(.*?)</a>"#)
        .unwrap()
        .replace_all(&html, "[$2]($1)");

    // 3. Convert structural blocks to newlines to preserve readability
    let html = Regex::new(r"(?i)<(p|div|br|h[1-6]|li|tr)[^>]*>")
        .unwrap()
        .replace_all(&html, "\n");

    // 4. Strip all remaining tags
    let text = Regex::new(r"<[^>]*>").unwrap().replace_all(&html, "");

    // 5. Decode basic entities and normalize whitespace
    let text = text
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let space_re = Regex::new(r"\n\s*\n+").unwrap();
    let text = space_re.replace_all(&text, "\n\n");

    text.trim().to_string()
}

#[cfg(test)]
#[path = "tests/tools_test.rs"]
mod tests;
