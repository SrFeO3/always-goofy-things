//! Tool dispatcher.
//!
//! Defines tool schemas ([`get_tool_definitions`]), dispatches calls, handles
//! approval and permissions ([`confirm_execute_tool`]), and validates shared
//! workspace paths.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use clap::ValueEnum;

use crate::grant::{Class, Level, Mask, decide};
#[cfg(feature = "kb")]
use crate::kb;
use crate::startup::{C_CYAN, RESET};
use crate::tools_calc;
use crate::tools_data;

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
    DeleteFile,
    MoveFile,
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
            ToolName::DeleteFile => "delete_file",
            ToolName::MoveFile => "move_file",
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
    /// `Some(mode)` when a `mini_python_interpreter` call is approved,
    /// `None` for all other tools. Filled by the dedicated mini gate only.
    pub mini_python_mount: Option<crate::tools_pymini::MountPlan>,
}

impl ToolRunDecision {
    /// A decision that carries no mini-python mount mode.
    fn new(proceed: bool, kind: ToolRunDecisionKind, reason: Option<String>) -> Self {
        Self {
            proceed,
            kind,
            reason,
            mini_python_mount: None,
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
                "name": "delete_file",
                "description": "Delete one regular file inside the workspace. Directories, symlinks, FIFOs, and devices are rejected; there is no recursive delete.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root. Do not start with '/' or '../'." }
                    },
                    "required": ["path"]
                }
            }
        }),
        serde_json::json!({
            "type": "function",
            "function": {
                "name": "move_file",
                "description": "Move or rename one regular file inside the workspace. The destination must not already exist and its parent directory must already exist; parent directories are not created. Symlinks and directories are rejected.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "old_path": { "type": "string", "description": "Current path of the file, relative to the workspace root." },
                        "new_path": { "type": "string", "description": "New path, relative to the workspace root. Must not exist." }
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
                "description": crate::tools_pymini::tool_description(python_mount(policy)),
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
    mini_python_mount: Option<crate::tools_pymini::MountPlan>,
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

    match name {
        "read_file" => {
            crate::tools_file::execute_read_file_with_limit(args, context.max_result_bytes)
        }
        "write_file" => crate::tools_file::execute_write_file(args),
        "str_replace_editor" => crate::tools_file::execute_str_replace(args),
        "replace_text" => crate::tools_search::execute_replace_text(args).await,
        "search_text" => crate::tools_search::execute_search_text(args).await,
        "json_query" => crate::tools_json::execute_json_query(args).await,
        "text_inspect" => crate::tools_inspect::execute_text_inspect(args).await,
        "stat_file" => crate::tools_fileinfo::execute_stat_file(args, context.max_result_bytes),
        "diff_files" => crate::tools_fileinfo::execute_diff_files(args, context.max_result_bytes),
        "delete_file" => crate::tools_fileops::execute_delete_file(args),
        "move_file" => crate::tools_fileops::execute_move_file(args),
        "list_directory" => {
            crate::tools_file::execute_list_directory(args, context.max_result_bytes)
        }
        "execute_bash" => crate::tools_bash::execute_bash(args).await,
        "execute_dev_command" => crate::tools_dev::execute(args).await,
        "fetch_web" => crate::tools_fetch::execute_fetch_web(args).await,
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
            let Some(mount) = mini_python_mount else {
                return Ok(serde_json::to_value(
                    crate::tools_pymini::MiniPythonResponse::internal_error_response(),
                )?);
            };
            Ok(serde_json::to_value(
                crate::tools_pymini::execute(args, mount).await,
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

fn canonicalize_with_missing(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = path;
    loop {
        let Some(name) = probe.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            return path.to_path_buf();
        };
        if let Ok(canonical) = fs::canonicalize(parent) {
            let mut out = canonical;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return out;
        }
        probe = parent;
    }
}

fn private_roots_from(paths: &crate::paths::Paths) -> Vec<PathBuf> {
    [&paths.config_dir, &paths.data_dir, &paths.state_dir]
        .into_iter()
        .map(|dir| canonicalize_with_missing(dir))
        .collect()
}

/// Application-private roots (config, data, state, KB/logs/sessions).
pub(crate) fn app_private_roots() -> Vec<PathBuf> {
    match crate::paths::get() {
        Ok(paths) => private_roots_from(&paths),
        Err(_) => Vec::new(),
    }
}

/// Whether `path` is under any of `roots` (both already absolute; entry paths
/// from tool walkers are built from resolved workspace paths).
pub(crate) fn is_path_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

fn ensure_not_app_private(resolved: &Path, path: &str) -> Result<()> {
    let roots = app_private_roots();
    if !roots.is_empty() && is_path_under_roots(resolved, &roots) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] '{}' is in an application-private directory.",
            path
        ));
    }
    Ok(())
}

fn workspace_contains_roots(workspace: &Path, roots: &[PathBuf]) -> bool {
    let workspace = canonicalize_with_missing(workspace);
    roots
        .iter()
        .any(|root| root.starts_with(&workspace) || workspace.starts_with(root))
}

/// Whether the workspace contains an application-private directory (for
/// Python mount confinement).
pub(crate) fn workspace_contains_app_private() -> bool {
    workspace_contains_roots(&workspace_root_or_cwd(), &app_private_roots())
}

fn has_git_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == OsStr::new(".git")))
}

fn check_literal_relative_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(anyhow!("[INVALID_ARGUMENTS] Path must not be empty."));
    }
    match crate::literal_check::check_relative_path(path) {
        Ok(()) => Ok(()),
        Err(crate::literal_check::PathViolation::Absolute) => Err(anyhow!(
            "[SECURITY_VIOLATION] Absolute paths are forbidden."
        )),
        Err(crate::literal_check::PathViolation::Traversal) => Err(anyhow!(
            "[SECURITY_VIOLATION] Directory traversal outside workspace is forbidden."
        )),
    }
}

/// Resolve `path` under `root` one component at a time. Every existing prefix
/// is canonicalized and checked against `root`, so a symlink anywhere in the
/// path (including above not-yet-existing components) cannot escape.
fn resolve_in_root(root: &Path, path: &str, follow_final: bool) -> Result<(PathBuf, PathBuf)> {
    let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let components: Vec<Component<'_>> = Path::new(path).components().collect();
    let last = components.len().saturating_sub(1);
    let mut current = root_canon.clone();
    for (index, component) in components.iter().enumerate() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
                if !current.starts_with(&root_canon) {
                    return Err(anyhow!(
                        "[SECURITY_VIOLATION] Directory traversal outside workspace is forbidden."
                    ));
                }
            }
            Component::Normal(name) => {
                current.push(name);
                if index == last && !follow_final {
                    continue;
                }
                if let Ok(canonical) = fs::canonicalize(&current) {
                    if !canonical.starts_with(&root_canon) {
                        return Err(anyhow!(
                            "[SECURITY_VIOLATION] Path resolves outside the workspace: '{}'",
                            path
                        ));
                    }
                    current = canonical;
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(anyhow!(
                    "[SECURITY_VIOLATION] Absolute paths are forbidden."
                ));
            }
        }
    }
    if !current.starts_with(&root_canon) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Path resolves outside the workspace: '{}'",
            path
        ));
    }
    Ok((root_canon, current))
}

/// Resolve a workspace-relative path to an absolute path, enforcing the same
/// containment policy as the tools: relative only, no escaping `..`, and every
/// resolved step must stay under `root` (symlinks are resolved).
/// Missing files are allowed as long as their existing ancestor resolves inside
/// `root`.
pub(crate) fn resolve_workspace_path(root: &Path, path: &str) -> Result<PathBuf> {
    check_literal_relative_path(path)?;
    let (_, resolved) = resolve_in_root(root, path, true)?;
    ensure_not_app_private(&resolved, path)?;
    Ok(resolved)
}

/// [`resolve_workspace_path`] plus rejection of paths under `.git`, for tools
/// that modify the workspace (read-only tools may inspect `.git`).
pub(crate) fn validate_write_path(path: &str) -> Result<()> {
    let root = workspace_root();
    check_literal_relative_path(path)?;
    let (root_canon, resolved) = resolve_in_root(root, path, true)?;
    ensure_not_app_private(&resolved, path)?;
    let resolved_relative = resolved.strip_prefix(&root_canon).ok();
    if has_git_component(Path::new(path)) || resolved_relative.is_some_and(has_git_component) {
        return Err(anyhow!("[SECURITY_VIOLATION] Path must not be under .git."));
    }
    Ok(())
}

/// Like [`resolve_workspace_path`] but leaves the final component unresolved,
/// so callers that record or inspect a trailing symlink see the link itself.
pub(crate) fn resolve_workspace_path_no_follow(root: &Path, path: &str) -> Result<PathBuf> {
    check_literal_relative_path(path)?;
    let (_, resolved) = resolve_in_root(root, path, false)?;
    ensure_not_app_private(&resolved, path)?;
    Ok(resolved)
}

/// Validate a path stays inside the workspace: literal check, component-wise
/// canonicalization (resolving symlinks), and containment/app-private checks.
pub(crate) fn validate_path(path: &str) -> Result<()> {
    resolve_workspace_path(workspace_root(), path).map(|_| ())
}

/// Decode an HTTP body using the Content-Type charset, falling back to UTF-8.
pub(crate) fn decode_http_body(bytes: &[u8], content_type: &str) -> String {
    let label = content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"'))
    });
    let encoding = label
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

/// Tool family a call belongs to; selects the mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    File,
    FsDelete,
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
            Family::FsDelete => "fs_delete",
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
        "write_file" | "str_replace_editor" | "replace_text" | "move_file" => {
            Some((Family::File, Class::Write))
        }
        "delete_file" => Some((Family::FsDelete, Class::Write)),
        "calc" => Some((Family::File, Class::Exec)),
        "fetch_web" => Some((Family::Net, Class::Network)),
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
        Family::FsDelete => policy.fs_delete,
        Family::Net => policy.net,
        Family::Data => policy.data,
        Family::Kb => policy.kb,
        Family::Python => policy.python,
        Family::Git => policy.git,
        Family::Bash => policy.bash,
    }
}

/// Workspace mount mode chosen by the python grant: `r` read-only, `w`
/// writable (implies `r`), neither no filesystem at all.
fn python_mount(policy: &crate::runtime::Policy) -> crate::tools_pymini::MountPlan {
    if workspace_contains_app_private() {
        return crate::tools_pymini::MountPlan::None;
    }
    let read = policy.python.allows(Class::Read);
    let write = policy.python.allows(Class::Write);
    if write {
        crate::tools_pymini::MountPlan::ReadWrite
    } else if read {
        crate::tools_pymini::MountPlan::ReadOnly
    } else {
        crate::tools_pymini::MountPlan::None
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
    if family == Family::Bash && !bash_available() {
        return false;
    }
    mask.allows(class)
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
    let (level, python_mount_plan, family_label, mask_text) = if name == "execute_dev_command" {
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
        let mut python_mount_plan = None;
        if family == Family::Python {
            // `r` mounts the workspace read-only, `w` writable (implies `r`).
            if policy.python.allows(Class::Read) {
                classes.push(Class::Read);
            }
            if policy.python.allows(Class::Write) {
                classes.push(Class::Write);
            }
            python_mount_plan = Some(python_mount(policy));
        }

        let mask = mask_of(policy, family);
        let level = match decide(mask, &classes) {
            Level::Ask if always_auto => Level::Auto,
            level => level,
        };
        (level, python_mount_plan, family.label(), mask.to_string())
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
                mini_python_mount: python_mount_plan,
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
            mini_python_mount: python_mount_plan,
        }
    } else {
        ToolRunDecision::new(false, ToolRunDecisionKind::UserCancel, None)
    }
}

#[cfg(test)]
#[path = "tests/tools_test.rs"]
mod tests;
