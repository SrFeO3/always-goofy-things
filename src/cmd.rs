//! Slash command dispatching and processing.
//!
//! Provides direct control over the LLM loop's conversation context
//! and session configuration via user-input commands.
//!
//! # Supported Commands
//!
//! - `/help`, `/h`: Display help text.
//! - `/rewind <turn>`: Roll back conversation history to a specific turn.
//! - `/history [-a]`: Show a summary of the conversation history.
//! - `/model [name]`: Switch the active LLM on the fly.
//! - `/config [k] [v]`: Show or change app configuration (no arg: list all, -s/--short for aliases)
//!   Subcommands: `save <k> [<v>]`, `unset <k>`, `reset`, `path`.
//! - `/restore [label]`: Restore the previous session, optionally for a specific label.
//! - `/stats`: Show LLM resource usage (per-model and session totals).
//! - `/kb add|list|delete|sync|backup|restore`: Knowledge Base commands (kb feature).
//! - `/exit`, `/quit`, `exit`, `quit`: Exit the application.

use std::collections::BTreeMap;
use std::io::{self, Write};

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;

use crate::config::{self, Origin};
use crate::llm_stats::{Metrics, ModelTotals, fmt_ms};
use crate::model::{Message, Session, Settings};
use crate::startup::{C_DIM_GRAY, C_DIM_GREEN, C_GREEN, C_MAGENTA, C_RED, C_YELLOW, Config, RESET};

/// A parsed long-job request. Pure data; the caller (`main`) executes it
/// so parsing stays synchronous and unit-testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JobRequest {
    TodoInit {
        path: String,
    },
    TodoRun {
        plan: String,
        mode: crate::todo_job::TodoMode,
        dry_run: bool,
        status: bool,
        reset: bool,
        max_retries: u32,
        note: String,
        replan_scope: crate::todo_job::ReplanScope,
    },
    TodoClean {
        all: bool,
    },
    KbExtract {
        source: Option<String>,
        chunk_bytes: Option<usize>,
        chunk_units: Option<usize>,
        dry_run: bool,
        status: bool,
        max_retries: u32,
        redo: bool,
        handover_auto: bool,
    },
    KbAnalyze {
        goal: String,
        sources: Vec<String>,
        max_retries: u32,
        note: String,
        reset: bool,
    },
}

/// Quote-aware splitter (`"a b" c` -> `["a b", "c"]`).
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = false;
    let mut in_word = false;
    for c in s.chars() {
        match c {
            '"' => {
                quote = !quote;
                in_word = true;
            }
            c if c.is_whitespace() && !quote => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            _ => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// Take a flag value (`--note x`); missing value is an error naming usage.
fn take_value(args: &[String], i: &mut usize, flag: &str, usage: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{} needs a value. {}", flag, usage))
}

/// Parse `/job ...` and the long-job `/kb ...` forms. `None` = not a
/// job command (fall through to the interactive dispatcher).
pub(crate) fn parse_job_request(input: &str) -> Option<Result<JobRequest, String>> {
    let tokens = split_args(input.trim());
    let (cmd, rest) = match tokens.split_first() {
        Some((first, rest)) if first == "/job" => ("job", rest),
        Some((first, rest)) if first == "/kb" => ("kb", rest),
        _ => return None,
    };
    if cmd == "kb" {
        match rest.first() {
            Some(s) if s == "extract" || s == "analyze" => {}
            // Short forms (/kb list, ...) stay with the interactive dispatcher.
            _ => return None,
        }
    }
    Some(parse_job_tokens(cmd, rest))
}

fn parse_job_tokens(cmd: &str, rest: &[String]) -> Result<JobRequest, String> {
    if cmd == "job" {
        let (sub, args) = match rest.split_first() {
            Some((s, a)) => (s.as_str(), a),
            None => return Err(
                "Usage: /job init <path> | run <todo.json> [--mode static|replan] | clean [--all]"
                    .to_string(),
            ),
        };
        return match sub {
            "init" => {
                let path = args
                    .first()
                    .cloned()
                    .ok_or("Usage: /job init <path>".to_string())?;
                Ok(JobRequest::TodoInit { path })
            }
            "run" => {
                let plan = args.first().cloned().ok_or(
                    "Usage: /job run <todo.json> [--mode static|replan] [--dry-run] [--status] [--reset] [--replan-scope auto|ask|deny] [--note \"...\"]".to_string(),
                )?;
                let mut mode = crate::todo_job::TodoMode::Static;
                let (mut dry_run, mut status) = (false, false);
                let mut reset = false;
                let mut max_retries = 1u32;
                let mut note = String::new();
                let mut replan_scope = crate::todo_job::ReplanScope::Ask;
                let mut i = 1;
                while i < args.len() {
                    match args[i].as_str() {
                        "--reset" => reset = true,
                        "--mode" => {
                            match take_value(args, &mut i, "--mode", "static|replan")?.as_str() {
                                "static" => mode = crate::todo_job::TodoMode::Static,
                                "replan" => mode = crate::todo_job::TodoMode::Replan,
                                other => {
                                    return Err(format!(
                                        "--mode must be static|replan, got {:?}",
                                        other
                                    ));
                                }
                            }
                        }
                        "--dry-run" => dry_run = true,
                        "--status" => status = true,
                        "--max-retries" => {
                            max_retries =
                                take_value(args, &mut i, "--max-retries", "N")?
                                    .parse()
                                    .map_err(|_| "--max-retries needs an integer".to_string())?;
                        }
                        "--note" => note = take_value(args, &mut i, "--note", "\"...\"")?,
                        "--replan-scope" => {
                            replan_scope = crate::todo_job::ReplanScope::parse(&take_value(
                                args,
                                &mut i,
                                "--replan-scope",
                                "auto|ask|deny",
                            )?)
                            .map_err(|e| e.to_string())?;
                        }
                        other => return Err(format!("Unknown /job run flag {:?}", other)),
                    }
                    i += 1;
                }
                Ok(JobRequest::TodoRun {
                    plan,
                    mode,
                    dry_run,
                    status,
                    reset,
                    max_retries,
                    note,
                    replan_scope,
                })
            }
            "clean" => {
                let mut all = false;
                for a in args {
                    match a.as_str() {
                        "--all" => all = true,
                        other => {
                            return Err(format!(
                                "Unknown /job clean flag {:?} (want --all)",
                                other
                            ));
                        }
                    }
                }
                Ok(JobRequest::TodoClean { all })
            }
            other => Err(format!(
                "Unknown /job subcommand {:?} (want init|run|clean)",
                other
            )),
        };
    }
    // /kb long jobs; short forms were filtered by the caller.
    let (sub, args) = match rest.split_first() {
        Some((s, a)) => (s.as_str(), a),
        None => return Err("Usage: /kb extract [<source>] [flags]".to_string()),
    };
    match sub {
        "extract" => {
            let mut source: Option<String> = None;
            let mut chunk_bytes: Option<usize> = None;
            let mut chunk_units: Option<usize> = None;
            let (mut dry_run, mut status) = (false, false);
            let mut max_retries = 1u32;
            let (mut redo, mut handover_auto) = (false, false);
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with("--") {
                    match a {
                        "--dry-run" => dry_run = true,
                        "--status" => status = true,
                        "--redo" => redo = true,
                        "--chunk-bytes" => {
                            chunk_bytes = Some(
                                take_value(args, &mut i, "--chunk-bytes", "N")?
                                    .parse()
                                    .map_err(|_| "--chunk-bytes needs an integer".to_string())?,
                            );
                        }
                        "--chunk-units" => {
                            chunk_units = Some(
                                take_value(args, &mut i, "--chunk-units", "N")?
                                    .parse()
                                    .map_err(|_| "--chunk-units needs an integer".to_string())?,
                            );
                        }
                        "--max-retries" => {
                            max_retries =
                                take_value(args, &mut i, "--max-retries", "N")?
                                    .parse()
                                    .map_err(|_| "--max-retries needs an integer".to_string())?;
                        }
                        "--handover" => {
                            match take_value(args, &mut i, "--handover", "off|auto")?.as_str() {
                                "off" => handover_auto = false,
                                "auto" => handover_auto = true,
                                other => {
                                    return Err(format!(
                                        "--handover must be off|auto, got {:?}",
                                        other
                                    ));
                                }
                            }
                        }
                        other => return Err(format!("Unknown /kb extract flag {:?}", other)),
                    }
                } else if source.is_none() {
                    source = Some(args[i].clone());
                } else {
                    return Err("Usage: /kb extract [<source>] [--chunk-bytes N] [--chunk-units N] [--dry-run] [--status] [--max-retries N] [--redo] [--handover off|auto]".to_string());
                }
                i += 1;
            }
            Ok(JobRequest::KbExtract {
                source,
                chunk_bytes,
                chunk_units,
                dry_run,
                status,
                max_retries,
                redo,
                handover_auto,
            })
        }
        "analyze" => {
            let goal = args.first().cloned().ok_or(
                "Usage: /kb analyze \"<goal>\" [--sources ...] [--max-retries N] [--note \"...\"] [--reset]".to_string(),
            )?;
            if goal.starts_with("--") {
                return Err("Usage: /kb analyze \"<goal>\" [--sources ...] [--max-retries N] [--note \"...\"] [--reset]".to_string());
            }
            let mut sources = Vec::new();
            let mut max_retries = 1u32;
            let mut note = String::new();
            let mut reset = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--sources" => {
                        i += 1;
                        while i < args.len() && !args[i].starts_with("--") {
                            sources.push(args[i].clone());
                            i += 1;
                        }
                        continue;
                    }
                    "--max-retries" => {
                        max_retries = take_value(args, &mut i, "--max-retries", "N")?
                            .parse()
                            .map_err(|_| "--max-retries needs an integer".to_string())?;
                    }
                    "--note" => note = take_value(args, &mut i, "--note", "\"...\"")?,
                    "--reset" => reset = true,
                    other => return Err(format!("Unknown /kb analyze flag {:?}", other)),
                }
                i += 1;
            }
            Ok(JobRequest::KbAnalyze {
                goal,
                sources,
                max_retries,
                note,
                reset,
            })
        }
        _ => Err("Unknown /kb long-job subcommand (want extract|analyze)".to_string()),
    }
}

/// Outcome of handling a slash command. The caller still owns the amended
/// turn counter for `RewoundTo` / `RestoredTo`; `Settings`/`Session` mutations
/// happen in-place inside this module so no value is echoed back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCmdResult {
    /// No turn change (e.g. /help), just re-prompt.
    NoAdvance,
    /// Rewind succeeded - reset the turn counter to this value.
    RewoundTo(i32),
    /// Session was restored. Reset turn counter to this value.
    RestoredTo { turn: i32, label: String },
    /// User requested termination (`/exit`, `/quit`, bare `exit` / `quit`).
    Exit,
}

/// Config state the `/config` subcommands need (persistence + provenance).
pub(crate) struct ConfigCtx<'a> {
    pub(crate) store: &'a mut config::Store,
    pub(crate) config: &'a mut Config,
    pub(crate) origins: &'a BTreeMap<String, Origin>,
    #[cfg(feature = "kb")]
    pub(crate) kb_ctx: Option<&'a crate::kb::KbContext>,
}

/// Check if the input starts with a slash command, and handle it if so.
///
/// Returns:
/// - `Some(SlashCmdResult)` - slash command was found and handled.
/// - `None` - NOT a slash command; let the caller process it as a normal message.
///
/// Bare `exit` / `quit` are also absorbed here so the caller has a single
/// `Exit` arm to break on. Model/config changes mutate `settings` in place.
pub fn try_handle_slash_command(
    input: &str,
    session: &mut Session,
    settings: &mut Settings,
    metrics: &Metrics,
    kb_ctx: crate::tools::KbCtxOpt<'_>,
    config_ctx: &mut ConfigCtx<'_>,
) -> Option<SlashCmdResult> {
    let trimmed = input.trim();
    // Termination aliases (bare or `/`-prefixed). Centralised here so the
    // caller has one `Exit` arm instead of a parallel string-equality check.
    match trimmed {
        "/exit" | "/quit" | "exit" | "quit" => return Some(SlashCmdResult::Exit),
        _ => {}
    }
    if !trimmed.starts_with('/') {
        return None;
    }

    // Multi-line input (e.g. pasting several slash commands at once): run each
    // `/`-prefixed line as its own command so a paste is not treated as one
    // command with a multi-line argument.
    if trimmed.contains('\n') {
        let mut result = SlashCmdResult::NoAdvance;
        for line in trimmed.lines() {
            let line = line.trim();
            if !line.starts_with('/') {
                continue;
            }
            match try_handle_slash_command(line, session, settings, metrics, kb_ctx, config_ctx) {
                Some(SlashCmdResult::Exit) => return Some(SlashCmdResult::Exit),
                Some(SlashCmdResult::NoAdvance) => {}
                Some(r) => result = r,
                None => {}
            }
        }
        return Some(result);
    }

    let parts: Vec<&str> = trimmed.splitn(2, ' ').collect();
    let cmd = parts[0].to_lowercase();
    let arg = parts.get(1).map(|s| s.trim());
    match cmd.as_str() {
        "/h" | "/help" => {
            print_help();
            Some(SlashCmdResult::NoAdvance)
        }
        "/rewind" => {
            match handle_rewind(arg, &session.label, &mut session.messages, session.turn) {
                Ok(target) => Some(SlashCmdResult::RewoundTo(target)),
                Err(e) => {
                    crate::applog::error("slash_command", &e.to_string());
                    eprintln!(
                        "\x1b[91mSlash command error: {}\x1b[0m",
                        crate::secret::mask(&e.to_string())
                    );
                    Some(SlashCmdResult::NoAdvance)
                }
            }
        }
        "/history" => {
            handle_history(arg, &session.messages);
            Some(SlashCmdResult::NoAdvance)
        }
        "/model" => {
            handle_model(arg, &mut settings.llm_model);
            Some(SlashCmdResult::NoAdvance)
        }
        "/config" => match handle_config(arg, settings, config_ctx) {
            Ok(()) => Some(SlashCmdResult::NoAdvance),
            Err(e) => {
                crate::applog::error("slash_command", &e.to_string());
                eprintln!(
                    "\x1b[91mSlash command error: {}\x1b[0m",
                    crate::secret::mask(&e.to_string())
                );
                Some(SlashCmdResult::NoAdvance)
            }
        },
        "/restore" => match handle_restore(&mut *session, arg) {
            Ok((new_turn, used_label)) => Some(SlashCmdResult::RestoredTo {
                turn: new_turn,
                label: used_label,
            }),
            Err(e) => {
                crate::applog::error("slash_command", &e.to_string());
                eprintln!(
                    "\x1b[91mSlash command error: {}\x1b[0m",
                    crate::secret::mask(&e.to_string())
                );
                Some(SlashCmdResult::NoAdvance)
            }
        },
        "/stats" => {
            handle_stats(metrics, &session.label);
            Some(SlashCmdResult::NoAdvance)
        }
        "/kb" => match handle_kb(arg, kb_ctx) {
            Ok(()) => Some(SlashCmdResult::NoAdvance),
            Err(e) => {
                crate::applog::error("slash_command", &e.to_string());
                eprintln!(
                    "\x1b[91mSlash command error: {}\x1b[0m",
                    crate::secret::mask(&e.to_string())
                );
                Some(SlashCmdResult::NoAdvance)
            }
        },
        _ => {
            eprintln!(
                "\x1b[93mUnknown command: {}\x1b[0m Type /help for available commands.",
                cmd
            );
            Some(SlashCmdResult::NoAdvance)
        }
    }
}

// ---------------------------------------------------------------------------
// /kb
// ---------------------------------------------------------------------------

/// Handle `/kb <subcommand>`: add / list / delete / sync / backup / restore.
/// With the `kb` feature on, a KB directory is always resolved (the
/// per-workspace default), so the guidance branches below are defensive only.
/// All DB/file work is delegated to `kb.rs`.
fn handle_kb(arg: Option<&str>, kb_ctx: crate::tools::KbCtxOpt<'_>) -> Result<()> {
    #[cfg(not(feature = "kb"))]
    {
        let _ = (arg, kb_ctx);
        bail!(
            "This binary was built without the 'kb' feature. Rebuild with --features kb to use /kb."
        );
    }
    #[cfg(feature = "kb")]
    {
        let Some(ctx) = kb_ctx else {
            println!("\x1b[93mThe knowledge base is not initialized.\x1b[0m");
            return Ok(());
        };
        let arg = arg.unwrap_or("");
        let parts: Vec<&str> = arg.splitn(2, ' ').collect();
        let sub = parts[0];
        let rest = parts.get(1).map(|s| s.trim()).unwrap_or("");
        match sub {
            "add" => {
                if rest.is_empty() {
                    bail!("Usage: /kb add <path>");
                }
                println!("{}", crate::kb::kb_add(ctx, rest)?);
            }
            "list" => {
                println!("{}", crate::kb::kb_list(ctx)?);
            }
            "delete" => {
                let (path, all_versions) = if let Some(p) = rest.strip_suffix("--all-versions") {
                    (p.trim(), true)
                } else {
                    (rest, false)
                };
                if path.is_empty() {
                    bail!("Usage: /kb delete <path> [--all-versions]");
                }
                println!("{}", crate::kb::kb_delete(ctx, path, all_versions)?);
            }
            "sync" => {
                println!("{}", crate::kb::kb_sync(ctx)?);
            }
            "backup" => {
                println!(
                    "{}",
                    crate::kb::kb_backup(ctx, if rest.is_empty() { None } else { Some(rest) })?
                );
            }
            "restore" => {
                if rest.is_empty() {
                    bail!("Usage: /kb restore <snapshot>");
                }
                println!("{}", crate::kb::kb_restore(ctx, rest)?);
            }
            "" => {
                println!(
                    "Usage: /kb add <path> | list | delete <path> [--all-versions] | sync | backup [path] | restore <snapshot>"
                );
            }
            other => bail!(
                "Unknown /kb subcommand '{}'. Use add / list / delete / sync / backup / restore.",
                other
            ),
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// /model
// ---------------------------------------------------------------------------

/// Handle `/model [name]`.
///
/// Without an argument, print the currently active model name.
/// With an argument, switch to the provided model name and confirm.
fn handle_model(arg: Option<&str>, current_model: &mut String) {
    match arg {
        Some(name) if !name.is_empty() => {
            println!(
                "\x1b[32m✓ Switched model: {} -> {}\x1b[0m",
                current_model, name
            );
            *current_model = name.to_string();
        }
        _ => {
            println!("\x1b[93mCurrent model: {}\x1b[0m", current_model);
        }
    }
}

// ---------------------------------------------------------------------------
// /config
// ---------------------------------------------------------------------------

/// Parse `key value` from arg. E.g. "v 2" -> Some(("v", "2"))
/// Supports both short aliases (v, p, r) and full names.
fn parse_config_kv(input: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = input.splitn(2, char::is_whitespace).collect();
    if parts.len() == 2 {
        Some((parts[0].to_lowercase(), parts[1].trim().to_string()))
    } else {
        None
    }
}

/// Handle `/config`.
///
/// - No arg: list runtime values with their origin.
/// - `-s` / `--short`: show short aliases for quick reference.
/// - `path`: show the config file in use.
/// - `save <key> [<value>]`: persist to the config file (no value: current).
/// - `unset <key>`: remove a key from the config file.
/// - `reset`: reload the file and drop runtime changes.
/// - `key value`: change a runtime value without touching the file.
fn handle_config(
    arg: Option<&str>,
    settings: &mut Settings,
    ctx: &mut ConfigCtx<'_>,
) -> Result<()> {
    let arg_str = arg.unwrap_or("").trim();

    if arg_str.is_empty() {
        return list_config(settings, ctx);
    }

    // `-s` or `--short`: show short aliases
    if arg_str == "-s" || arg_str == "--short" {
        println!("  \x1b[1mConfig aliases:\x1b[0m (use these with /config)");
        println!("    \x1b[36mv\x1b[0m   - verbose-level     (0-4)");
        println!("    \x1b[36mp\x1b[0m   - pretty-level       (0-1)");
        println!("    \x1b[36mr\x1b[0m   - llm-rpm            (0 = unlimited)");
        println!("    \x1b[36mt\x1b[0m   - max-output-tokens  (default: 65536)");
        println!(
            "    \x1b[36me\x1b[0m   - max-reasoning-empty-responses (default: 2, 0 = unlimited)"
        );
        println!("    \x1b[36mle\x1b[0m  - max-reasoning-llm-errors (default: 5, 0 = unlimited)");
        println!("    \x1b[36mmodel\x1b[0m - llm-model");
        println!("  \x1b[1mGrants (runtime only, never saved):\x1b[0m");
        println!("    \x1b[36mfile|fs-delete|net|data|kb|python|git|bash\x1b[0m  MASK");
        println!(
            "    \x1b[90mMASK = r/w/x/n (letters optional, order free); '-' denied, lowercase confirmed, UPPERCASE automatic\x1b[0m"
        );
        return Ok(());
    }

    let (sub, rest) = match arg_str.split_once(char::is_whitespace) {
        Some((head, tail)) => (head, tail.trim()),
        None => (arg_str, ""),
    };

    match sub {
        "path" => {
            println!("  config-file: {}", config_path_display(ctx.store));
            Ok(())
        }
        "save" => save_config(rest, settings, ctx),
        "unset" => unset_config(rest, settings, ctx),
        "reset" => reset_config(settings, ctx),
        _ => apply_runtime(arg_str, settings),
    }
}

fn config_path_display(store: &config::Store) -> String {
    match store.path.as_deref() {
        Some(path) if store.exists => path.display().to_string(),
        Some(path) => format!("{} (not found)", path.display()),
        None => "(disabled)".to_string(),
    }
}

fn origin_note(origins: &BTreeMap<String, Origin>, arg: &str) -> String {
    match origins.get(arg) {
        Some(origin) => format!(" ({})", origin.label()),
        None => String::new(),
    }
}

fn list_config(settings: &Settings, ctx: &ConfigCtx<'_>) -> Result<()> {
    println!("  \x1b[1mCurrent configuration:\x1b[0m");
    let config = &*ctx.config;
    for spec in config::KEYS {
        let value = show_value(spec.toml, settings, config);
        let note = origin_note(ctx.origins, spec.arg);
        println!("    {:<34}: {}{}", spec.toml, value, note);
    }
    let policy = crate::runtime::get();
    println!("    {:<34}: {}", "grant-file", policy.file.grant_text());
    println!(
        "    {:<34}: {}",
        "grant-fs-delete",
        policy.fs_delete.grant_text()
    );
    println!("    {:<34}: {}", "grant-net", policy.net.grant_text());
    println!("    {:<34}: {}", "grant-data", policy.data.grant_text());
    println!("    {:<34}: {}", "grant-kb", policy.kb.grant_text());
    println!("    {:<34}: {}", "grant-python", policy.python.grant_text());
    println!("    {:<34}: {}", "grant-git", policy.git.grant_text());
    println!("    {:<34}: {}", "grant-bash", policy.bash.grant_text());
    println!(
        "    {:<34}: {}",
        "grant-dev",
        crate::tools_dev::summary_text()
    );
    println!(
        "    {:<34}: {}",
        "config-file",
        config_path_display(ctx.store)
    );
    Ok(())
}

fn save_config(rest: &str, settings: &mut Settings, ctx: &mut ConfigCtx<'_>) -> Result<()> {
    if rest.is_empty() {
        return Err(anyhow!(
            "Usage: /config save <key> [<value>]  (e.g. /config save v 3)"
        ));
    }
    let (raw_key, explicit_value) = match parse_config_kv(rest) {
        Some((key, value)) => (key, Some(value)),
        None => (rest.to_ascii_lowercase(), None),
    };
    let key = config::canonical_key(&raw_key);
    if !config::is_configurable(&key) {
        bail!(
            "[CONFIG_ERROR] '{raw_key}' cannot be saved: only user settings are persisted \
             (secrets, dangerous options and per-run options are excluded)."
        );
    }
    let value = match explicit_value {
        Some(value) if !value.is_empty() => value,
        _ => raw_value(&key, settings, ctx.config).ok_or_else(|| {
            anyhow!("[CONFIG_ERROR] No current value for '{key}'; provide one explicitly.")
        })?,
    };
    ctx.store.save(&key, &value)?;
    // Apply at runtime too, unless a CLI/env value outranks the file.
    apply_keys(&[key.as_str()], settings, ctx)?;
    println!(
        "  \x1b[32m✓ Saved {key} = {value} to {}\x1b[0m",
        config_path_display(ctx.store)
    );
    Ok(())
}

fn unset_config(rest: &str, settings: &mut Settings, ctx: &mut ConfigCtx<'_>) -> Result<()> {
    let raw_key = rest.trim();
    if raw_key.is_empty() {
        return Err(anyhow!("Usage: /config unset <key>"));
    }
    let key = config::canonical_key(raw_key);
    if !config::is_configurable(&key) {
        bail!("[CONFIG_ERROR] '{raw_key}' is not a persisted user setting.");
    }
    ctx.store.unset(&key)?;
    // Removing a setting restores its built-in default.
    apply_keys(&[key.as_str()], settings, ctx)?;
    println!(
        "  \x1b[32m✓ Removed {key} from {}\x1b[0m",
        config_path_display(ctx.store)
    );
    Ok(())
}

/// Apply the config layer to the live config and runtime settings for `keys`,
/// respecting CLI/env overrides.
fn apply_keys(keys: &[&str], settings: &mut Settings, ctx: &mut ConfigCtx<'_>) -> Result<()> {
    let mut fresh = config::defaults()?;
    config::apply_all(&mut fresh, ctx.store)?;
    for key in keys {
        let Some(spec) = config::KEYS.iter().find(|spec| spec.toml == *key) else {
            continue;
        };
        if matches!(
            ctx.origins.get(spec.arg).copied(),
            Some(Origin::Cli) | Some(Origin::Env)
        ) {
            continue;
        }
        copy_key(key, &fresh, ctx.config, settings);
    }
    refresh_tool_limits(ctx.config);
    #[cfg(feature = "kb")]
    if let Some(kb) = ctx.kb_ctx {
        kb.set_max_bytes(ctx.config.kb_max_bytes);
    }
    Ok(())
}

/// Copy one effective value into the live config and runtime settings.
fn copy_key(key: &str, source: &Config, target: &mut Config, settings: &mut Settings) {
    match key {
        "llm.url" => target.llm_url = source.llm_url.clone(),
        "llm.model" => {
            target.llm_model = source.llm_model.clone();
            settings.llm_model = source.llm_model.clone();
        }
        "llm.provider" => target.provider = source.provider,
        "llm.provider-extras" => target.provider_extras = source.provider_extras.clone(),
        "llm.tool-result-format" => target.tool_result_format = source.tool_result_format,
        "ui.verbose-level" => {
            target.verbose_level = source.verbose_level;
            settings.verbose_level = source.verbose_level;
        }
        "ui.pretty-level" => {
            target.pretty_level = source.pretty_level;
            settings.pretty_level = source.pretty_level;
        }
        "limits.llm-rpm" => {
            target.llm_rpm = source.llm_rpm;
            settings.llm_rpm = source.llm_rpm;
        }
        "limits.max-output-tokens" => {
            target.max_output_tokens = source.max_output_tokens;
            settings.max_output_tokens = source.max_output_tokens;
        }
        "limits.max-reasoning-turns" => target.max_reasoning_turns = source.max_reasoning_turns,
        "limits.max-reasoning-empty-responses" => {
            target.max_reasoning_empty_responses = source.max_reasoning_empty_responses;
            settings.max_reasoning_empty_responses = source.max_reasoning_empty_responses;
        }
        "limits.max-reasoning-llm-errors" => {
            target.max_reasoning_llm_errors = source.max_reasoning_llm_errors;
            settings.max_reasoning_llm_errors = source.max_reasoning_llm_errors;
        }
        "limits.max-replan-attempts" => target.max_replan_attempts = source.max_replan_attempts,
        "limits.max-tool-result-bytes" => {
            target.max_tool_result_bytes = source.max_tool_result_bytes
        }
        "limits.max-bash-output-bytes" => {
            target.max_bash_output_bytes = source.max_bash_output_bytes
        }
        "limits.tool-timeout-secs" => target.tool_timeout_secs = source.tool_timeout_secs,
        "tools.only-tools" => target.only_tools = source.only_tools.clone(),
        "db.type" => target.db_type = source.db_type.clone(),
        "db.url" => target.db_url = source.db_url.clone(),
        "db.timeout" => target.db_timeout = source.db_timeout,
        "db.max-bytes" => target.db_max_bytes = source.db_max_bytes,
        "kb.max-bytes" => target.kb_max_bytes = source.kb_max_bytes,
        _ => {}
    }
}

/// Re-apply the process-wide tool limits after a config change.
fn refresh_tool_limits(config: &Config) {
    crate::tools_process::set_tool_limits(crate::tools_process::ToolLimits {
        max_output_bytes: config.max_tool_result_bytes,
        bash_visible_bytes: config.max_bash_output_bytes,
        tool_timeout_secs: config.tool_timeout_secs,
    });
}

fn reset_config(settings: &mut Settings, ctx: &mut ConfigCtx<'_>) -> Result<()> {
    ctx.store.reload()?;
    let keys: Vec<&str> = config::KEYS.iter().map(|spec| spec.toml).collect();
    apply_keys(&keys, settings, ctx)?;
    crate::runtime::init(crate::runtime::Policy::from_config(ctx.config));
    println!(
        "  \x1b[32m✓ Reloaded {} (config values re-applied)\x1b[0m",
        config_path_display(ctx.store)
    );
    Ok(())
}

/// The raw (unmasked) current value of `key`, when it has one.
fn raw_value(key: &str, settings: &Settings, config: &Config) -> Option<String> {
    let value = match key {
        "llm.url" => config.llm_url.clone(),
        "llm.model" => settings.llm_model.clone(),
        "llm.provider" => config.provider.map(|p| p.to_string()).unwrap_or_default(),
        "llm.provider-extras" => config
            .provider_extras
            .iter()
            .filter_map(|p| p.to_possible_value())
            .map(|v| v.get_name().to_string())
            .collect::<Vec<_>>()
            .join(","),
        "llm.tool-result-format" => config.tool_result_format.to_string(),
        "ui.verbose-level" => settings.verbose_level.to_string(),
        "ui.pretty-level" => settings.pretty_level.to_string(),
        "limits.llm-rpm" => settings.llm_rpm.to_string(),
        "limits.max-output-tokens" => settings.max_output_tokens.to_string(),
        "limits.max-reasoning-turns" => config.max_reasoning_turns.to_string(),
        "limits.max-reasoning-empty-responses" => {
            settings.max_reasoning_empty_responses.to_string()
        }
        "limits.max-reasoning-llm-errors" => settings.max_reasoning_llm_errors.to_string(),
        "limits.max-replan-attempts" => config.max_replan_attempts.to_string(),
        "limits.max-tool-result-bytes" => config.max_tool_result_bytes.to_string(),
        "limits.max-bash-output-bytes" => config.max_bash_output_bytes.to_string(),
        "limits.tool-timeout-secs" => config.tool_timeout_secs.to_string(),
        "tools.only-tools" => config
            .only_tools
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(","),
        "db.type" => config.db_type.clone().unwrap_or_default(),
        "db.url" => config.db_url.clone().unwrap_or_default(),
        "db.timeout" => config.db_timeout.to_string(),
        "db.max-bytes" => config.db_max_bytes.to_string(),
        "kb.max-bytes" => config.kb_max_bytes.to_string(),
        _ => return None,
    };
    (!value.is_empty()).then_some(value)
}

/// The display value of `key` (secrets masked; unset values labelled).
fn show_value(key: &str, settings: &Settings, config: &Config) -> String {
    match key {
        "llm.url" => crate::secret::mask(&config.llm_url),
        "llm.provider" => config
            .provider
            .map(|p| p.to_string())
            .unwrap_or_else(|| "(auto)".to_string()),
        "llm.provider-extras" if config.provider_extras.is_empty() => "(none)".to_string(),
        "tools.only-tools" if config.only_tools.is_empty() => "all".to_string(),
        "db.type" if config.db_type.is_none() => "(none)".to_string(),
        "db.url" => match config.db_url.as_deref() {
            Some(url) => crate::secret::mask(url),
            None => "(none)".to_string(),
        },
        _ => raw_value(key, settings, config).unwrap_or_else(|| "(none)".to_string()),
    }
}

/// Change one runtime value (never touches the file).
fn apply_runtime(arg_str: &str, settings: &mut Settings) -> Result<()> {
    let kv = match parse_config_kv(arg_str) {
        Some(kv) => kv,
        None => return Err(anyhow!("Usage: /config <key> <value>  (e.g. /config v 3)")),
    };

    match kv.0.as_str() {
        "v" | "verbose-level" | "verbose_level" | "verbose" => {
            let val: u8 = kv.1.parse().map_err(|_| {
                anyhow!("Invalid value for verbose-level: '{}'. Must be 0-4.", kv.1)
            })?;
            if val > 4 {
                return Err(anyhow!("verbose-level must be 0-4, got {}", val));
            }
            settings.verbose_level = val;
        }
        "p" | "pretty-level" | "pretty_level" | "pretty" => {
            let val: u8 = kv
                .1
                .parse()
                .map_err(|_| anyhow!("Invalid value for pretty-level: '{}'. Must be 0-1.", kv.1))?;
            if val > 1 {
                return Err(anyhow!("pretty-level must be 0-1, got {}", val));
            }
            settings.pretty_level = val;
        }
        "r" | "llm-rpm" | "llm_rpm" | "rpm" => {
            let val: u32 = kv.1.parse().map_err(|_| {
                anyhow!(
                    "Invalid value for llm-rpm: '{}'. Must be a non-negative integer.",
                    kv.1
                )
            })?;
            settings.llm_rpm = val;
        }
        "t" | "max-output-tokens" | "max_output_tokens" | "output-tokens" => {
            let val: u32 = kv.1.parse().map_err(|_| {
                anyhow!(
                    "Invalid value for max-output-tokens: '{}'. Must be a positive integer.",
                    kv.1
                )
            })?;
            if val == 0 {
                return Err(anyhow!("max-output-tokens must be > 0, got {}", val));
            }
            settings.max_output_tokens = val;
        }
        "model" | "llm-model" | "llm_model" => {
            if kv.1.trim().is_empty() {
                return Err(anyhow!("llm-model must not be empty"));
            }
            settings.llm_model = kv.1.trim().to_string();
        }
        "e"
        | "max-reasoning-empty-responses"
        | "max_reasoning_empty_responses"
        | "reasoning-empty-responses" => {
            let val: u32 = kv.1.parse().map_err(|_| {
                anyhow!(
                    "Invalid value for max-reasoning-empty-responses: '{}'. Must be a non-negative integer.",
                    kv.1
                )
            })?;
            settings.max_reasoning_empty_responses = val;
        }
        "le" | "max-reasoning-llm-errors" | "max_reasoning_llm_errors" => {
            let val: u32 = kv.1.parse().map_err(|_| {
                anyhow!(
                    "Invalid value for max-reasoning-llm-errors: '{}'. Must be a non-negative integer.",
                    kv.1
                )
            })?;
            settings.max_reasoning_llm_errors = val;
        }
        "file" | "net" | "data" | "kb" | "python" | "git" | "bash" | "fs-delete" | "fs_delete" => {
            let mask = crate::grant::Mask::parse(&kv.1).map_err(|e| anyhow!(e))?;
            let family = if kv.0 == "fs-delete" {
                "fs_delete".to_string()
            } else {
                kv.0.clone()
            };
            crate::grant::validate_grant(&family, mask).map_err(|e| anyhow!(e))?;
            crate::runtime::update(|policy| match family.as_str() {
                "file" => policy.file = mask,
                "net" => policy.net = mask,
                "data" => policy.data = mask,
                "kb" => policy.kb = mask,
                "python" => policy.python = mask,
                "git" => policy.git = mask,
                "bash" => policy.bash = mask,
                "fs_delete" => policy.fs_delete = mask,
                _ => unreachable!("family list and mask mapping must stay in sync"),
            });
            log_policy_change(
                if family == "fs_delete" {
                    "fs-delete"
                } else {
                    family.as_str()
                },
                &mask.to_string(),
            );
        }
        _ => {
            return Err(anyhow!(
                "Unknown config key '{}'. Use /config -s for a list of keys.",
                kv.0
            ));
        }
    }

    println!("  \x1b[32m✓ Changed {} to {}\x1b[0m", kv.0, kv.1);
    Ok(())
}

fn log_policy_change(flag: &str, value: &str) {
    crate::applog::event(
        "warn",
        "dangerous_flag",
        &[
            ("flag", serde_json::json!(flag)),
            ("value", serde_json::json!(value)),
        ],
    );
}

// ---------------------------------------------------------------------------
// /help
// ---------------------------------------------------------------------------

/// Handle `/stats`: print per-model and session-total resource usage.
fn handle_stats(metrics: &Metrics, label: &str) {
    println!("Session stats (label: {})", label);
    if metrics.totals.calls == 0 {
        println!("No LLM calls recorded yet.");
        return;
    }
    let row = |t: &ModelTotals, name: &str| {
        println!(
            "{:<20}{:>7}{:>10}{:>10}{:>10}{:>10}{:>11}{:>10}",
            name,
            t.calls,
            t.in_normal,
            t.in_cached,
            t.in_cache_write,
            t.out_normal,
            t.out_reasoning,
            fmt_ms(t.llm_ms_total),
        );
    };
    println!(
        "{:<20}{:>7}{:>10}{:>10}{:>10}{:>10}{:>11}{:>10}",
        "Model", "Calls", "In", "Cache", "CacheW", "Out", "Reasoning", "LLM time"
    );
    let mut models: Vec<(&String, &ModelTotals)> = metrics.by_model.iter().collect();
    models.sort_by(|a, b| a.0.cmp(b.0));
    for (model, t) in models {
        row(t, model);
    }
    row(&metrics.totals, "total");
}

/// Print the help text.
fn print_help() {
    println!(
        "\x1b[1mUsage:\x1b[0m \x1b[0m/<command> [options]

\x1b[1mCore Commands:\x1b[0m
   /h, /help        Display this help text
   /rewind <turn>   Roll back conversation to <turn> and discard newer history
   /history [-a]    Print conversation history summary (-a, --all for raw payload)
   /model [name]    Switch the active LLM on the fly (no arg: show current)
   /config [k] [v]  Show or change app configuration (no arg: list all, -s for aliases)
   /config save <k> [<v>]  Persist a setting to config.toml (no value: current value)
   /config unset <k>       Remove a setting from config.toml
   /config reset           Reload config.toml and discard runtime changes
   /config path            Show the config file in use
   /restore [label] Restore the previous session (optionally specifying a label to switch to)
   /stats           Show LLM resource usage (per-model and session totals)
   /kb <sub>        Knowledge Base commands: add <path> / list / delete <path> [--all-versions] / sync / backup [path] / restore <snapshot> (requires --features kb)
   /kb extract ..   Extract knowledge app-driven: /kb extract [<source>] [--chunk-bytes N] [--chunk-units N] [--dry-run] [--status] [--max-retries N] [--redo] [--handover off|auto]
   /kb analyze ..   Cross-document investigation: /kb analyze \"<goal>\" [--sources ...] [--max-retries N] [--note \"...\"] [--reset]
   /job <sub>       Structured jobs: init <path> / run <todo.json> [--mode static|replan] [--dry-run] [--status] [--reset] [--replan-scope auto|ask|deny] [--note \"...\"] / clean [--all]
   /exit, /quit     Exit the application (also accepts 'exit', 'quit', or Ctrl-D)

\x1b[1mExample:\x1b[0m
   \x1b[90m/model        - Show the currently active model\x1b[0m
   \x1b[90m/model qwen   - Switch to 'qwen' model and continue\x1b[0m
   \x1b[90m/config       - List all current config values\x1b[0m
   \x1b[90m/config -s    - Show config key aliases (e.g. v, p, r)\x1b[0m
   \x1b[90m/config v 3   - Set verbose-level to 3\x1b[0m
   \x1b[90m/config p 0   - Set pretty-level to 0\x1b[0m
   \x1b[90m/config r 30  - Set llm-rpm to 30\x1b[0m
   \x1b[90m/config t 4096 - Set max-output-tokens to 4096\x1b[0m
   \x1b[90m/config e 3   - Set max-reasoning-empty-responses to 3 (0 = unlimited)\x1b[0m
   \x1b[90m/config save v 3 - Persist verbose-level 3 to config.toml\x1b[0m
   \x1b[90m/config save model - Persist the current model to config.toml\x1b[0m
   \x1b[90m/config file Rw- - Auto-approve reads; writes still ask (this run only)\x1b[0m
   \x1b[90m/config kb RW- - Auto-approve KB reads and writes (this run only)\x1b[0m
   \x1b[90m/config path  - Show the config file in use\x1b[0m
   \x1b[90m/rewind 1     - Discard everything after Turn 1 and continue from there\x1b[0m
   \x1b[90m/history -a   - Print raw JSON payload of conversation history\x1b[0m
   \x1b[90m/restore      - Restore the latest session for current label\x1b[0m
   \x1b[90m/restore work - Restore the latest session for label 'work' and switch to it\x1b[0m
   \x1b[90m/stats        - Show LLM resource usage (per-model and session totals)\x1b[0m
   \x1b[90m/kb list      - List registered documents in the Knowledge Base\x1b[0m
   \x1b[90m/kb add doc.md - Register a document and run machine extraction\x1b[0m"
    );
}

// ---------------------------------------------------------------------------
// /rewind
// ---------------------------------------------------------------------------

/// Handle `/rewind <turn>`.
///
/// Finds the turn boundary by counting user messages (each user message
/// starts a new turn), truncates messages from that point, rewrites the
/// on-disk session to match, and returns the `target` turn number so the
/// caller can reset the turn counter.
pub(crate) fn handle_rewind(
    arg: Option<&str>,
    label: &str,
    messages: &mut Vec<Message>,
    current_turn: i32,
) -> Result<i32> {
    use crate::persistence;

    let target: i32 = match arg {
        Some(s) => s
            .parse()
            .map_err(|_| anyhow!("Invalid turn number: '{}'. Must be a positive integer.", s))?,
        None => return Err(anyhow!("Usage: /rewind <turn>\nExample: /rewind 1")),
    };

    if target < 1 {
        return Err(anyhow!("Turn number must be >= 1"));
    }
    if target >= current_turn {
        return Err(anyhow!(
            "Current turn is {}. Rewind target must be less than the current turn.",
            current_turn
        ));
    }

    // Count user messages = turns that have begun (including an in-progress
    // turn whose user message has no assistant reply yet). This is the upper
    // bound of the discard range.
    let user_msg_count = messages.iter().filter(|m| m.role == "user").count() as i32;

    // Calculate truncation point by finding where turn `target+1` starts.
    // Messages: [system(0), t1_user, t1_asst..., t2_user, t2_asst..., ...]
    // system(0) is skipped. User messages delimit each turn.
    // Find the (target+1)-th user message; everything from that index is discarded.
    let truncate_at = {
        let mut user_count = 0i32;
        messages.iter().position(|msg| {
            if msg.role == "user" {
                user_count += 1;
                user_count == target + 1
            } else {
                false
            }
        })
    };

    // No (target+1)-th user message means there is nothing to discard.
    if truncate_at.is_none() {
        return Err(anyhow!(
            "Nothing to discard: turns after {} do not exist",
            target
        ));
    }
    let truncate_at = truncate_at.unwrap();

    // A truncation point exists, so there is at least one turn to discard;
    // always confirm before truncating.
    let discarded_start = target + 1;
    let discarded_end = user_msg_count;
    println!(
        "\x1b[91m⚠️  WARNING: This will discard conversation turns {}-{}.\x1b[0m",
        discarded_start, discarded_end
    );
    println!(
        "\x1b[93m   Note that any local file changes made during these turns CANNOT be undone.\x1b[0m"
    );
    print!("\x1b[1m   Proceed? (y/n) > \x1b[0m");
    io::stdout().flush().context("Failed to flush stdout")?;

    let mut confirm = String::new();
    io::stdin()
        .read_line(&mut confirm)
        .context("Failed to read confirmation")?;
    #[cfg(feature = "gui")]
    let confirm = crate::gui::decode_child_input(confirm);
    if !confirm.trim().eq_ignore_ascii_case("y") {
        println!("\x1b[93mCancelled.\x1b[0m");
        return Err(anyhow!("User cancelled the rewind"));
    }

    // Truncate at the start of turn `target+1`.
    messages.truncate(truncate_at);

    // Rewrite the on-disk session to match the truncated conversation.
    persistence::rewrite_session(label, messages)?;

    println!(
        "\x1b[32m⏮ Rewound to Turn {}. Ready for your next input (Turn {}).\x1b[0m",
        target,
        target + 1
    );

    Ok(target)
}

// ---------------------------------------------------------------------------
// /history
// ---------------------------------------------------------------------------

/// Handle `/history [-a]`.
///
/// Without `-a` / `--all`, prints a human-readable summary of each turn.
/// With `-a` / `--all`, prints the full raw JSON payload.
fn handle_history(arg: Option<&str>, messages: &Vec<Message>) {
    let show_all = match arg {
        Some(s) => s == "-a" || s == "--all",
        None => false,
    };

    if show_all {
        let json = serde_json::to_string_pretty(messages)
            .unwrap_or_else(|e| format!("Error serializing messages: {}", e));
        println!("{}", json);
        return;
    }

    // Summary mode: iterate over messages and print a condensed view per turn
    if messages.is_empty() {
        println!("\x1b[93mNo conversation history.\x1b[0m");
        return;
    }

    println!(
        "\x1b[1mConversation History ({} message(s))\x1b[0m",
        messages.len()
    );
    if let Some(first) = messages.first().filter(|m| !m.session_id.is_empty()) {
        println!("\x1b[90mSession ID: {}\x1b[0m", first.session_id);
    }
    println!("\x1b[90m{}\x1b[0m", "-".repeat(40));

    let mut turn = 0;
    let mut i = 0;

    // Skip the first message if it's the system prompt
    if !messages.is_empty() && messages[0].role == "system" {
        let ts = messages[0].timestamp.strftime("%m/%d %H:%M:%S").to_string();
        println!("\x1b[36m[System]\x1b[0m {} system prompt", ts);
        i = 1;
    }

    while i < messages.len() {
        // Collect user message
        if i < messages.len() && messages[i].role == "user" {
            turn += 1;
            let ts = messages[i].timestamp.strftime("%m/%d %H:%M:%S").to_string();
            let content = &messages[i].content;
            let preview = truncate_and_flatten(content, 60);
            println!(
                "\x1b[1mTurn {}:\x1b[0m {} \x1b[34m(User)\x1b[0m {}",
                turn, ts, preview
            );
            i += 1;

            // Collect assistant message(s)
            let mut llm_call_num = 0;
            while i < messages.len() && messages[i].role != "user" {
                let msg = &messages[i];
                if msg.role == "assistant" {
                    llm_call_num += 1;
                    let ts = msg.timestamp.strftime("%m/%d %H:%M:%S").to_string();
                    let model = msg.model.as_deref().unwrap_or("?");
                    println!(
                        "   {}LLM call{}({}-{}) {}: {}[{}]{}",
                        C_GREEN, RESET, turn, llm_call_num, ts, C_DIM_GREEN, model, RESET
                    );
                    if let Some(ref reasoning) = msg.reasoning_content {
                        println!("     Thinking: {}", truncate_and_flatten(reasoning, 60));
                    }
                    if msg.content.trim().is_empty() {
                        println!("     Response: {}No message content{}", C_DIM_GRAY, RESET);
                    } else {
                        println!("     Response: {}", truncate_and_flatten(&msg.content, 60));
                    }
                    if let Some(ref tool_calls) = msg.tool_calls {
                        for tc in tool_calls {
                            println!(
                                "       {}Tool call{}({}): {}",
                                C_YELLOW, RESET, tc.id, tc.function.name
                            );
                        }
                    }
                } else if msg.role == "tool" {
                    if let Some(ref decision) = msg.tool_call_decision {
                        let (label, color) = match &decision.kind {
                            crate::tools::ToolRunDecisionKind::UserConfirm => {
                                ("User-confirmed", C_GREEN)
                            }
                            crate::tools::ToolRunDecisionKind::AutoConfirm => {
                                ("Auto-confirmed", C_MAGENTA)
                            }
                            crate::tools::ToolRunDecisionKind::UserCancel => {
                                ("User-canceled", C_YELLOW)
                            }
                            crate::tools::ToolRunDecisionKind::SystemError => {
                                ("System-error", C_RED)
                            }
                        };
                        let reason_str = decision
                            .reason
                            .as_deref()
                            .map(|r| format!(": {}", r))
                            .unwrap_or_default();
                        println!(
                            "         Decision({}): {}{}{}{}",
                            msg.tool_call_id.as_deref().unwrap_or("?"),
                            color,
                            label,
                            RESET,
                            reason_str
                        );
                    }
                    println!(
                        "       Tool result({}): {}",
                        msg.tool_call_id.as_deref().unwrap_or("?"),
                        truncate_and_flatten(&msg.content, 60)
                    );
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }

    println!("\x1b[90m{}\x1b[0m", "-".repeat(40));
    println!("Total turns: {}", turn);
}

/// Truncate a string to a max length, appending "..." if truncated.
fn truncate_and_flatten(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().take(max + 1).collect();
    let result = if chars.len() > max {
        let truncated: String = chars[..max].iter().collect();
        format!("{}...", truncated)
    } else {
        chars.into_iter().collect()
    };
    result.replace("\r\n", " \\n ").replace('\n', " \\n ")
}

// ---------------------------------------------------------------------------
// /restore
// ---------------------------------------------------------------------------

/// Keep the restored session's ID (first non-empty wins); legacy files get a fresh UUID.
pub(crate) fn adopt_restored_id(messages: &[Message]) -> String {
    messages
        .iter()
        .find(|m| !m.session_id.is_empty())
        .map(|m| m.session_id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// Handle `/restore [label]`.
///
/// Restores the previous session from `previous_session_{label}.jsonl`, replacing
/// the current conversation. Returns the new turn count and the label used for restoration.
pub(crate) fn handle_restore(
    session: &mut Session,
    arg_label: Option<&str>,
) -> Result<(i32, String)> {
    use crate::persistence;

    let label = crate::startup::validated_session_label(arg_label.unwrap_or(&session.label).trim())
        .map_err(|e| anyhow!("[SESSION_LABEL_ERROR] {}", e))?;
    let restored = persistence::restore_previous_session(&label)?;
    if restored.is_empty() {
        println!(
            "\x1b[93mNo previous session found for label '{}'.\x1b[0m",
            label
        );
        return Err(anyhow!(
            "No previous session to restore for label '{}'",
            label
        ));
    }

    // Confirm with the user
    println!(
        "\x1b[93m⚠️  Restoring will replace the current conversation with {} saved message(s) from label '{}'.\x1b[0m",
        restored.len(),
        label
    );
    print!("\x1b[1m   Proceed? (y/n) > \x1b[0m");
    io::stdout().flush().context("Failed to flush stdout")?;

    let mut confirm = String::new();
    io::stdin()
        .read_line(&mut confirm)
        .context("Failed to read confirmation")?;
    #[cfg(feature = "gui")]
    let confirm = crate::gui::decode_child_input(confirm);
    if !confirm.trim().eq_ignore_ascii_case("y") {
        println!("\x1b[93mCancelled.\x1b[0m");
        return Err(anyhow!("User cancelled the restore"));
    }

    // Replace messages with restored ones
    session.messages.clear();
    session.messages.extend(restored);

    session.id = adopt_restored_id(&session.messages);

    // --- Re-read attached file contents from disk (paths-only were persisted) ---
    {
        use crate::attach::{self, AttachedFile};
        use std::path::Path;

        let mut restored_paths: Vec<String> = Vec::new();
        let mut missing_paths: Vec<String> = Vec::new();

        for msg in session.messages.iter_mut() {
            if msg.role != "user" || msg.attached_files.is_empty() {
                continue;
            }

            let mut reloaded: Vec<AttachedFile> = Vec::with_capacity(msg.attached_files.len());

            for f in msg.attached_files.drain(..) {
                let path_str = f.path;
                let fallback_type = f.attach_type;
                if Path::new(&path_str).exists() {
                    let spec = attach::AttachedSpec {
                        path: path_str.clone(),
                        page_range: None,
                    };
                    match attach::read_attached_files(
                        std::slice::from_ref(&spec),
                        attach::AttachMode::Raw,
                    ) {
                        Ok(mut entries) => {
                            if let Some(entry) = entries.pop() {
                                reloaded.push(entry);
                                restored_paths.push(path_str);
                            }
                        }
                        Err(e) => {
                            eprintln!(
                                "  \x1b[93m  Skipped '{}' (re-read failed: {})\x1b[0m",
                                path_str, e
                            );
                            reloaded.push(AttachedFile {
                                path: path_str.clone(),
                                content: String::new(),
                                attach_type: fallback_type.clone(),
                                page_range: None,
                            });
                            missing_paths.push(path_str);
                        }
                    }
                } else {
                    eprintln!(
                        "  \x1b[93m  Skipped '{}' (no longer exists on disk)\x1b[0m",
                        path_str
                    );
                    reloaded.push(AttachedFile {
                        path: path_str.clone(),
                        content: String::new(),
                        attach_type: fallback_type,
                        page_range: None,
                    });
                    missing_paths.push(path_str);
                }
            }

            msg.attached_files = reloaded;
        }

        if !restored_paths.is_empty() || !missing_paths.is_empty() {
            for p in &restored_paths {
                println!("  \x1b[32m  Restored '{}'\x1b[0m", p);
            }
            if !restored_paths.is_empty() && !missing_paths.is_empty() {
                // blank line between groups for clarity
                println!();
            }
            println!(
                "  \x1b[32m  Attached files: {} restored, {} missing\x1b[0m",
                restored_paths.len(),
                missing_paths.len()
            );
        }
    }

    // Calculate restored turns (each turn = user + assistant/tool)
    let mut restored_turns = 0i32;
    let mut i = 0;
    if !session.messages.is_empty() && session.messages[0].role == "system" {
        i = 1;
    }
    while i < session.messages.len() {
        if session.messages[i].role == "user" {
            restored_turns += 1;
        }
        i += 1;
    }

    // If the last message is a user message, the restored session ends on an
    // unfinished turn (a query with no assistant reply). Don't count it as a
    // completed turn, so the caller sets turn = N and the next input reuses
    // that user message instead of pushing a duplicate.
    if session.messages.last().is_some_and(|m| m.role == "user") {
        restored_turns -= 1;
    }

    println!(
        "\x1b[32m✓ Restored {} messages ({} turn(s)) from label '{}'.\x1b[0m",
        session.messages.len(),
        restored_turns,
        label
    );

    Ok((restored_turns, label))
}

#[cfg(test)]
#[path = "tests/cmd_rewind_test.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/cmd_job_test.rs"]
mod job_tests;

#[cfg(test)]
#[path = "tests/cmd_config_test.rs"]
mod config_tests;
