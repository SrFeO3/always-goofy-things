//! CLI initialization and runtime configuration.
//!
//! Parses command-line arguments, renders the startup banner,
//! and defines global configuration constants for the application.

use std::collections::BTreeMap;
use std::env;

use anyhow::{Result, anyhow};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::compat_provider::{LlmProvider, ProviderExtra};
use crate::compat_resilience::ToolResultFormat;
use crate::config::{self, Origin};
use crate::grant::Mask;
use crate::secret;
use crate::tools::ToolName;

/// One `--unsafe-grant-dev` value: a profile name and its mask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DevGrant {
    pub(crate) profile: String,
    pub(crate) mask: Mask,
}

impl DevGrant {
    fn parse(text: &str) -> Result<Self, String> {
        let (profile, mask) = match text.split_once(':') {
            Some((profile, mask)) => (profile.trim(), Mask::parse(mask.trim())?),
            None => (text.trim(), crate::grant::DEV_DEFAULT),
        };
        validate_profile(profile)?;
        crate::grant::validate_grant("dev", mask)?;
        Ok(Self {
            profile: profile.to_string(),
            mask,
        })
    }
}

impl std::fmt::Display for DevGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.profile, self.mask)
    }
}

/// Profile names: lowercase letter, then `[a-z0-9_-]` (max 32 bytes).
fn validate_profile(name: &str) -> Result<(), String> {
    let valid = name.len() <= 32
        && name.bytes().enumerate().all(|(i, b)| {
            if i == 0 {
                b.is_ascii_lowercase()
            } else {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
            }
        });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "profile name must match ^[a-z][a-z0-9_-]{{0,31}}$ (got '{name}')"
        ))
    }
}

/// The official name and description of this application
pub const APP_NAME: &str = "Always-Goofy-Things";
pub const APP_BIN_NAME: &str = "always-goofy-things";
pub const APP_DESCRIPTION: &str = "A lightweight LLM loop for software development tasks.";

// ANSI escape sequences for text styling.
pub const HDR_RED: &str = "\x1b[48;2;218;75;80m";
pub const HDR_GREEN: &str = "\x1b[48;2;33;131;75m";

pub const BG_RED: &str = "\x1b[48;2;190;85;85m";
pub const BG_GREEN: &str = "\x1b[48;2;65;123;78m";
pub const BG_GRAY: &str = "\x1b[48;2;85;85;90m";

pub const C_GRAY: &str = "\x1b[90m";
pub const C_RED: &str = "\x1b[31m";
pub const C_GREEN: &str = "\x1b[32m";
pub const C_CYAN: &str = "\x1b[36m";
pub const C_MAGENTA: &str = "\x1b[35m";
pub const C_YELLOW: &str = "\x1b[93m";

pub const C_DIM_GRAY: &str = "\x1b[90m";
pub const C_DIM_GREEN: &str = "\x1b[32m";

pub const RESET: &str = "\x1b[0m";
pub const ERASE_LINE: &str = "\x1b[K";
pub const EMPTY: &str = "";

/// UI decoration and friendliness level
pub type PrettyLevel = u8;

/// UI verbosity for LLM conversation display
pub type Verbosity = u8;

/// Session label length limit (bytes; keeps file names within path limits).
const SESSION_LABEL_MAX_LEN: usize = 64;

/// Validate a session label (1-64 bytes of `[A-Za-z0-9_-]`) and return it owned.
pub(crate) fn validated_session_label(s: &str) -> std::result::Result<String, String> {
    if s.is_empty()
        || s.len() > SESSION_LABEL_MAX_LEN
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "session label must be 1-{SESSION_LABEL_MAX_LEN} ASCII letters, digits, '-' or '_' (got {s:?})"
        ));
    }
    Ok(s.to_string())
}

/// CLI subcommands. When one is given, it runs immediately and the app exits
/// instead of starting the interactive session.
#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Print the third-party licensing notices bundled into the binary and exit.
    License,
}

/// Explicit config inside the workspace is allowed but editable by the agent.
fn warn_if_config_inside_workspace(config: &Config, store: &config::Store) {
    let Some(path) = store.path.as_deref() else {
        return;
    };
    let Ok(workspace) = std::fs::canonicalize(&config.working_dir) else {
        return;
    };
    let config_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if config_path.starts_with(&workspace) {
        eprintln!(
            "{C_YELLOW}[CONFIG_WARN] {} is inside the workspace; the agent's tools can modify it.{RESET}",
            config_path.display()
        );
    }
}

/// Resolve against the initial cwd (before `-w`), normalizing `.` and `..`.
fn absolutize(path: std::path::PathBuf) -> Result<std::path::PathBuf> {
    let absolute = if path.is_absolute() {
        path
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| anyhow!("[PATH_ERROR] Cannot determine the current directory: {e}"))?;
        cwd.join(path)
    };
    Ok(normalize_lexical(&absolute))
}

fn normalize_lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// What the config layer resolved at startup.
pub struct Resolution {
    pub(crate) store: config::Store,
    pub(crate) origins: BTreeMap<String, Origin>,
}

impl Resolution {
    /// `" (config)"` / `" (env)"` / `" (cli)"`, empty for built-in defaults.
    pub(crate) fn note(&self, arg: &str) -> String {
        match self.origins.get(arg) {
            Some(origin) => format!(" ({})", origin.label()),
            None => String::new(),
        }
    }
}

/// The Always-Goofy-Things CLI configuration
#[derive(Parser, Debug, Clone)]
#[command(
    name = APP_NAME,
    bin_name = APP_BIN_NAME,
    version,
    about = APP_DESCRIPTION,
    disable_version_flag = true,
    help_template = "\
{before-help}The {name} v{version}
{about-with-newline}
{usage-heading} {usage}

{all-args}

NOTE: Command-line options always override their corresponding environment variables.
{after-help}",
    help_expected = true
)]
pub struct Config {
    /// Directory where AI tools operate
    #[arg(short = 'w', long, env = "WORKING_DIR", default_value = ".")]
    pub working_dir: String,

    /// Config file to load (default: platform config directory)
    #[arg(long = "config", value_name = "PATH")]
    pub config_path: Option<String>,

    /// Ignore the config file; use built-in defaults, CLI and env only
    #[arg(
        long = "no-config",
        conflicts_with = "config_path",
        default_value_t = false
    )]
    pub no_config: bool,

    /// Disable the application log (decisions and errors)
    #[arg(long = "no-log", env = "AGT_NO_LOG", default_value_t = false)]
    pub no_log: bool,

    /// Endpoint for the Chat API
    #[arg(
        short = 'u',
        long,
        env = "LLM_URL",
        default_value = "http://localhost:11434/api/chat"
    )]
    pub llm_url: String,

    /// The LLM model name to use
    #[arg(short = 'm', long, env = "LLM_MODEL", default_value = "gemma4:12b")]
    pub llm_model: String,

    /// API key for authentication (no value: prompt; `-`: read stdin)
    #[arg(
        short = 'k',
        long,
        env = "LLM_API_KEY",
        value_name = "KEY",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    pub llm_api_key: Option<String>,

    /// Capability mask for the file tools: `r`/`w`/`x`/`n`, each letter
    /// lowercase (confirm), uppercase (automatic), or omitted; `-` is ignored
    #[arg(
        long = "unsafe-grant-file",
        value_name = "MASK",
        env = "AGT_GRANT_FILE",
        default_value = "rwx-",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_file: Mask,

    /// Capability mask for delete_file (only `w` is read)
    #[arg(
        long = "unsafe-grant-fs-delete",
        value_name = "MASK",
        env = "AGT_GRANT_FS_DELETE",
        default_value = "----",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_fs_delete: Mask,

    /// Capability mask for fetch_web (network reach)
    #[arg(
        long = "unsafe-grant-net",
        value_name = "MASK",
        env = "AGT_GRANT_NET",
        default_value = "---n",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_net: Mask,

    /// Capability mask for data_search / data_schema
    #[arg(
        long = "unsafe-grant-data",
        value_name = "MASK",
        env = "AGT_GRANT_DATA",
        default_value = "r---",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_data: Mask,

    /// Capability mask for the KB tools (reads and writes)
    #[arg(
        long = "unsafe-grant-kb",
        value_name = "MASK",
        env = "AGT_GRANT_KB",
        default_value = "rw--",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_kb: Mask,

    /// Capability mask for mini_python_interpreter (`r`/`w` select the mount)
    #[arg(
        long = "unsafe-grant-python",
        value_name = "MASK",
        env = "AGT_GRANT_PYTHON",
        default_value = "rwx-",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_python: Mask,

    /// Capability mask for the repo_* tools (reads and local writes)
    #[arg(
        long = "unsafe-grant-git",
        value_name = "MASK",
        env = "AGT_GRANT_GIT",
        default_value = "r---",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_git: Mask,

    /// Capability mask for execute_bash (only `x` is read)
    #[arg(
        long = "unsafe-grant-bash",
        value_name = "MASK",
        env = "AGT_GRANT_BASH",
        default_value = "----",
        allow_hyphen_values = true,
        value_parser = Mask::parse
    )]
    pub grant_bash: Mask,

    /// Development command profiles to allow (PROFILE[:MASK]); repeatable
    #[arg(
        long = "unsafe-grant-dev",
        value_name = "PROFILE[:MASK]",
        env = "AGT_GRANT_DEV",
        value_delimiter = ',',
        value_parser = DevGrant::parse
    )]
    pub(crate) grant_dev: Vec<DevGrant>,

    /// UI verbosity for LLM conversation display
    #[arg(
      short = 'v',
      long,
      env = "VERBOSE_LEVEL",
      value_parser = clap::value_parser!(u8).range(0..=4),
      default_value_t = 1
    )]
    pub verbose_level: Verbosity,

    /// Set UI decoration and friendliness level
    #[arg(
      short = 'p',
      long,
      env = "PRETTY_LEVEL",
      value_parser = clap::value_parser!(u8).range(0..=1),
      default_value_t = 1
    )]
    pub pretty_level: PrettyLevel,

    /// Maximum requests per minute for the LLM API (0 = unlimited)
    #[arg(short = 'r', long, env = "LLM_RPM", default_value_t = 0)]
    pub llm_rpm: u32,

    /// Maximum output tokens per LLM request
    #[arg(short = 'T', long, env = "MAX_OUTPUT_TOKENS", default_value_t = 65536)]
    pub max_output_tokens: u32,

    /// Stop after N consecutive empty LLM responses in the reasoning loop (0 = unlimited)
    #[arg(
        short = 'E',
        long,
        env = "MAX_REASONING_EMPTY_RESPONSES",
        default_value_t = 2
    )]
    pub max_reasoning_empty_responses: u32,

    /// Stop after N consecutive LLM connection/API errors in the reasoning loop
    /// before giving up (0 = unlimited). Retried with exponential backoff.
    #[arg(long, env = "MAX_REASONING_LLM_ERRORS", default_value_t = 5)]
    pub max_reasoning_llm_errors: u32,

    /// Session label for persistence (suffix for session files).
    /// Allowed: ASCII letters, digits, '-' and '_' (1-64 bytes).
    #[arg(
        short = 's',
        long,
        env = "SESSION_LABEL",
        default_value = "default",
        value_parser = validated_session_label
    )]
    pub session_label: String,

    /// LLM API provider (auto-detected from URL if not specified)
    #[arg(short = 'P', long, env = "LLM_PROVIDER", value_enum)]
    pub provider: Option<LlmProvider>,

    /// Extra provider behaviors ("dialects") for gateways / non-major
    /// providers (comma-separated or repeated).
    #[arg(
        long = "provider-extras",
        env = "PROVIDER_EXTRAS",
        value_delimiter = ','
    )]
    pub provider_extras: Vec<ProviderExtra>,

    /// How tool results are formatted when sent to the LLM
    #[arg(short = 'R', long, env = "TOOL_RESULT_FORMAT", value_enum, default_value_t = ToolResultFormat::JsonString)]
    pub tool_result_format: ToolResultFormat,

    /// Only these AI tools are enabled (repeatable / comma-separated).
    /// When unset, all tools are enabled. Disabled tools are hidden from the
    /// LLM and refuse to execute even if called.
    /// Note: todo jobs need `read_file` (and `write_file` for report tasks);
    /// disabling them breaks the todo workflow.
    #[arg(long = "only-tools", env = "ONLY_TOOLS", value_delimiter = ',')]
    pub only_tools: Vec<ToolName>,

    /// Write each turn's final LLM response to a file.
    /// Append each turn with a separator.
    #[arg(short = 'o', long = "output", env = "OUTPUT_FILE")]
    pub output_file: Option<String>,

    /// Maximum reasoning turns per user message (tool-calling loop safety limit) (0 = unlimited).
    #[arg(long, env = "MAX_REASONING_TURNS", default_value_t = 30)]
    pub max_reasoning_turns: u32,

    /// Maximum consecutive replan attempts without reducing unchecked tasks (Mode 2).
    /// When the replan loop fails to decrease `- [ ]` count this many times, the application stops.
    /// `0` = unlimited (never stop on replan stalls).
    #[arg(long, env = "MAX_REPLAN_ATTEMPTS", default_value_t = 3)]
    pub max_replan_attempts: u32,

    /// Maximum bytes per tool result (read_file content, execute_bash /
    /// search_text output, mini_python stdout+stderr). Excess keeps the tail;
    /// read_file text is capped at a line boundary and larger non-text reads
    /// are rejected (0 = unlimited).
    #[arg(
        long,
        env = "MAX_TOOL_RESULT_BYTES",
        default_value_t = 131072,
        aliases = ["max-tool-output-bytes", "max-read-bytes"]
    )]
    pub max_tool_result_bytes: usize,

    /// Maximum visible bytes per stream (stdout / stderr each) returned by
    /// execute_bash; excess keeps the tail and is marked truncated
    /// (0 = unlimited). Capture is still bounded by --max-tool-result-bytes.
    #[arg(long, env = "MAX_BASH_OUTPUT_BYTES", default_value_t = 4096)]
    pub max_bash_output_bytes: usize,

    /// Wall-clock timeout in seconds for execute_bash / search_text (0 = unlimited).
    #[arg(long, env = "TOOL_TIMEOUT_SECS", default_value_t = 30)]
    pub tool_timeout_secs: u64,

    /// Database type for data_search / data_schema tools.
    /// Supported: greptimedb, clickhouse, influxdb.
    /// When set, the data tools are enabled.
    #[arg(long, env = "DB_TYPE")]
    pub db_type: Option<String>,

    /// Database HTTP query endpoint URL (full path).
    /// Required when --db-type is set.
    #[arg(long, env = "DB_URL")]
    pub db_url: Option<String>,

    /// Authentication key/token for the database (no value: prompt; `-`: stdin).
    /// GreptimeDB/ClickHouse: user:password (Basic auth).
    /// InfluxDB: API token (Bearer auth).
    #[arg(
        long,
        env = "DB_AUTH_KEY",
        value_name = "KEY",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    pub db_auth_key: Option<String>,

    /// Query timeout in seconds (default: 30).
    #[arg(long, env = "DB_TIMEOUT", default_value_t = 30)]
    pub db_timeout: u64,

    /// Maximum response size in bytes before truncation (default: 65536 = 64KB).
    #[arg(long, env = "DB_MAX_BYTES", default_value_t = 65536)]
    pub db_max_bytes: usize,

    /// Runtime flag set at startup: the workspace root is inside a supported
    /// git worktree. Not a CLI option.
    #[arg(skip)]
    pub git_available: bool,

    /// Maximum response size in bytes of a kb_search result before
    /// truncation (default: 65536 = 64KB).
    #[arg(long, env = "KB_MAX_BYTES", default_value_t = 65536)]
    pub kb_max_bytes: usize,

    /// Optional subcommand (e.g. `license`); runs and exits instead of
    /// starting the app.
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Config {
    /// Parse the CLI, resolve secrets and apply the config file.
    ///
    /// Precedence is `CLI > env > config.toml > built-in default`; values are
    /// taken from the file only for options clap left at `DefaultValue`.
    pub(crate) fn resolve() -> Result<(Config, Resolution)> {
        let matches = Self::command().get_matches();
        let mut config = Self::from_arg_matches(&matches).map_err(|e| anyhow!(e.to_string()))?;

        config.llm_api_key = secret::resolve(
            config.llm_api_key.take(),
            matches.value_source("llm_api_key"),
            "LLM API key",
        )?;
        config.db_auth_key = secret::resolve(
            config.db_auth_key.take(),
            matches.value_source("db_auth_key"),
            "database auth key",
        )?;

        // `--config` beats `AGT_CONFIG`; `--no-config` disables both. The env
        // is read manually so an exported AGT_CONFIG cannot conflict with
        // `--no-config` (clap only sees the CLI flag).
        let env_config = std::env::var_os("AGT_CONFIG").map(std::path::PathBuf::from);
        let explicit_path = config.config_path.clone().map(std::path::PathBuf::from);
        let (path, explicit) = if config.no_config {
            (None, false)
        } else if let Some(path) = explicit_path {
            (Some(absolutize(path)?), true)
        } else if let Some(path) = env_config {
            (Some(absolutize(path)?), true)
        } else {
            (Some(crate::paths::get()?.config_file()), false)
        };
        let store = config::Store::open(path, explicit)?;
        if explicit {
            warn_if_config_inside_workspace(&config, &store);
        }
        let applied = config::apply(&mut config, &store, &matches)?;
        config::warn_reserved_dev_profiles(&store);
        for grant in &config.grant_dev {
            config::validate_dev_profile(&store, &grant.profile)?;
        }
        crate::tools_dev::resolve(&store, &config.grant_dev)?;
        for (family, mask) in [
            ("file", config.grant_file),
            ("fs_delete", config.grant_fs_delete),
            ("net", config.grant_net),
            ("data", config.grant_data),
            ("kb", config.grant_kb),
            ("python", config.grant_python),
            ("git", config.grant_git),
            ("bash", config.grant_bash),
        ] {
            crate::grant::validate_grant(family, mask).map_err(|e| anyhow!(e))?;
        }

        let mut origins = BTreeMap::new();
        for spec in config::KEYS {
            let origin = match matches.value_source(spec.arg) {
                Some(ValueSource::CommandLine) => Some(Origin::Cli),
                Some(ValueSource::EnvVariable) => Some(Origin::Env),
                _ if applied.contains(&spec.arg) => Some(Origin::Config),
                _ => None,
            };
            if let Some(origin) = origin {
                origins.insert(spec.arg.to_string(), origin);
            }
        }

        Ok((config, Resolution { store, origins }))
    }
    /// Whether a tool (by its canonical name) is enabled: not filtered by
    /// `--only-tools`, available in this workspace, and not denied by the
    /// current capability mask.
    pub fn is_tool_enabled(&self, name: &str) -> bool {
        let selected =
            self.only_tools.is_empty() || self.only_tools.iter().any(|t| t.as_str() == name);
        selected
            && (self.git_available || !crate::tools_git::is_git_tool(name))
            && crate::tools::tool_allowed(&crate::runtime::get(), name)
    }

    /// Whether an extra provider behavior ("dialect") is enabled.
    pub fn provider_extra_enabled(&self, extra: ProviderExtra) -> bool {
        self.provider_extras.contains(&extra)
    }
}

/// Build the initial system message describing immutable workspace rules.
/// Used as `messages[0]` for every new session.
/// Sections that reference disabled tools are omitted, so the LLM only sees
/// guidance for tools it can actually call.
pub fn system_message(config: &Config) -> crate::model::Message {
    build_system_message(base_system_sections(|n| config.is_tool_enabled(n), true))
}

/// Base sections shared by all system messages.
/// Section numbers are FIXED: disabling a tool only removes its own line,
/// leaving the other numbers unchanged. Missing numbers (gaps) are
/// intentional when tools are disabled.
/// - ## 1 / ## 3: always present
/// - ## 2: umbrella for tool sections, present only when at least one tool
///   is enabled; ## 2-1 ... ## 2-7 are the fixed tool categories
/// - ## 4: Todo Context (appended by the todo-mode builders)
fn base_system_sections(
    is_enabled: impl Fn(&str) -> bool,
    include_kb_playbook: bool,
) -> Vec<String> {
    #[cfg(not(feature = "kb"))]
    let _ = include_kb_playbook;
    let mut sections = vec![
        "## 1. Workspace Context\n\
         - Current Working Directory: Your root is ./ (the current directory).\n\
         - Relative Paths Only: You MUST use relative paths (e.g., file.txt, ./src/) for all operations.\n\
         - Prohibitions: NEVER use absolute paths starting with /. NEVER use ../ to escape the directory."
            .to_string(),
    ];

    // Tool categories live under the fixed umbrella ## 2; each category and
    // each tool line keeps a fixed position, so toggling a tool never shifts
    // the numbers of the remaining lines (gaps are fine).
    let mut tool_sections: Vec<String> = Vec::new();

    if is_enabled("execute_bash") {
        tool_sections.push(format!(
            "## 2-1. Command Execution (execute_bash)\n\
             - Allowed command patterns: [{}]\n\
             - Pipelines (`|`) are not allowed.\n\
             - Shell syntax is rejected: ;, &, <, >, $, backticks, quotes, backslash, parentheses, braces, ~\n\
             - Globbing is disabled; pass explicit paths instead.\n\
             - Interactive commands (e.g., nano, vim, top, ssh) are strictly forbidden. Always check the whitelist.",
            crate::tools::ALLOW_COMMAND_LIST.join(", ")
        ));
    }

    let mut file_names: Vec<&str> = Vec::new();
    let mut file_lines: Vec<&str> = Vec::new();
    if is_enabled("read_file") {
        file_names.push("read_file");
        file_lines.push(
            "- read_file: Read file contents; start/end form a 1-based inclusive range (lines for text files, pages for PDFs).",
        );
    }
    if is_enabled("str_replace_editor") {
        file_names.push("str_replace_editor");
        file_lines.push(
            "- str_replace_editor: Replace one exact string block; prefer it over write_file for partial edits. old_string must match the file exactly, including whitespace and indentation.",
        );
    }
    if is_enabled("replace_text") {
        file_names.push("replace_text");
        file_lines.push(
            "- replace_text: Replace every regex match across files (like `sed -i`, but one line at a time). Use it for mechanical edits in many files or for all occurrences in one file; use dry_run first when unsure.",
        );
    }
    if is_enabled("write_file") {
        file_names.push("write_file");
        file_lines.push(
            "- write_file: Create a new file or fully replace an existing one; for new files and full rewrites only. Missing parent directories are created automatically.",
        );
    }
    if is_enabled("move_file") {
        file_names.push("move_file");
        file_lines.push(
            "- move_file: Move or rename one regular file inside the workspace (old_path, new_path). The destination must not exist and its parent directory must already exist; directories are not created.",
        );
    }
    if is_enabled("delete_file") {
        file_names.push("delete_file");
        file_lines.push(
            "- delete_file: Delete one regular file inside the workspace. Directories, symlinks, and non-regular files are rejected; there is no recursive delete.",
        );
    }
    if !file_names.is_empty() {
        tool_sections.push(format!(
            "## 2-2. File Operations ({})\n{}",
            file_names.join(", "),
            file_lines.join("\n")
        ));
    }

    let mut retrieval_names: Vec<&str> = Vec::new();
    let mut retrieval_lines: Vec<&str> = Vec::new();
    if is_enabled("list_directory") {
        retrieval_names.push("list_directory");
        retrieval_lines.push(
            "- list_directory: List files and directories (optionally recursive) to explore the project structure. Prefer file_name_ends_with / file_name_contains over a full recursive dump when looking for a file by name.",
        );
    }
    if is_enabled("search_text") {
        retrieval_names.push("search_text");
        retrieval_lines.push(
            "- search_text: Search workspace files with a Rust regex; respects .gitignore, skips .git/hidden/binary, and supports include/exclude globs, context lines, case_sensitive, fixed_strings, invert, and limit/offset paging.",
        );
    }
    if is_enabled("json_query") {
        retrieval_names.push("json_query");
        retrieval_lines.push(
            "- json_query: Query a workspace JSON/NDJSON file (or inline input) with jq syntax (path or input, slurp, null_input, limit/offset). Ambient I/O such as env/input/debug is blocked; use mini_python for complex logic.",
        );
    }
    if is_enabled("text_inspect") {
        retrieval_names.push("text_inspect");
        retrieval_lines.push(
            "- text_inspect: Read-only head/tail/sort/uniq lines (with line numbers), wc-style line/word/byte/char counts, or md5/sha256 of a file or inline input.",
        );
    }
    if is_enabled("stat_file") {
        retrieval_names.push("stat_file");
        retrieval_lines.push(
            "- stat_file: Report metadata for workspace paths (type, size, mtime, mode, symlink target) and whether the content is text, binary, or empty; use before read_file when the file type is unknown.",
        );
    }
    if is_enabled("diff_files") {
        retrieval_names.push("diff_files");
        retrieval_lines.push(
            "- diff_files: Compare two workspace files and return a unified diff (like `diff -u`) with addition/deletion counts.",
        );
    }
    if is_enabled("fetch_web") {
        retrieval_names.push("fetch_web");
        retrieval_lines.push(
            "- fetch_web: Supports only http/https. Access to private or local networks is strictly prohibited.",
        );
    }
    if is_enabled("data_search") || is_enabled("data_schema") {
        retrieval_names.push("data_search, data_schema");
        retrieval_lines.push(
            "- data_search / data_schema: Query the configured database (requires --db-type).",
        );
    }
    #[cfg(feature = "kb")]
    if is_enabled("kb_search") || is_enabled("kb_schema") || is_enabled("kb_read") {
        retrieval_names.push("kb_search, kb_schema, kb_read");
        retrieval_lines.push(
            "- kb_read: Read a document's units (paragraphs/pages) in order. kb_search / kb_schema: read-only SQL against the local Knowledge Base sqlite file. Write tools kb_insert / kb_update are also available.",
        );
    }
    if !retrieval_names.is_empty() {
        tool_sections.push(format!(
            "## 2-3. Information Retrieval ({})\n{}",
            retrieval_names.join(", "),
            retrieval_lines.join("\n")
        ));
    }

    if is_enabled("calc") {
        tool_sections.push(
            "## 2-4. Deterministic Calculation (calc)\n\
             - calc: Deterministic, side-effect-free evaluator for arithmetic, percentages, rates, byte/unit conversion, epoch (ns/s/ms) to UTC datetime conversion, decoding (base64/hex/url/json), and string normalization; accepts all needed expressions as one batch in a single call. Use it for ALL computations and conversions; never compute or convert values by mental arithmetic or guesswork."
                .to_string(),
        );
    }

    #[cfg(feature = "kb")]
    if include_kb_playbook && (is_enabled("kb_search") || is_enabled("kb_schema")) {
        tool_sections.push(
            "## 2-5. Knowledge Base (kb_*)\n\
             - Answer from the KB: base every statement about a document's content on kb_search / kb_schema results, never on memory; cite the source unit(s) (matched_text / position) that back each answer. Use the v_*_current views so superseded (old) document versions do not leak into answers.\n\
             - Analysis procedure (document work belongs to jobs, not dialogue):\n\
               (1) Knowledge extraction is an app-driven job: run `/kb extract` (or `/kb extract --dry-run` first for chunk/cost estimates). Do NOT extract a whole document inline in dialogue.\n\
               (2) Cross-document work (dependencies, contradictions, canonical identity, reports) is another job: `/kb analyze \"<goal>\"`. Small lookups stay in dialogue.\n\
               (3) Answer from the KB: base every statement about a document's content on kb_search / kb_schema results, never on memory; cite the source unit(s) (matched_text / position) that back each answer. Use the v_*_current views so superseded (old) document versions do not leak into answers.\n\
               (4) Evidence is mandatory for writes: every claim / relation / event must have an evidence row whose matched_text is a verbatim excerpt from the source unit and whose source_unit_id points at that unit. Never paraphrase or invent matched_text; do not insert a statement with no source unit to back it. For a cross-document relation, the evidence needs source_unit_id (its document_id is derived from that unit).\n\
               (5) Never set analysis_status yourself (the `/kb extract` job finalizes it after mechanical coverage). Never treat \"analyzing\" as finished, and never skip sections as \"low importance\" - if you cannot cover something, record it explicitly in annotations instead of silently omitting it.\n\
               (6) Report progress with verified numbers from kb_search (e.g. COUNT(*) of units / claims), never from memory or estimates. For cross-document identity, resolve duplicates with canonical_entities + entity_links (via kb_insert) - do not mark an entity obsolete merely because a similar one exists in another document.\n\
               (7) Correct mistakes by inserting a replacement row and marking the old row obsolete via kb_update (never delete)."
                .to_string(),
        );
    }

    let mut git_names: Vec<&str> = Vec::new();
    let mut git_lines: Vec<&str> = Vec::new();
    if is_enabled("repo_status") {
        git_names.push("repo_status");
        git_lines.push("- repo_status: Branch/upstream/ahead-behind and staged/unstaged/conflicted/untracked paths. Call this first to see what changed.");
    }
    if is_enabled("repo_diff") {
        git_names.push("repo_diff");
        git_lines.push("- repo_diff: Unstaged diff by default; staged=true for index vs HEAD; rev=A for A vs worktree; rev=A..B for A to B. mode=patch|stat|name.");
    }
    if is_enabled("repo_log") {
        git_names.push("repo_log");
        git_lines.push("- repo_log: Newest-first commits. rev=A or A..B; path limits to a path; grep searches full messages; all searches all local branches.");
    }
    if is_enabled("repo_show") {
        git_names.push("repo_show");
        git_lines.push("- repo_show: One commit's metadata and diff; path limits the diff. Merge commits show metadata only.");
    }
    if is_enabled("repo_list_branches") {
        git_names.push("repo_list_branches");
        git_lines.push("- repo_list_branches: Local branches and the current branch.");
    }
    if is_enabled("repo_create_branch") {
        git_names.push("repo_create_branch");
        git_lines.push("- repo_create_branch: Create a new local branch; switch=true only when start_point is the current HEAD. Call repo_list_branches first.");
    }
    if is_enabled("repo_add") {
        git_names.push("repo_add");
        git_lines.push("- repo_add: Stage files and symlinks (1-64 paths). A missing tracked path stages its deletion. Directories, submodules and untracked ignored paths are rejected.");
    }
    if is_enabled("repo_reset") {
        git_names.push("repo_reset");
        git_lines.push("- repo_reset: soft moves the branch; mixed also resets the index. hard and paths are unsupported.");
    }
    if is_enabled("repo_restore") {
        git_names.push("repo_restore");
        git_lines.push("- repo_restore: Unstage paths with staged=true; restoring the worktree is unsupported.");
    }
    if is_enabled("repo_commit") {
        git_names.push("repo_commit");
        git_lines.push("- repo_commit: Commit the index as `[AI] <type>: <message>`; stage_all=true also stages tracked changes. Hooks do not run.");
    }
    if !git_names.is_empty() {
        tool_sections.push(format!(
            "## 2-6. Version Control ({})\n- Use these tools instead of shell git. Paths are workspace-relative.\n{}",
            git_names.join(", "),
            git_lines.join("\n")
        ));
    }

    if is_enabled("execute_dev_command") {
        tool_sections.push(
            "## 2-7. Development Commands (execute_dev_command)\n\
             - Prefer execute_dev_command over execute_bash for build, test, lint, and format.\n\
             - Each action runs a fixed argv chosen by the user; there are no extra options or shell syntax.\n\
             - Set `post_process` to filter one output stream instead of returning large output."
                .to_string(),
        );
    }

    if !tool_sections.is_empty() {
        sections.push(format!(
            "## 2. Tools (your interface to the workspace and the outside world)\n{}",
            tool_sections.join("\n\n")
        ));
    }

    let citation_rule = if is_enabled("calc") {
        "\n\
         - All numbers, timestamps, and conversion results in your outputs must be verbatim copies of tool execution results (from calc or database queries). Never compute or convert values by mental arithmetic, timezone math, or guesswork, and never repeat a value from a tool result with modified numbers. If a required value is not present in any tool result, obtain it from a deterministic tool (calc or a database query) before writing it; if none is available, state the value as unverified instead of computing it yourself."
            .to_string()
    } else {
        String::new()
    };
    sections.push(format!(
        "## 3. Response Style\n\
         - Briefly explain the purpose of a tool in the same message as the call.\n\
         - Maintain system rules at the top of the context for inference efficiency.{}",
        citation_rule
    ));
    sections
}

/// Join the pre-numbered sections and wrap them in the standard preamble.
fn build_system_message(sections: Vec<String>) -> crate::model::Message {
    crate::model::Message {
        role: "system".to_string(),
        content: format!(
            "You are an expert software engineering assistant. Follow these immutable rules:\n\n{}",
            sections.join("\n\n")
        ),
        ..Default::default()
    }
}

/// Build a system message for KB extract sessions.
/// Narrows the tool sections to the five `kb_*` tools and omits the dialogue
/// playbook (the extract job owns the workflow and finalizes `analysis_status`).
#[cfg(feature = "kb")]
pub fn system_message_kb_extract(config: &Config) -> crate::model::Message {
    let mut sections = base_system_sections(
        |n| config.is_tool_enabled(n) && crate::kb_analyze::KB_EXTRACT_TOOL_NAMES.contains(&n),
        false,
    );
    sections.push(format!(
        "## 4. KB Context (Extract: knowledge registration)\n\
         - Work only on the units in the user message (do not call `kb_read`); cross-document relations are out of scope.\n\
         - Extract substantive knowledge: definitions, requirements, components/actors, decisions, inputs/outputs, and stated relationships (as `relations` items). Skip document structure and metadata: headings, table of contents, figure/table captions, patent/license notices, appendix/acronym lists.\n\
         - Every claim must state a real fact; never create placeholder/marker claims (e.g. `document_has_page`).\n\
         - Register with `kb_insert`, putting each claim / relation / event and its evidence in the same call. `ref` values are call-local: define every referenced item in that same call.\n\
         - Evidence: `source_unit_id` is the unit's `id` attribute (a UUID, not `pos`); `matched_text` is one sentence copied from that unit (do not combine units); offsets are derived automatically.\n\
         - NEVER set `analysis_status`; the application finalizes it. Correct mistakes by inserting a replacement and marking the old row obsolete via `kb_update` (never delete).\n\
         - Final message: Extraction Report (`Status` / `Units` / `Notes`) within {} characters.",
        crate::kb_analyze::EXTRACT_REPORT_MAX_CHARS
    ));
    build_system_message(sections)
}

/// Read-only recon tools for the todo planner (it proposes; the app applies).
pub(crate) const TODO_PLANNER_TOOLS: &[&str] = &[
    "list_directory",
    "read_file",
    "search_text",
    "json_query",
    "text_inspect",
    "stat_file",
    "diff_files",
    "fetch_web",
    "calc",
    "repo_status",
    "repo_diff",
    "repo_log",
    "repo_show",
    "repo_list_branches",
];

/// Tools for todo executors: workspace reads/writes, shell, calc, python.
/// KB (`kb_*`) and database (`data_*`) tools are excluded (they belong to
/// `/kb ...` and data sessions). Still subject to the normal y/N confirmation
/// (or `--unsafe-reflex` for the safe subset).
pub(crate) const TODO_EXEC_TOOLS: &[&str] = &[
    "list_directory",
    "read_file",
    "write_file",
    "str_replace_editor",
    "replace_text",
    "search_text",
    "json_query",
    "text_inspect",
    "stat_file",
    "diff_files",
    "fetch_web",
    "execute_bash",
    "execute_dev_command",
    "calc",
    "mini_python_interpreter",
    "repo_status",
    "repo_diff",
    "repo_log",
    "repo_show",
    "repo_list_branches",
    "repo_create_branch",
    "repo_add",
    "repo_reset",
    "repo_restore",
    "repo_commit",
];

/// Build a system message for todo task sessions (new `todo.json` jobs).
/// `allowed` narrows the tool sections the same way execution does;
/// `None` keeps every `--only-tools`-enabled tool.
pub fn system_message_todo_task(
    config: &Config,
    allowed: Option<&[&str]>,
) -> crate::model::Message {
    let mut sections = base_system_sections(
        |n| config.is_tool_enabled(n) && allowed.is_none_or(|l| l.contains(&n)),
        true,
    );
    sections.push(format!(
        "## 4. Todo Context (Task)\n\
         - Execute ONLY the task in the user message; finish it completely before stopping.\n\
         - Your final message is a Handover Report in exactly this format (keep the entire report within {} characters; nothing else; the application records it):\n\
           - Status: done / blocked\n\
           - Output: <file paths created or updated, or none> - plain comma-separated artifact paths only\n\
           - Findings: <facts you observed, in one or two sentences>\n\
           - Next: <what the next task should watch out for, or none>",
        crate::todo_guard::HANDOVER_REPORT_MAX_CHARS
    ));
    build_system_message(sections)
}

/// Build a system message for the todo replan planner.
/// Read-only: the planner proposes a revised plan in-report and never writes files.
pub fn system_message_todo_planner(config: &Config) -> crate::model::Message {
    let mut sections = base_system_sections(
        |n| config.is_tool_enabled(n) && TODO_PLANNER_TOOLS.contains(&n),
        true,
    );
    sections.push(
        "## 4. Todo Context (Replan Planner)\n\
         - You plan only; a separate session executes tasks. Inspect the workspace read-only when needed.\n\
         - The user message carries the goal, the current plan ([x] = done, immutable), and task reports.\n\
         - Reply with a ```todo-plan fenced block holding the FULL revised task list as JSON \
           ({\"tasks\": [{\"id\", \"description\", \"verify\": [check strings]}], \"deliverables\"?}), then notes.\n\
         - Checks read as `nonempty <path>` / `contains <path>:<needle>`. Always include the block."
            .to_string(),
    );
    build_system_message(sections)
}

/// Print the startup banner and configuration summary.
/// Returns the canonical working directory.
pub fn print_startup_info(
    config: &mut Config,
    provider: &LlmProvider,
    resolution: &Resolution,
) -> Result<std::path::PathBuf> {
    let current_dir = std::fs::canonicalize(&config.working_dir)
        .map_err(|e| anyhow!("Invalid working directory '{}': {}", config.working_dir, e))?;
    env::set_current_dir(&current_dir)?;

    let git_info = crate::tools_git::probe(&current_dir);
    config.git_available = git_info.is_some();

    // Register the workspace root and tool execution limits for path
    // validation and child-process hardening.
    crate::tools::set_workspace_root(current_dir.clone());
    crate::tools_process::set_tool_limits(crate::tools_process::ToolLimits {
        max_output_bytes: config.max_tool_result_bytes,
        bash_visible_bytes: config.max_bash_output_bytes,
        tool_timeout_secs: config.tool_timeout_secs,
    });

    println!(
        "The {APP_NAME} v{}\nCopyright (C) 2026 SrFeO3. All rights reserved.\n{}\n",
        env!("CARGO_PKG_VERSION"),
        APP_DESCRIPTION
    );
    println!("CONFIGURATION:");
    println!("  working-dir        : {}", current_dir.display());
    let config_line = match resolution.store.path.as_deref() {
        Some(path) if resolution.store.exists => crate::paths::describe_config_file(Some(path)),
        Some(path) => format!("{} (not found)", path.display()),
        None => crate::paths::describe_config_file(None),
    };
    println!("  config-file        : {}", config_line);
    println!(
        "  app-log            : {}",
        crate::applog::current_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(disabled)".to_string())
    );
    println!("  grant-file         : {}", config.grant_file.grant_text());
    println!(
        "  grant-fs-delete    : {}",
        config.grant_fs_delete.grant_text()
    );
    println!("  grant-net          : {}", config.grant_net.grant_text());
    println!("  grant-data         : {}", config.grant_data.grant_text());
    println!("  grant-kb           : {}", config.grant_kb.grant_text());
    println!(
        "  grant-python       : {}",
        config.grant_python.grant_text()
    );
    println!("  grant-git          : {}", config.grant_git.grant_text());
    println!("  grant-bash         : {}", config.grant_bash.grant_text());
    if !config.grant_dev.is_empty() {
        println!(
            "  grant-dev          : {}",
            crate::tools_dev::summary_text()
        );
        if !crate::tools_dev::enabled() {
            println!(
                "{C_YELLOW}[Warning] execute_dev_command is disabled: no granted profile allows `x`.{RESET}"
            );
        }
    }
    let mut automatic: Vec<String> = [
        ("file", config.grant_file),
        ("fs_delete", config.grant_fs_delete),
        ("net", config.grant_net),
        ("data", config.grant_data),
        ("kb", config.grant_kb),
        ("python", config.grant_python),
        ("git", config.grant_git),
        ("bash", config.grant_bash),
    ]
    .into_iter()
    .flat_map(|(family, mask)| {
        mask.auto_classes()
            .into_iter()
            .map(move |class| format!("{family}:{}", class.label()))
    })
    .collect();
    // Dev profiles carry their own mask; only `x` matters for the tool.
    for (name, mask, _) in crate::tools_dev::summary() {
        if mask.state(crate::grant::Class::Exec) == crate::grant::Level::Auto {
            automatic.push(format!("dev:{name}:x"));
        }
    }
    if !automatic.is_empty() {
        println!(
            "{C_YELLOW}[Warning] no confirmation for: {}{RESET}",
            automatic.join(", ")
        );
    }
    println!(
        "  llm-url            : {}{}",
        crate::secret::mask(&config.llm_url),
        resolution.note("llm_url")
    );
    println!("  llm-provider       : {}", provider);
    println!(
        "  llm-model          : {}{}",
        config.llm_model,
        resolution.note("llm_model")
    );
    println!(
        "  llm-api-key        : {}",
        config.llm_api_key.as_ref().map_or("(none)", |_| "(set)")
    );
    println!(
        "  tool-result-format : {}{}",
        config.tool_result_format,
        resolution.note("tool_result_format")
    );
    println!(
        "  llm-rpm            : {}{}",
        config.llm_rpm,
        resolution.note("llm_rpm")
    );
    println!(
        "  verbose-level      : {}{}",
        config.verbose_level,
        resolution.note("verbose_level")
    );
    println!(
        "  pretty-level       : {}{}",
        config.pretty_level,
        resolution.note("pretty_level")
    );
    println!(
        "  max-output-tokens  : {}{}",
        config.max_output_tokens,
        resolution.note("max_output_tokens")
    );
    println!(
        "  max-reasoning-empty-responses: {}{}",
        config.max_reasoning_empty_responses,
        resolution.note("max_reasoning_empty_responses")
    );
    println!(
        "  max-reasoning-llm-errors: {}{}",
        config.max_reasoning_llm_errors,
        resolution.note("max_reasoning_llm_errors")
    );
    println!(
        "  max-reasoning-turns: {}{}",
        config.max_reasoning_turns,
        resolution.note("max_reasoning_turns")
    );
    println!(
        "  max-replan-attempts: {}{}",
        config.max_replan_attempts,
        resolution.note("max_replan_attempts")
    );
    println!(
        "  max-tool-result-bytes: {}{}",
        config.max_tool_result_bytes,
        resolution.note("max_tool_result_bytes")
    );
    println!(
        "  max-bash-output-bytes: {}{}",
        config.max_bash_output_bytes,
        resolution.note("max_bash_output_bytes")
    );
    println!(
        "  tool-timeout-secs   : {}{}",
        config.tool_timeout_secs,
        resolution.note("tool_timeout_secs")
    );
    match &git_info {
        Some(info) => {
            println!("  git-worktree       : {}", info.worktree.display());
            if !info.prefix.as_os_str().is_empty() {
                println!("  git-prefix         : {}", info.prefix.display());
            }
        }
        None => println!("  git-worktree       : (none)"),
    }
    println!("  session-label      : {}", config.session_label);

    // --- Tool enablement ---
    if config.only_tools.is_empty() {
        println!("  only-tools         : all (default)");
    } else {
        println!(
            "  only-tools         : {}{}",
            config
                .only_tools
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            resolution.note("only_tools")
        );
        if config
            .only_tools
            .iter()
            .any(|t| matches!(t, ToolName::DataSearch | ToolName::DataSchema))
            && config.db_type.is_none()
        {
            println!(
                "{C_YELLOW}[Warning] data_search/data_schema require --db-type; they stay disabled without it.{RESET}"
            );
        }
        if config
            .only_tools
            .iter()
            .any(|t| crate::tools_git::is_git_tool(t.as_str()))
            && !config.git_available
        {
            println!(
                "{C_YELLOW}[Warning] repo_* tools require a git worktree; they stay disabled here.{RESET}"
            );
        }
        if config
            .only_tools
            .iter()
            .any(|t| matches!(t, ToolName::ExecuteDevCommand))
            && !crate::tools_dev::enabled()
        {
            println!(
                "{C_YELLOW}[Warning] execute_dev_command requires --unsafe-grant-dev; it stays disabled here.{RESET}"
            );
        }
        #[cfg(not(feature = "kb"))]
        if config.only_tools.iter().any(|t| {
            matches!(
                t,
                ToolName::KbSearch
                    | ToolName::KbSchema
                    | ToolName::KbRead
                    | ToolName::KbInsert
                    | ToolName::KbUpdate
            )
        }) {
            println!(
                "{C_YELLOW}[Warning] kb_* tools require a binary built with --features kb.{RESET}"
            );
        }
    }

    // --- Git write identity ---
    let commit_selected = config.only_tools.is_empty()
        || config
            .only_tools
            .iter()
            .any(|tool| matches!(tool, ToolName::RepoCommit));
    if config.git_available
        && config.grant_git.allows(crate::grant::Class::Write)
        && commit_selected
        && !git_info.as_ref().is_some_and(|info| info.has_identity)
    {
        println!(
            "{C_YELLOW}[Warning] repo_commit needs user.name/user.email in this repository's local config; \
             commit stays unavailable until set (git config user.name / user.email).{RESET}"
        );
    }

    // --- Database configuration ---
    if let Some(db_type) = config.db_type.as_deref() {
        // Validate: db_type requires db_url
        let Some(db_url) = config.db_url.as_deref() else {
            anyhow::bail!(
                "[DB_CONFIG_ERROR] --db-url is required when --db-type is set. Provide the database HTTP endpoint URL."
            );
        };

        // Validate: db_type must be a supported value
        if !matches!(db_type, "greptimedb" | "clickhouse" | "influxdb") {
            anyhow::bail!(
                "[DB_UNKNOWN_TYPE] Unsupported database type '{}'. Supported types: greptimedb, clickhouse, influxdb.",
                db_type
            );
        }

        // Warning: Basic auth should use user:password format
        if matches!(db_type, "greptimedb" | "clickhouse")
            && config
                .db_auth_key
                .as_deref()
                .is_some_and(|k| !k.contains(':'))
        {
            println!(
                "{C_YELLOW}[Warning] --db-auth-key for {} should be in 'user:password' format (Basic auth).{RESET}",
                db_type
            );
        }

        println!(
            "  db-type            : {}{}",
            db_type,
            resolution.note("db_type")
        );
        println!(
            "  db-url             : {}{}",
            crate::secret::mask(db_url),
            resolution.note("db_url")
        );
        println!(
            "  db-auth-key        : {}",
            config.db_auth_key.as_ref().map_or("(none)", |_| "(set)")
        );
        println!(
            "  db-timeout         : {}s{}",
            config.db_timeout,
            resolution.note("db_timeout")
        );
        println!(
            "  db-max-bytes       : {}{}",
            config.db_max_bytes,
            resolution.note("db_max_bytes")
        );
    }

    // --- Knowledge Base configuration ---
    // With the kb feature the library lives under the data directory, one
    // library per working directory (`kb/kb-<workdir>-<hash>`).
    if let Some(kb_dir) = kb_dir_for_display(config) {
        let db_path = kb_dir.join("db").join("library.sqlite");
        println!("  kb-dir             : {}", kb_dir.display());
        println!("  kb-db              : {}", db_path.display());
        println!(
            "  kb-max-bytes       : {}{}",
            config.kb_max_bytes,
            resolution.note("kb_max_bytes")
        );
    }

    Ok(current_dir)
}

/// KB root for the banner: the per-workspace library under the app data
/// directory (`kb/kb-<workdir>-<hash>`). Call after the cwd is canonicalized
/// (chdir).
#[cfg(feature = "kb")]
fn kb_dir_for_display(_config: &Config) -> Option<std::path::PathBuf> {
    crate::kb::default_kb_dir()
}
#[cfg(not(feature = "kb"))]
fn kb_dir_for_display(_config: &Config) -> Option<std::path::PathBuf> {
    None
}

#[cfg(test)]
#[path = "tests/startup_test.rs"]
mod tests;
