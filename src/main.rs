//! CLI entry point and main execution loop.
//!
//! Coordinates the application's lifecycle and runs the interactive
//! LLM conversation loop.
//!
//! # Safety Warning
//!
//! This application executes autonomous actions on your behalf, including
//! file system modifications, shell command execution, and internet access.
//! Review tool calls carefully before granting execution as these operations
//! may impact your local environment or interact with external servers.
//!
//! # Execution Flow
//!
//! 1. [User Input]     : Capture query from the terminal.
//! 2. [Reasoning Loop] : Recursive cycle for complex tasks.
//!    - LLM Call       : Process context and decide next action.
//!    - Tool Exec      : If requested, run local tool and get result.
//!    - Feedback       : Add result back to history and repeat.
//! 3. [Final Answer]   : Present the completed outcome to the user.

use std::io;
use std::io::Write;

use anyhow::{Result, anyhow};
use rustyline::error::ReadlineError;
use rustyline::{Cmd, DefaultEditor, KeyEvent};

mod app_dirs;
mod applog;
mod attach;
mod cmd;
mod compat_provider;
mod compat_resilience;
mod config;
mod file;
mod file_pdf;
mod grant;
#[cfg(feature = "gui")]
mod gui;
mod job;
#[cfg(feature = "kb")]
mod kb;
#[cfg(feature = "kb")]
mod kb_analyze;
#[cfg(feature = "kb")]
mod kb_schema;
mod literal_check;
mod llm_stats;
mod model;
mod path_policy;
mod persistence;
mod pretty;
mod pretty_data;
#[cfg(feature = "kb")]
mod pretty_kb;
mod reasoning;
mod runtime;
mod secret;
mod session;
mod stable_hash;
mod startup;
mod todo_guard;
mod todo_job;
mod tools;
mod tools_bash;
mod tools_calc;
mod tools_data;
mod tools_dev;
mod tools_fetch;
mod tools_file;
mod tools_fileinfo;
mod tools_fileops;
mod tools_fuzzy;
mod tools_git;
mod tools_inspect;
mod tools_json;
mod tools_process;
mod tools_pymini;
mod tools_search;
mod tools_text;

use attach::AttachedFile;
use compat_provider::LlmProvider;
use file::FileType;
use llm_stats::Metrics;
use model::{Session, Settings};
use reasoning::{LoopCtx, run_reasoning_loop};
use startup::{C_CYAN, RESET};

/// Third-party licensing notices embedded into the binary; differs by feature.
#[cfg(feature = "gui")]
const THIRD_PARTY_LICENSES: &str =
    include_str!("../third_party_licenses/THIRD_PARTY_LICENSES-gui.txt");
#[cfg(not(feature = "gui"))]
const THIRD_PARTY_LICENSES: &str =
    include_str!("../third_party_licenses/THIRD_PARTY_LICENSES-no-feature.txt");

/// Whether the user disabled the app log (`--no-log` or a truthy env value).
/// Accepts the same words as clap's bool parser.
fn logging_disabled() -> bool {
    if std::env::args_os().any(|arg| arg == "--no-log") {
        return true;
    }
    match std::env::var("AGT_NO_LOG") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "y" | "t"
        ),
        Err(_) => false,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Hidden self-exec child for `json_query`: read the envelope from stdin and
    // exit before any CLI parsing or LLM setup.
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(tools_json::CHILD_SUBCOMMAND))
    {
        return tools_json::run_child();
    }

    let (mut config, mut resolution) = match startup::Config::resolve() {
        Ok(resolved) => resolved,
        Err(error) => {
            // The app log settings are not resolved yet; log the failure when
            // logging is not explicitly disabled.
            if !logging_disabled() {
                let _ = applog::init(true);
                applog::error("config", &error.to_string());
            }
            println!("[END] session: fatal");
            return Err(error);
        }
    };

    // `license` subcommand: show the third-party notices and exit.
    if let Some(startup::Command::License) = config.command {
        print!("{}", THIRD_PARTY_LICENSES);
        println!("[END] session: license");
        return Ok(());
    }

    // Runtime policy (dangerous flags) starts from the resolved CLI/env values
    // and can be changed later with `/config`.
    runtime::init(runtime::Policy::from_config(&config));

    // Application log and state retention (best-effort).
    applog::init(!config.no_log)?;
    applog::install_panic_hook();
    persistence::prune_state();
    applog::event(
        "info",
        "startup",
        &[
            ("version", serde_json::json!(env!("CARGO_PKG_VERSION"))),
            ("session", serde_json::json!(config.session_label)),
            (
                "grant_file",
                serde_json::json!(runtime::get().file.to_string()),
            ),
            (
                "grant_fs_delete",
                serde_json::json!(runtime::get().fs_delete.to_string()),
            ),
            (
                "grant_net",
                serde_json::json!(runtime::get().net.to_string()),
            ),
            (
                "grant_data",
                serde_json::json!(runtime::get().data.to_string()),
            ),
            ("grant_kb", serde_json::json!(runtime::get().kb.to_string())),
            (
                "grant_python",
                serde_json::json!(runtime::get().python.to_string()),
            ),
            (
                "grant_git",
                serde_json::json!(runtime::get().git.to_string()),
            ),
            (
                "grant_bash",
                serde_json::json!(runtime::get().bash.to_string()),
            ),
            (
                "grant_dev",
                serde_json::json!(crate::tools_dev::summary_text()),
            ),
        ],
    );

    let provider: LlmProvider = config
        .provider
        .unwrap_or_else(|| compat_provider::detect_provider(&config.llm_url));

    // A GUI build is a GUI process by default. The only internal exception is
    // the CLI child started by the GUI process shell.
    #[cfg(feature = "gui")]
    if std::env::var_os(gui::GUI_CHILD_ENV).is_none() {
        tokio::task::block_in_place(|| gui::run(config))?;
        println!("[END] session: gui-closed");
        return Ok(());
    }

    // Set working directory and print banner (all modes)
    let _current_dir = startup::print_startup_info(&mut config, &provider, &resolution)?;

    // KB feature: one per-workspace library under the data directory.

    // KB feature: init once per process (run granularity = one process
    // start). The directory is derived from the workspace.
    #[cfg(feature = "kb")]
    let kb_ctx = {
        let store = kb::kb_context_from_config(&config)?;
        // Merged into the CONFIGURATION block: feature state + per-run id.
        // The dirs are already listed above (kb-dir / kb-db rows).
        if let Some(kctx) = &store {
            println!("  kb-feature         : enabled (run_id: {})", kctx.run_id);
        }
        store
    };
    #[cfg(not(feature = "kb"))]
    let kb_ctx: Option<()> = None;

    let mut query_reader = DefaultEditor::new()?;
    // Enter sends the line (rustyline default); Ctrl+O inserts a newline.
    query_reader.bind_sequence(KeyEvent::ctrl('O'), Cmd::Newline);

    // Runtime settings, occasionally changed by `/model` / `/config`.
    let mut settings = Settings::from_config(&config);
    // Accumulated token metrics.
    let mut metrics = Metrics::default();

    println!(
        "\n{}Describe your task and press Enter to start (or /help, /exit, ^D).{}",
        C_CYAN, RESET
    );

    // Initial session: system message + label + turn 1.
    let mut session = Session::new(
        config.session_label.clone(),
        startup::system_message(&config),
    );
    // On startup: move meaningful last_session -> previous_session if it exists
    persistence::init_session(&session.label)?;
    // Append the system message as the first line of the new session
    persistence::append_message_to_session(&session.label, &session.messages[0])?;
    println!("\x1b[90mSession ID: {}\x1b[0m", session.id);

    // Main conversation loop
    loop {
        // Recompute per turn so a runtime `llm.*` change takes effect.
        let provider = config
            .provider
            .unwrap_or_else(|| compat_provider::detect_provider(&config.llm_url));
        let query_prompt = format!("\nUser-{} (Enter=send, Ctrl+O=newline) > ", session.turn);
        let readline = query_reader.readline(&query_prompt);
        let input = match readline {
            Ok(line) => {
                // The GUI child receives framed multiline messages from the GUI.
                #[cfg(feature = "gui")]
                let line = gui::decode_child_input(line);
                // Add to CLI input history (allows using arrow keys to recall previous inputs)
                query_reader.add_history_entry(line.as_str())?;
                line
            }
            Err(ReadlineError::Interrupted) => {
                // Ctrl+C: Don't exit, show guidance instead
                println!(
                    "\x1b[93mUse '/exit' or '/quit' to end the session, or press Ctrl+D.\x1b[0m"
                );
                continue;
            }
            Err(ReadlineError::Eof) => {
                // Ctrl+D on an empty line, exit
                println!("Ctrl-D received. Exiting.");
                println!("[END] session: ctrl-d");
                break;
            }
            Err(err) => {
                println!("Error reading line: {:?}", err);
                println!("[END] session: input-error");
                break;
            }
        };
        if input.trim().is_empty() {
            continue;
        }
        // Long jobs (/job, /kb extract, /kb analyze): parsed synchronously,
        // executed here. No turn advance, like other slash commands.
        if let Some(req) = cmd::parse_job_request(&input) {
            match req {
                Ok(req) => match execute_job_request(
                    req,
                    &config,
                    provider,
                    &mut settings,
                    &mut metrics,
                    kb_ctx.as_ref(),
                )
                .await
                {
                    Ok(summary) => {
                        // Query subcommands (init/clean/status/dry-run) are not
                        // job runs; only the runner prints `[END] job`.
                        handle_turn_output(&summary, &config, session.turn, &session.label)?;
                        println!("{}", summary);
                        continue;
                    }
                    Err(e) => {
                        applog::error("job_error", &e.to_string());
                        eprintln!(
                            "\x1b[91mJob error: {}\x1b[0m",
                            secret::mask_registered_with_url(&e.to_string())
                        );
                        // `error` = could not reach a resumable state;
                        // `interrupted` = state was saved (job.rs / todo_job.rs).
                        println!("[END] job: error");
                        continue;
                    }
                },
                Err(msg) => {
                    applog::error("slash_command_error", &msg);
                    eprintln!(
                        "\x1b[91mSlash command error: {}\x1b[0m",
                        secret::mask_registered_with_url(&msg)
                    );
                    continue;
                }
            }
        }
        // Slash commands. cmd.rs mutates `session` / `settings` in place.
        if let Some(result) = cmd::try_handle_slash_command(
            &input,
            &mut session,
            &mut settings,
            &metrics,
            kb_ctx.as_ref(),
            &mut cmd::ConfigCtx {
                store: &mut resolution.store,
                config: &mut config,
                origins: &resolution.origins,
                #[cfg(feature = "kb")]
                kb_ctx: kb_ctx.as_ref(),
            },
        ) {
            match result {
                cmd::SlashCmdResult::NoAdvance => continue,
                cmd::SlashCmdResult::RewoundTo(target) => {
                    // `last_sent_count` intentionally NOT reset (see Settings).
                    session.turn = target + 1;
                }
                cmd::SlashCmdResult::RestoredTo {
                    turn: target,
                    label,
                } => {
                    // `last_sent_count` intentionally NOT reset (see Settings).
                    session.turn = target + 1;
                    session.label = label.clone();
                    // Rebuild resource stats for the restored label.
                    if let Ok(records) = persistence::load_stats(&label) {
                        metrics = Metrics::from_records(records);
                    }
                }
                cmd::SlashCmdResult::Exit => {
                    println!("[END] session: /exit");
                    break;
                }
            }
            continue;
        }

        // --- Parse @file references from the beginning of input ---
        let query_text;
        let attached_files: Vec<AttachedFile>;
        {
            let (clean, specs, parse_mode) = attach::parse_attached_files(&input);
            if !specs.is_empty() {
                match attach::validate_files(&specs) {
                    Ok(()) => {
                        // Check for oversized files (> 1 MiB)
                        let oversized =
                            attach::check_oversized_files(&specs, attach::OVERLOADED_BYTES);
                        if !oversized.is_empty() {
                            for (path, size) in &oversized {
                                let size_str = attach::format_file_size(*size);
                                println!(
                                    "{}[Warning] {} exceeds 1 MiB: {}{}",
                                    startup::C_YELLOW,
                                    path,
                                    size_str,
                                    startup::RESET
                                );
                            }
                            print!("Attach these files anyway? (y/N) ");
                            let _ = io::stdout().flush();
                            let mut confirm = String::new();
                            let read_ok = io::stdin().read_line(&mut confirm).is_ok();
                            #[cfg(feature = "gui")]
                            let confirm = gui::decode_child_input(confirm);
                            if !read_ok || !confirm.trim().eq_ignore_ascii_case("y") {
                                // User cancelled or error - do not advance
                                continue;
                            }
                        }

                        // All files exist - read them
                        match attach::read_attached_files(&specs, parse_mode) {
                            Ok(files) => {
                                for f in &files {
                                    let is_converted_pdf = f.path.to_lowercase().ends_with(".pdf")
                                        && matches!(f.attach_type, FileType::Text);
                                    let label = if is_converted_pdf {
                                        match f.page_range {
                                            Some((s, e)) => format!(
                                                "Markdown extracted from {} (p.{}-p.{})",
                                                f.path, s, e
                                            ),
                                            None => format!("Markdown extracted from {}", f.path),
                                        }
                                    } else {
                                        let size_str =
                                            attach::format_file_size(f.content.len() as u64);
                                        format!("{} ({})", f.path, size_str)
                                    };
                                    println!(
                                        "{}[Attached] {}{}",
                                        startup::C_DIM_GRAY,
                                        label,
                                        startup::RESET
                                    );
                                }
                                attached_files = files;
                                query_text = clean;
                            }
                            Err(e) => {
                                println!("{}[Error] {}{}", startup::C_RED, e, startup::RESET);
                                continue;
                            }
                        }
                    }
                    Err(missing) => {
                        for p in &missing {
                            println!(
                                "{}[File not found] {}{}",
                                startup::C_YELLOW,
                                p,
                                startup::RESET
                            );
                        }
                        // Do NOT advance turn / history
                        continue;
                    }
                }
            } else {
                query_text = input.to_string();
                attached_files = Vec::new();
            }
        }

        // --- Mode-aware execution ---
        let (done, final_answer) = {
            let mut ctx = LoopCtx {
                config: &config,
                provider,
                settings: &mut settings,
                metrics: &mut metrics,
                kb_ctx: kb_ctx.as_ref(),
                job_session: false,
                tool_policy: crate::session::ToolPolicy::Inherit,
            };
            let end_reason =
                run_reasoning_loop(&mut ctx, &mut session, "main", query_text, attached_files)
                    .await?;
            let done = end_reason.is_completed();
            let answer = if done {
                session.messages.last().unwrap().content.clone()
            } else {
                String::new()
            };
            (done, answer)
        };

        if done {
            handle_turn_output(&final_answer, &config, session.turn, &session.label)?;
            session.turn += 1;
        }
    }
    // Best-effort: mark this process's KB analysis run as completed.
    #[cfg(feature = "kb")]
    if let Some(kctx) = &kb_ctx {
        kb::kb_finish_run(kctx);
    }
    Ok(())
}

/// Execute a parsed long-job request; returns the printable summary.
async fn execute_job_request(
    req: cmd::JobRequest,
    config: &startup::Config,
    provider: LlmProvider,
    settings: &mut Settings,
    metrics: &mut Metrics,
    kb_ctx: crate::tools::KbCtxOpt<'_>,
) -> Result<String> {
    use cmd::JobRequest as R;
    match req {
        R::TodoInit { path } => {
            todo_job::init_plan(std::path::Path::new(&path))?;
            Ok(format!(
                "Wrote scaffold {}. Fill goal/tasks, then /job run it.",
                path
            ))
        }
        R::TodoRun {
            plan,
            mode,
            dry_run,
            status,
            reset,
            max_retries,
            note,
            replan_scope,
        } => {
            let path = std::path::Path::new(&plan);
            if dry_run {
                return todo_job::dry_run_todo(path);
            }
            if status {
                return todo_job::todo_status(path);
            }
            let mut ctx = LoopCtx {
                config,
                provider,
                settings,
                metrics,
                kb_ctx,
                job_session: false,
                tool_policy: crate::session::ToolPolicy::Inherit,
            };
            todo_job::run_todo(
                &mut ctx,
                path,
                &todo_job::TodoOptions {
                    mode,
                    max_retries,
                    max_stalls: config.max_replan_attempts,
                    note,
                    reset,
                    generated: false,
                    replan_scope,
                    executor_policy: crate::session::ToolPolicy::AllowList(
                        crate::startup::TODO_EXEC_TOOLS,
                    ),
                },
            )
            .await
        }
        R::TodoClean { all } => {
            let deleted = todo_job::clean_states(std::path::Path::new("."), all)?;
            Ok(format!("Removed {} stale job state(s).", deleted.len()))
        }
        #[cfg(feature = "kb")]
        R::KbExtract {
            source,
            chunk_bytes,
            chunk_units,
            dry_run,
            status,
            max_retries,
            redo,
            handover_auto,
        } => {
            let kb = kb_ctx.ok_or_else(|| {
                anyhow!("[KB_CONFIG_ERROR] The knowledge base is not initialized.")
            })?;
            let chunk_units = chunk_units.unwrap_or(kb_analyze::DEFAULT_CHUNK_UNITS);
            if dry_run {
                let chunks = kb_analyze::enumerate_extract_chunks_with(
                    kb,
                    source.as_deref(),
                    chunk_bytes.unwrap_or(kb_analyze::DEFAULT_CHUNK_BYTES),
                    chunk_units,
                )?;
                return Ok(kb_analyze::dry_run_report(&chunks));
            }
            if status {
                return kb_analyze::extract_status(kb, source.as_deref());
            }
            let mut ctx = LoopCtx {
                config,
                provider,
                settings,
                metrics,
                kb_ctx,
                job_session: false,
                tool_policy: crate::session::ToolPolicy::Inherit,
            };
            kb_analyze::run_extract(
                &mut ctx,
                source.as_deref(),
                &kb_analyze::ExtractOptions {
                    chunk_bytes: chunk_bytes.unwrap_or(kb_analyze::DEFAULT_CHUNK_BYTES),
                    chunk_units,
                    max_retries,
                    redo: if redo {
                        kb_analyze::RedoMode::IncludeDone
                    } else {
                        kb_analyze::RedoMode::SkipDone
                    },
                    handover: if handover_auto {
                        kb_analyze::HandoverMode::Auto {
                            max_chars: kb_analyze::HANDOVER_AUTO_CHARS,
                        }
                    } else {
                        kb_analyze::HandoverMode::Off
                    },
                },
            )
            .await
        }
        #[cfg(not(feature = "kb"))]
        R::KbExtract { .. } => Err(anyhow!(
            "This binary was built without the 'kb' feature. Rebuild with --features kb."
        )),
        #[cfg(feature = "kb")]
        R::KbAnalyze {
            goal,
            sources,
            max_retries,
            note,
            reset,
        } => {
            if kb_ctx.is_none() {
                anyhow::bail!("[KB_CONFIG_ERROR] The knowledge base is not initialized.");
            }
            let mut ctx = LoopCtx {
                config,
                provider,
                settings,
                metrics,
                kb_ctx,
                job_session: false,
                tool_policy: crate::session::ToolPolicy::Inherit,
            };
            kb_analyze::run_kb_analyze(
                &mut ctx,
                &goal,
                &sources,
                &kb_analyze::AnalyzeOptions {
                    max_retries,
                    note,
                    reset,
                },
            )
            .await
        }
        #[cfg(not(feature = "kb"))]
        R::KbAnalyze { .. } => Err(anyhow!(
            "This binary was built without the 'kb' feature. Rebuild with --features kb."
        )),
    }
}

/// Write final answer to file (-o).
fn handle_turn_output(
    final_answer: &str,
    config: &startup::Config,
    turn: i32,
    label: &str,
) -> Result<()> {
    // -o file output
    if let Some(output_path) = &config.output_file {
        let need_sep = std::fs::metadata(output_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
        let content = if need_sep {
            format!(
                "\n\n<!-- always-goofy-things | turn {} | session: {} -->\n\n{}",
                turn, label, final_answer
            )
        } else {
            final_answer.to_string()
        };
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(output_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, content.as_bytes()))
            .map_err(|e| anyhow!("Failed to write output to '{}': {}", output_path, e))?;
    }

    Ok(())
}
