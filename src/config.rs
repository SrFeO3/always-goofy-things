//! `config.toml`: user defaults for options that have built-in defaults.
//!
//! Precedence is CLI > env > config > default; a value comes from the file
//! only when clap left it at its default. Secrets, dangerous options and
//! per-run options are rejected; unknown keys warn, invalid values fail fast.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::parser::ValueSource;
use clap::{ArgMatches, ValueEnum};
use toml_edit::{Array, DocumentMut, Item, Table, Value};

use crate::compat_provider::{LlmProvider, ProviderExtra};
use crate::compat_resilience::ToolResultFormat;
use crate::startup::{C_YELLOW, Config, RESET};
use crate::tools::ToolName;

/// Configurable option: TOML path (kebab-case) and its clap argument id.
pub(crate) struct KeySpec {
    pub(crate) toml: &'static str,
    pub(crate) arg: &'static str,
}

/// Every option the config file may set.
pub(crate) const KEYS: &[KeySpec] = &[
    KeySpec {
        toml: "llm.url",
        arg: "llm_url",
    },
    KeySpec {
        toml: "llm.model",
        arg: "llm_model",
    },
    KeySpec {
        toml: "llm.provider",
        arg: "provider",
    },
    KeySpec {
        toml: "llm.provider-extras",
        arg: "provider_extras",
    },
    KeySpec {
        toml: "llm.tool-result-format",
        arg: "tool_result_format",
    },
    KeySpec {
        toml: "ui.verbose-level",
        arg: "verbose_level",
    },
    KeySpec {
        toml: "ui.pretty-level",
        arg: "pretty_level",
    },
    KeySpec {
        toml: "limits.llm-rpm",
        arg: "llm_rpm",
    },
    KeySpec {
        toml: "limits.max-output-tokens",
        arg: "max_output_tokens",
    },
    KeySpec {
        toml: "limits.max-reasoning-turns",
        arg: "max_reasoning_turns",
    },
    KeySpec {
        toml: "limits.max-reasoning-empty-responses",
        arg: "max_reasoning_empty_responses",
    },
    KeySpec {
        toml: "limits.max-reasoning-llm-errors",
        arg: "max_reasoning_llm_errors",
    },
    KeySpec {
        toml: "limits.max-replan-attempts",
        arg: "max_replan_attempts",
    },
    KeySpec {
        toml: "limits.max-tool-result-bytes",
        arg: "max_tool_result_bytes",
    },
    KeySpec {
        toml: "limits.max-bash-output-bytes",
        arg: "max_bash_output_bytes",
    },
    KeySpec {
        toml: "limits.tool-timeout-secs",
        arg: "tool_timeout_secs",
    },
    KeySpec {
        toml: "tools.only-tools",
        arg: "only_tools",
    },
    KeySpec {
        toml: "db.type",
        arg: "db_type",
    },
    KeySpec {
        toml: "db.url",
        arg: "db_url",
    },
    KeySpec {
        toml: "db.timeout",
        arg: "db_timeout",
    },
    KeySpec {
        toml: "db.max-bytes",
        arg: "db_max_bytes",
    },
    KeySpec {
        toml: "kb.max-bytes",
        arg: "kb_max_bytes",
    },
];

/// Known tables and their allowed keys (for unknown-key warnings).
const TABLES: &[(&str, &[&str])] = &[
    (
        "llm",
        &[
            "url",
            "model",
            "provider",
            "provider-extras",
            "tool-result-format",
        ],
    ),
    ("ui", &["verbose-level", "pretty-level"]),
    (
        "limits",
        &[
            "llm-rpm",
            "max-output-tokens",
            "max-reasoning-turns",
            "max-reasoning-empty-responses",
            "max-reasoning-llm-errors",
            "max-replan-attempts",
            "max-tool-result-bytes",
            "max-bash-output-bytes",
            "tool-timeout-secs",
        ],
    ),
    ("tools", &["only-tools"]),
    ("db", &["type", "url", "timeout", "max-bytes"]),
    ("kb", &["max-bytes"]),
];

/// Where an effective value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Cli,
    Env,
    Config,
}

impl Origin {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Origin::Cli => "cli",
            Origin::Env => "env",
            Origin::Config => "config",
        }
    }
}

/// What the config layer knows about the file and the values it supplied.
#[derive(Debug)]
pub(crate) struct Store {
    /// `None` when config is disabled (`--no-config`).
    pub(crate) path: Option<PathBuf>,
    /// The file exists on disk.
    pub(crate) exists: bool,
    doc: DocumentMut,
}

impl Store {
    /// Load the config file. A missing default file is fine (built-in
    /// defaults); a missing explicit path is warned about.
    pub(crate) fn open(path: Option<PathBuf>, explicit: bool) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self {
                path: None,
                exists: false,
                doc: DocumentMut::new(),
            });
        };

        if !path.exists() {
            if explicit {
                eprintln!(
                    "{C_YELLOW}[CONFIG_WARN] Config file not found: {} (continuing with built-in defaults){RESET}",
                    path.display()
                );
            }
            return Ok(Self {
                path: Some(path),
                exists: false,
                doc: DocumentMut::new(),
            });
        }

        let bytes = std::fs::read(&path)
            .with_context(|| format!("[CONFIG_ERROR] Failed to read {}", path.display()))?;
        let text = decode(&bytes, &path)?;
        let doc = parse(&text, &path)?;
        validate(&doc)?;

        Ok(Self {
            path: Some(path),
            exists: true,
            doc,
        })
    }

    /// Re-read the file from disk (used by `/config reset`).
    pub(crate) fn reload(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            bail!("[CONFIG_ERROR] Config is disabled (--no-config).");
        };
        if !path.exists() {
            self.doc = DocumentMut::new();
            self.exists = false;
            return Ok(());
        }
        let bytes = std::fs::read(&path)
            .with_context(|| format!("[CONFIG_ERROR] Failed to read {}", path.display()))?;
        let text = decode(&bytes, &path)?;
        self.doc = parse(&text, &path)?;
        validate(&self.doc)?;
        self.exists = true;
        Ok(())
    }

    /// Persist one setting, creating the file if needed.
    pub(crate) fn save(&mut self, key: &str, raw: &str) -> Result<()> {
        if self.path.is_none() {
            bail!("[CONFIG_ERROR] Config is disabled (--no-config); cannot save.");
        }
        let item = parse_value(key, raw)?;
        set_path(&mut self.doc, key, item)?;
        self.write()
    }

    /// Remove one setting from the file.
    pub(crate) fn unset(&mut self, key: &str) -> Result<()> {
        if self.path.is_none() {
            bail!("[CONFIG_ERROR] Config is disabled (--no-config); cannot save.");
        }
        if !remove_path(&mut self.doc, key) {
            bail!("[CONFIG_ERROR] Key '{key}' is not present in the config file.");
        }
        self.write()
    }

    /// Atomic write-through: temp file in the target directory, then rename.
    /// Symlinks are followed, so chezmoi/stow-managed files stay in place.
    fn write(&mut self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            bail!("[CONFIG_ERROR] Config is disabled (--no-config); cannot save.");
        };
        crate::paths::ensure_parent(&path)?;
        let target = if path.exists() {
            std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone())
        } else {
            path
        };
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp = target.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));

        std::fs::write(&tmp, self.doc.to_string())
            .with_context(|| format!("[CONFIG_ERROR] Failed to write {}", tmp.display()))?;
        crate::paths::set_mode(&tmp, 0o644)?;
        std::fs::rename(&tmp, &target).with_context(|| {
            format!(
                "[CONFIG_ERROR] Failed to replace {} with {}",
                target.display(),
                tmp.display()
            )
        })?;
        self.exists = true;
        Ok(())
    }
}

/// Apply every value present in the file (used by `/config reset`).
pub(crate) fn apply_all(config: &mut Config, store: &Store) -> Result<Vec<&'static str>> {
    let mut applied = Vec::new();
    for spec in KEYS {
        let Some(item) = lookup(&store.doc, spec.toml) else {
            continue;
        };
        set_field(config, spec.toml, item)?;
        applied.push(spec.arg);
    }
    Ok(applied)
}

/// Built-in defaults plus the environment (no config file, no CLI).
pub(crate) fn defaults() -> Result<Config> {
    use clap::Parser;
    Config::try_parse_from(["always-goofy-things"]).map_err(|e| anyhow!(e.to_string()))
}

/// Apply config-file values for every option the CLI did not set.
/// Returns the clap argument ids that were supplied by the file.
pub(crate) fn apply(
    config: &mut Config,
    store: &Store,
    matches: &ArgMatches,
) -> Result<Vec<&'static str>> {
    let mut applied = Vec::new();
    for spec in KEYS {
        if !should_apply(matches, spec.arg) {
            continue;
        }
        let Some(item) = lookup(&store.doc, spec.toml) else {
            continue;
        };
        set_field(config, spec.toml, item)?;
        applied.push(spec.arg);
    }
    Ok(applied)
}

/// Whether clap left this option at its built-in default.
fn should_apply(matches: &ArgMatches, arg: &str) -> bool {
    matches!(
        matches.value_source(arg),
        None | Some(ValueSource::DefaultValue)
    )
}

fn set_field(config: &mut Config, key: &str, item: &Item) -> Result<()> {
    match key {
        "llm.url" => config.llm_url = string(item, key)?.to_string(),
        "llm.model" => config.llm_model = string(item, key)?.to_string(),
        "llm.provider" => config.provider = Some(value_enum::<LlmProvider>(item, key)?),
        "llm.provider-extras" => {
            config.provider_extras = strings(item, key)?
                .iter()
                .map(|s| value_enum_str::<ProviderExtra>(s, key))
                .collect::<Result<Vec<_>>>()?;
        }
        "llm.tool-result-format" => {
            config.tool_result_format = value_enum::<ToolResultFormat>(item, key)?;
        }
        "ui.verbose-level" => {
            let v = u8_value(item, key)?;
            if v > 4 {
                bail!("[CONFIG_ERROR] {key}: must be 0-4, got {v}");
            }
            config.verbose_level = v;
        }
        "ui.pretty-level" => {
            let v = u8_value(item, key)?;
            if v > 1 {
                bail!("[CONFIG_ERROR] {key}: must be 0-1, got {v}");
            }
            config.pretty_level = v;
        }
        "limits.llm-rpm" => config.llm_rpm = u32_value(item, key)?,
        "limits.max-output-tokens" => {
            let v = u32_value(item, key)?;
            if v == 0 {
                bail!("[CONFIG_ERROR] {key}: must be > 0");
            }
            config.max_output_tokens = v;
        }
        "limits.max-reasoning-turns" => config.max_reasoning_turns = u32_value(item, key)?,
        "limits.max-reasoning-empty-responses" => {
            config.max_reasoning_empty_responses = u32_value(item, key)?
        }
        "limits.max-reasoning-llm-errors" => {
            config.max_reasoning_llm_errors = u32_value(item, key)?
        }
        "limits.max-replan-attempts" => config.max_replan_attempts = u32_value(item, key)?,
        "limits.max-tool-result-bytes" => config.max_tool_result_bytes = usize_value(item, key)?,
        "limits.max-bash-output-bytes" => config.max_bash_output_bytes = usize_value(item, key)?,
        "limits.tool-timeout-secs" => config.tool_timeout_secs = u64_value(item, key)?,
        "tools.only-tools" => {
            config.only_tools = strings(item, key)?
                .iter()
                .map(|s| value_enum_str::<ToolName>(s, key))
                .collect::<Result<Vec<_>>>()?;
        }
        "db.type" => config.db_type = Some(string(item, key)?.to_string()),
        "db.url" => config.db_url = Some(string(item, key)?.to_string()),
        "db.timeout" => config.db_timeout = u64_value(item, key)?,
        "db.max-bytes" => config.db_max_bytes = usize_value(item, key)?,
        "kb.max-bytes" => config.kb_max_bytes = usize_value(item, key)?,
        other => bail!("[CONFIG_ERROR] Unsupported config key '{other}'"),
    }
    Ok(())
}

/// Canonical TOML key for a user-typed key (accepts the `/config` aliases).
pub(crate) fn canonical_key(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase().replace('_', "-");
    if lowered.contains('.') {
        return lowered;
    }
    match lowered.as_str() {
        "v" | "verbose" | "verbose-level" => "ui.verbose-level",
        "p" | "pretty" | "pretty-level" => "ui.pretty-level",
        "r" | "rpm" | "llm-rpm" => "limits.llm-rpm",
        "t" | "output-tokens" | "max-output-tokens" => "limits.max-output-tokens",
        "e" | "reasoning-empty-responses" | "max-reasoning-empty-responses" => {
            "limits.max-reasoning-empty-responses"
        }
        "le" | "max-reasoning-llm-errors" => "limits.max-reasoning-llm-errors",
        "max-reasoning-turns" => "limits.max-reasoning-turns",
        "max-replan-attempts" => "limits.max-replan-attempts",
        "max-tool-result-bytes" => "limits.max-tool-result-bytes",
        "max-bash-output-bytes" => "limits.max-bash-output-bytes",
        "tool-timeout-secs" => "limits.tool-timeout-secs",
        "model" | "llm-model" => "llm.model",
        "llm-url" => "llm.url",
        "provider" | "llm-provider" => "llm.provider",
        "provider-extras" => "llm.provider-extras",
        "tool-result-format" => "llm.tool-result-format",
        "only-tools" => "tools.only-tools",
        "db-type" => "db.type",
        "db-url" => "db.url",
        "db-timeout" => "db.timeout",
        "db-max-bytes" => "db.max-bytes",
        "kb-max-bytes" => "kb.max-bytes",
        other => other,
    }
    .to_string()
}

/// Whether `key` (already canonical) may be persisted via `/config save`.
pub(crate) fn is_configurable(key: &str) -> bool {
    KEYS.iter().any(|spec| spec.toml == key)
}

/// Serialize a raw string into a TOML item, validating its type and range.
fn parse_value(key: &str, raw: &str) -> Result<Item> {
    let raw = raw.trim();
    let bad = |what: &str| anyhow!("[CONFIG_ERROR] {key}: {what}");

    let value = match key {
        "llm.url" | "llm.model" | "db.type" | "db.url" => Value::from(raw),
        "llm.provider" => {
            value_enum_str::<LlmProvider>(raw, key)?;
            Value::from(raw)
        }
        "llm.tool-result-format" => {
            value_enum_str::<ToolResultFormat>(raw, key)?;
            Value::from(raw)
        }
        "llm.provider-extras" => {
            let mut array = Array::new();
            for part in split_list(raw) {
                value_enum_str::<ProviderExtra>(&part, key)?;
                array.push(part);
            }
            Value::Array(array)
        }
        "tools.only-tools" => {
            let mut array = Array::new();
            for part in split_list(raw) {
                value_enum_str::<ToolName>(&part, key)?;
                array.push(part);
            }
            Value::Array(array)
        }
        "ui.verbose-level" => {
            let v: u8 = raw.parse().map_err(|_| bad("expected an integer 0-4"))?;
            if v > 4 {
                return Err(bad("must be 0-4"));
            }
            Value::from(v as i64)
        }
        "ui.pretty-level" => {
            let v: u8 = raw.parse().map_err(|_| bad("expected an integer 0-1"))?;
            if v > 1 {
                return Err(bad("must be 0-1"));
            }
            Value::from(v as i64)
        }
        "limits.llm-rpm"
        | "limits.max-reasoning-turns"
        | "limits.max-reasoning-empty-responses"
        | "limits.max-reasoning-llm-errors"
        | "limits.max-replan-attempts"
        | "limits.max-output-tokens" => {
            let v: i64 = raw.parse().map_err(|_| bad("expected an integer"))?;
            if v < 0 {
                return Err(bad("must not be negative"));
            }
            if key == "limits.max-output-tokens" && v == 0 {
                return Err(bad("must be > 0"));
            }
            Value::from(v)
        }
        "limits.max-tool-result-bytes"
        | "limits.max-bash-output-bytes"
        | "db.max-bytes"
        | "kb.max-bytes"
        | "limits.tool-timeout-secs"
        | "db.timeout" => {
            let v: i64 = raw.parse().map_err(|_| bad("expected an integer"))?;
            if v < 0 {
                return Err(bad("must not be negative"));
            }
            Value::from(v)
        }
        other => bail!("[CONFIG_ERROR] Unknown config key '{other}'"),
    };
    Ok(Item::Value(value))
}

fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// TOML plumbing
// ---------------------------------------------------------------------------

fn decode(bytes: &[u8], path: &Path) -> Result<String> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8(bytes.to_vec())
        .map_err(|e| anyhow!("[CONFIG_ERROR] {} is not valid UTF-8: {e}", path.display()))
}

fn parse(text: &str, path: &Path) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|e| anyhow!("[CONFIG_ERROR] Failed to parse {}: {e}", path.display()))
}

/// Structural checks: schema version, forbidden keys, URL credentials,
/// unknown keys and tables.
fn validate(doc: &DocumentMut) -> Result<()> {
    if let Some(item) = doc.get("schema_version") {
        let version = item
            .as_integer()
            .ok_or_else(|| anyhow!("[CONFIG_ERROR] schema_version must be an integer"))?;
        if version != 1 {
            bail!("[CONFIG_ERROR] Unsupported schema_version {version} (this build supports 1)");
        }
    }

    for key in KEYS {
        if key.toml == "llm.url" || key.toml == "db.url" {
            if let Some(value) = lookup(doc, key.toml).and_then(Item::as_str) {
                if crate::secret::url_has_userinfo(value) {
                    bail!(
                        "[CONFIG_ERROR] {} must not contain credentials (userinfo); supply them \
                         through the environment instead",
                        key.toml
                    );
                }
            }
        }
    }

    let mut paths = Vec::new();
    collect_paths(doc.as_table(), "", &mut paths);
    for path in &paths {
        if let Some(reason) = forbidden_reason(path) {
            bail!("[CONFIG_ERROR] '{path}' is not allowed in the config file: {reason}");
        }
    }

    for (key, value) in doc.iter() {
        if key == "schema_version" || key == "dev_commands" {
            continue;
        }
        let Some((_, allowed)) = TABLES.iter().find(|(name, _)| *name == key) else {
            if matches!(key, "autonomy" | "unsafe-grant" | "grant") {
                bail!(
                    "[CONFIG_ERROR] '[{key}]' is not allowed in the config file: capability masks \
                     are CLI/runtime only"
                );
            }
            eprintln!(
                "{C_YELLOW}[CONFIG_WARN] Unknown config table '[{key}]'{} (ignored){RESET}",
                if value.is_table() {
                    ""
                } else {
                    " (expected a table)"
                }
            );
            continue;
        };
        let Some(table) = value.as_table_like() else {
            eprintln!("{C_YELLOW}[CONFIG_WARN] '{key}' must be a table (ignored){RESET}");
            continue;
        };
        for (name, _) in table.iter() {
            if !allowed.contains(&name) {
                eprintln!(
                    "{C_YELLOW}[CONFIG_WARN] Unknown config key '{key}.{name}' (ignored){RESET}"
                );
            }
        }
    }

    Ok(())
}

fn collect_paths(table: &Table, prefix: &str, out: &mut Vec<String>) {
    for (key, item) in table.iter() {
        let path = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        };
        match item {
            Item::Table(child) => collect_paths(child, &path, out),
            Item::Value(Value::InlineTable(child)) => {
                for (name, _) in child.iter() {
                    out.push(format!("{path}.{name}"));
                }
            }
            _ => out.push(path),
        }
    }
}

fn forbidden_reason(path: &str) -> Option<&'static str> {
    let key = path.rsplit('.').next().unwrap_or(path).replace('_', "-");
    match key.as_str() {
        "api-key" | "auth-key" | "api-token" | "token" | "password" | "secret" => Some(
            "secrets must not be stored in the config file; use the environment or the \
             interactive prompt",
        ),
        "unsafe-reflex"
        | "db-unsafe-reflex"
        | "mini-python-auto-confirm"
        | "kb-auto-confirm"
        | "git-auto-confirm"
        | "auto-confirm"
        | "allow-unsafe-dev"
        | "grant-general"
        | "grant-data"
        | "grant-kb"
        | "grant-python"
        | "grant-git"
        | "grant-bash"
        | "grant-dev" => {
            Some("dangerous options cannot be enabled from the config file; pass the CLI flag")
        }
        _ => None,
    }
}

fn lookup<'a>(doc: &'a DocumentMut, key: &str) -> Option<&'a Item> {
    let mut current: &Item = doc.as_item();
    for segment in key.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

fn set_path(doc: &mut DocumentMut, key: &str, value: Item) -> Result<()> {
    let segments: Vec<&str> = key.split('.').collect();
    let (last, parents) = segments
        .split_last()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] Empty config key"))?;

    let mut table = doc.as_table_mut();
    for segment in parents {
        if table.get(segment).is_none() {
            table.insert(segment, Item::Table(Table::new()));
        }
        table = table
            .get_mut(segment)
            .and_then(Item::as_table_mut)
            .ok_or_else(|| {
                anyhow!(
                    "[CONFIG_ERROR] '{key}' conflicts with a non-table value in the config file"
                )
            })?;
    }
    table.insert(last, value);
    Ok(())
}

fn remove_path(doc: &mut DocumentMut, key: &str) -> bool {
    let segments: Vec<&str> = key.split('.').collect();
    remove_in(doc.as_table_mut(), &segments)
}

/// Remove `segments` from `table`, pruning tables left empty so the file keeps
/// no residue after `/config unset`.
fn remove_in(table: &mut Table, segments: &[&str]) -> bool {
    match segments {
        [] => false,
        [last] => table.remove(last).is_some(),
        [head, rest @ ..] => {
            let Some(child) = table.get_mut(head).and_then(Item::as_table_mut) else {
                return false;
            };
            let removed = remove_in(child, rest);
            let empty = child.is_empty();
            if removed && empty {
                table.remove(head);
            }
            removed
        }
    }
}

// ---------------------------------------------------------------------------
// Typed accessors
// ---------------------------------------------------------------------------

fn string<'a>(item: &'a Item, key: &str) -> Result<&'a str> {
    item.as_str()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected a string"))
}

fn strings(item: &Item, key: &str) -> Result<Vec<String>> {
    let array = item
        .as_array()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected an array of strings"))?;
    array
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected an array of strings"))
        })
        .collect()
}

fn u8_value(item: &Item, key: &str) -> Result<u8> {
    let v = item
        .as_integer()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected an integer"))?;
    u8::try_from(v).map_err(|_| anyhow!("[CONFIG_ERROR] {key}: value out of range"))
}

fn u32_value(item: &Item, key: &str) -> Result<u32> {
    let v = item
        .as_integer()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected an integer"))?;
    u32::try_from(v).map_err(|_| anyhow!("[CONFIG_ERROR] {key}: must be 0 or greater"))
}

fn u64_value(item: &Item, key: &str) -> Result<u64> {
    let v = item
        .as_integer()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected an integer"))?;
    u64::try_from(v).map_err(|_| anyhow!("[CONFIG_ERROR] {key}: must be 0 or greater"))
}

fn usize_value(item: &Item, key: &str) -> Result<usize> {
    let v = item
        .as_integer()
        .ok_or_else(|| anyhow!("[CONFIG_ERROR] {key}: expected an integer"))?;
    usize::try_from(v).map_err(|_| anyhow!("[CONFIG_ERROR] {key}: must be 0 or greater"))
}

fn value_enum<T: ValueEnum>(item: &Item, key: &str) -> Result<T> {
    value_enum_str(string(item, key)?, key)
}

fn value_enum_str<T: ValueEnum>(raw: &str, key: &str) -> Result<T> {
    T::from_str(raw, true).map_err(|_| anyhow!("[CONFIG_ERROR] {key}: unknown value '{raw}'"))
}

/// Validate one selected `[dev_commands.<profile>]` table (spec §3.6).
/// Built-in names are reserved; their config entries are ignored with a
/// warning. Unselected profiles are never validated.
pub(crate) fn validate_dev_profile(store: &Store, profile: &str) -> Result<()> {
    const MAX_ACTIONS: usize = 32;
    const MAX_ARGV: usize = 64;
    const MAX_ARG_BYTES: usize = 256;

    let path = format!("dev_commands.{profile}");
    let Some(item) = lookup(&store.doc, &path) else {
        if crate::tools_dev::BUILTIN_PROFILES.contains(&profile) {
            return Ok(());
        }
        let available: Vec<String> = lookup(&store.doc, "dev_commands")
            .and_then(Item::as_table_like)
            .map(|table| table.iter().map(|(name, _)| name.to_string()).collect())
            .unwrap_or_default();
        let available = if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        };
        bail!("[DEV_CONFIG_ERROR] profile '{profile}' is not defined (available: {available})");
    };

    if crate::tools_dev::BUILTIN_PROFILES.contains(&profile) {
        return Ok(());
    }

    let table = item.as_table_like().ok_or_else(|| {
        anyhow!("[DEV_CONFIG_ERROR] dev_commands.{profile} must be a table of actions")
    })?;
    if table.len() > MAX_ACTIONS {
        bail!("[DEV_CONFIG_ERROR] profile '{profile}' has more than {MAX_ACTIONS} actions");
    }

    for (action, argv) in table.iter() {
        if !valid_action_name(action) {
            bail!("[DEV_CONFIG_ERROR] invalid action name '{action}' in profile '{profile}'");
        }
        let array = argv.as_array().ok_or_else(|| {
            anyhow!("[DEV_CONFIG_ERROR] {profile}.{action}: expected an argv array of strings")
        })?;
        if array.is_empty() || array.len() > MAX_ARGV {
            bail!("[DEV_CONFIG_ERROR] {profile}.{action}: argv must have 1-{MAX_ARGV} elements");
        }
        let mut targets = 0;
        for element in array {
            let element = element.as_str().ok_or_else(|| {
                anyhow!("[DEV_CONFIG_ERROR] {profile}.{action}: argv elements must be strings")
            })?;
            if element.len() > MAX_ARG_BYTES {
                bail!(
                    "[DEV_CONFIG_ERROR] {profile}.{action}: argv element exceeds {MAX_ARG_BYTES} bytes"
                );
            }
            if element.contains("{target}") {
                if element != "{target}" {
                    bail!(
                        "[DEV_CONFIG_ERROR] {profile}.{action}: '{{target}}' must be a whole argv element"
                    );
                }
                targets += 1;
            }
        }
        if targets > 1 {
            bail!("[DEV_CONFIG_ERROR] {profile}.{action}: '{{target}}' may appear at most once");
        }
    }
    Ok(())
}

/// Warn once for config-defined profiles whose names are reserved for the
/// built-in presets (they are ignored, matching the spec).
pub(crate) fn warn_reserved_dev_profiles(store: &Store) {
    let Some(table) = lookup(&store.doc, "dev_commands").and_then(Item::as_table_like) else {
        return;
    };
    for (name, _) in table.iter() {
        if crate::tools_dev::BUILTIN_PROFILES.contains(&name) {
            eprintln!(
                "{C_YELLOW}[Warning] [dev_commands.{name}] is ignored: the name is reserved for the built-in profile{RESET}"
            );
        }
    }
}

/// Raw action list of one selected profile as `(action, argv)` in file order.
/// Returns `None` when the profile is not defined.
pub(crate) fn dev_profile_actions(
    store: &Store,
    profile: &str,
) -> Option<Vec<(String, Vec<String>)>> {
    let path = format!("dev_commands.{profile}");
    let table = lookup(&store.doc, &path)?.as_table_like()?;
    Some(
        table
            .iter()
            .filter_map(|(action, argv)| {
                let argv = argv
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                Some((action.to_string(), argv))
            })
            .collect(),
    )
}

fn valid_action_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let first_ok = matches!(bytes.next(), Some(b) if b.is_ascii_lowercase());
    first_ok
        && name.len() <= 32
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
#[path = "tests/config_test.rs"]
mod tests;
