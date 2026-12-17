//! ReAct reasoning loop and LLM communication.
//!
//! Contains `run_reasoning_loop` (the core ReAct cycle: LLM -> tools -> feedback)
//! and `call_llm` (low-level HTTP streaming client for LLM providers).

use std::io;
use std::io::Write;

use anyhow::Result;
use futures_util::StreamExt;
use serde_json::json;

use crate::attach::AttachedFile;
use crate::compat_provider::{self, LlmProvider, convert_anth_to_openai_format};
use crate::compat_resilience;
use crate::compat_resilience::{extract_msg_base, merge_tool_call_delta, post_process_tool_calls};
use crate::llm_stats::{CallStatus, LlmCallRecord, LlmRequestInfo, Metrics, format_token_line};
use crate::model::*;
use crate::persistence;
use crate::pretty;
use crate::session::ToolPolicy;
use crate::startup;
use crate::startup::{C_DIM_GRAY, C_DIM_GREEN, C_GRAY, C_GREEN, C_MAGENTA, C_RED, C_YELLOW, RESET};
use crate::tools::{self, ToolRunDecision, ToolRunDecisionKind};
use crate::tools_calc;
use crate::tools_data;

/// Record one call into `metrics` and append it to the per-label stats JSONL.
/// Stats persistence is best effort so a slow/unwritable stats file never
/// breaks the LLM conversation itself.
fn record_and_save(
    config: &startup::Config,
    metrics: &mut Metrics,
    rec: LlmCallRecord,
    tool_call_count: usize,
) {
    metrics.record_call(rec.clone(), tool_call_count);
    if let Err(e) = persistence::save_call_record(&config.session_label, &rec) {
        eprintln!(
            "\x1b[93m[stats] failed to save LLM call record: {}\x1b[0m",
            e
        );
    }
}

/// Pull a human-readable backend error out of a 2xx/SSE payload that carries
/// an `error` object.
fn extract_backend_error(json: &serde_json::Value) -> Option<String> {
    let err = json.get("error")?;
    match err {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Object(_) => err
            .get("message")
            .and_then(|m| m.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .or_else(|| Some(err.to_string())),
        _ => None,
    }
}

/// Record the first backend error and the model's finish reason (OpenAI
/// `finish_reason` / Ollama native `done_reason`) from one parsed SSE chunk.
/// Returns the newly captured backend error message, if any.
fn capture_chunk_diagnostics(
    json: &serde_json::Value,
    finish_reason: &mut Option<String>,
    backend_error: &mut Option<String>,
) -> Option<String> {
    if backend_error.is_none()
        && let Some(msg) = extract_backend_error(json)
    {
        *backend_error = Some(msg.clone());
        return Some(msg);
    }
    if finish_reason.is_none() {
        if let Some(fr) = json
            .pointer("/choices/0/finish_reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            *finish_reason = Some(fr.to_string());
        } else if let Some(dr) = json
            .get("done_reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            *finish_reason = Some(format!("{} (ollama)", dr));
        }
    }
    None
}

/// Whether a finish reason means the output was cut by a token limit
/// (matched case-insensitively: `length`, `max_tokens`, `max_output_tokens`).
fn is_truncated_finish_reason(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("length") || r.contains("max_tokens") || r.contains("max_output_tokens")
}

/// OpenAI-style chunks may carry the text in `refusal` while `content` stays
/// empty; fall back to it so refusals are shown instead of an empty reply.
fn openai_content_or_refusal(provider: LlmProvider, msg_base: &serde_json::Value) -> Option<&str> {
    if let Some(content) = msg_base
        .get("content")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(content);
    }
    // `refusal` exists only in the OpenAI dialect.
    if provider == LlmProvider::OpenAi {
        return msg_base
            .get("refusal")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
    }
    None
}

/// Terminal event per provider: Ollama native sends `done: true`, Anthropic
/// sends `message_stop`, OpenAI Responses sends `response.completed` (or
/// `response.incomplete` when generation ended abnormally); OpenAI Chat's
/// `data: [DONE]` is handled inline.
fn is_provider_stream_end(provider: LlmProvider, json: &serde_json::Value) -> bool {
    match provider {
        LlmProvider::OpenAiResponses => matches!(
            json.get("type").and_then(|v| v.as_str()),
            Some("response.completed" | "response.incomplete")
        ),
        LlmProvider::Ollama => json.get("done") == Some(&serde_json::Value::Bool(true)),
        LlmProvider::Anthropic => json.get("type").and_then(|v| v.as_str()) == Some("message_stop"),
        LlmProvider::OpenAi => false,
    }
}

/// Human-readable name of each provider's normal stream-terminating event,
/// used in diagnostics when a stream ends without it.
fn provider_stream_end_name(provider: LlmProvider) -> &'static str {
    match provider {
        LlmProvider::OpenAi => "[DONE]",
        LlmProvider::OpenAiResponses => "response.completed",
        LlmProvider::Ollama => "done: true",
        LlmProvider::Anthropic => "message_stop",
    }
}

/// Compact diagnostics for an empty response: finish reason, missing
/// provider terminal event, and skipped malformed lines. Empty when cleanly empty.
fn empty_response_diag(ri: &LlmRequestInfo, provider: LlmProvider) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(fr) = &ri.finish_reason {
        parts.push(format!("finish_reason={}", fr));
    }
    if !ri.done_seen {
        parts.push(format!(
            "stream ended without {}",
            provider_stream_end_name(provider)
        ));
    }
    if ri.sse_parse_errors > 0 {
        parts.push(format!("{} unparseable line(s)", ri.sse_parse_errors));
    }
    if ri.sse_utf8_errors > 0 {
        parts.push(format!("{} invalid-UTF-8 line(s)", ri.sse_utf8_errors));
    }
    if let Some(be) = &ri.backend_error {
        parts.push(format!(
            "backend error: {}",
            be.chars().take(160).collect::<String>()
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// Exponential backoff for transient LLM errors: 1, 2, 4, 8, 16, 30s (cap).
/// `attempt` is the 1-based retry count after the failure.
fn llm_error_backoff(attempt: u32) -> std::time::Duration {
    let secs = 1u64 << attempt.saturating_sub(1).min(5);
    std::time::Duration::from_secs(secs.min(30))
}

/// Why `run_reasoning_loop` ended; its output is in `Session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndReason {
    /// Final answer produced; it is the last `session.messages` entry
    /// (the loop only ends here when the message has no tool calls).
    Completed,
    /// LLM connection / API error that exhausted `max_reasoning_llm_errors`
    /// retries (0 = unlimited, so this is only returned when a positive limit
    /// was configured).
    LlmError,
    /// User pressed Ctrl+C.
    Interrupted,
    /// `max_reasoning_empty_responses` reached (0 = unlimited retries, so
    /// this is only returned when a positive limit was configured).
    EmptyLimit,
    /// `max_reasoning_turns` reached.
    MaxTurns,
    /// The response hit the output token limit with a tool call that had to be
    /// dropped, so the intended action never ran.
    Truncated,
}

impl EndReason {
    /// Whether the loop ended with a final answer (`Completed`).
    pub(crate) fn is_completed(self) -> bool {
        matches!(self, EndReason::Completed)
    }
}

/// Reasoning loop context: the run-scoped state every reasoning/todo loop
/// needs - the static CLI `config`, the startup-resolved `provider`, the
/// slash-command-tunable `settings`, and the run-wide `metrics`.
pub(crate) struct LoopCtx<'a> {
    pub config: &'a startup::Config,
    pub provider: LlmProvider,
    pub settings: &'a mut Settings,
    pub metrics: &'a mut Metrics,
    /// Job-session marker: fresh sessions (`session::run_session`) run with
    /// this set so calc ledgers land under `artifacts/` (citable).
    pub job_session: bool,
    /// Per-session tool narrowing for fresh sessions (`session::run_session`
    /// carries it on a short-lived inner context; `Inherit` = prior behavior).
    pub tool_policy: ToolPolicy,
    /// Knowledge Base context (single library.sqlite connection + run id);
    /// `None` when the `kb` feature is compiled out.
    pub kb_ctx: crate::tools::KbCtxOpt<'a>,
}

/// Reasoning loop for one user turn: LLM -> tools -> feedback -> repeat.
///
/// Returns `Ok(EndReason::Completed)` (final answer = last message) or a
/// termination reason (Ctrl+C / connection error / limits). `Err(_)` on
/// persistence failure.
pub(crate) async fn run_reasoning_loop<'a>(
    ctx: &mut LoopCtx<'a>,
    session: &mut Session,
    call_label: &str,
    user_query: String,
    attached_files: Vec<AttachedFile>,
) -> Result<EndReason> {
    // Destructure the shared run context so the loop body below reads unchanged.
    let config = ctx.config;
    let provider = ctx.provider;
    let settings = &mut *ctx.settings;
    let metrics = &mut *ctx.metrics;
    let kb_ctx = ctx.kb_ctx;
    let tool_policy = ctx.tool_policy;
    // Persistence is the only fallible step in the loop; a failed write ends
    // the turn fatally, so report it like any other exit.
    let end_err = |e: anyhow::Error| -> anyhow::Error {
        if call_label == "main" {
            println!("[END] turn: fatal");
        } else {
            println!("[END] turn: fatal ({})", call_label);
        }
        e
    };
    // Update the existing user message if a previous broken turn pushed one,
    // else push a new one (avoids inflating the history turn count).
    let user_msg_count = session.messages.iter().filter(|m| m.role == "user").count();
    if user_msg_count >= session.turn as usize {
        if let Some(m) = session.messages.iter_mut().rev().find(|m| m.role == "user") {
            m.content = user_query.clone();
            m.attached_files = attached_files.clone();
        }
        // The in-memory overwrite above must be mirrored on disk so a later
        // /restore returns the retried text (the push branch does this via
        // append_message_to_session).
        persistence::rewrite_session(&session.label, &session.messages).map_err(end_err)?;
    } else {
        // Clone the label first: push_message borrows session mutably.
        let label = session.label.clone();
        let last = session.push_message(Message {
            role: "user".to_string(),
            content: user_query.clone(),
            attached_files: attached_files.clone(),
            ..Default::default()
        });
        persistence::append_message_to_session(&label, last).map_err(end_err)?;
    }
    // The GUI observes the CLI's stdout/stderr stream; no cross-process
    // stream buffer is needed here.

    // Inner loop to handle tool execution and sequential LLM reasoning.
    // `Completed` by default; every non-completing break overrides it.
    let mut empty_response_count: usize = 0;
    let mut dropped_tool_calls: usize = 0;
    let mut llm_error_count: u32 = 0;
    let mut reasoning_turn: u32 = 0;
    let mut end_reason = EndReason::Completed;
    // Number ledger for calc results (spec: number ledger): todo jobs append
    // under <workspace>/artifacts/, other sessions to the session data dir.
    let calc_ledger = tools_calc::CalcLedger::new(&session.label, ctx.job_session);
    let db_ctx = tools_data::db_context_from_config(config);
    let tool_context =
        tools::ToolExecutionContext::new(db_ctx.as_ref(), kb_ctx, Some(&calc_ledger), |name| {
            crate::session::tool_enabled(config, tool_policy, name)
        })
        .with_max_result_bytes(config.max_tool_result_bytes);
    'reasoning_loop: loop {
        reasoning_turn += 1;
        if config.max_reasoning_turns > 0 && reasoning_turn > config.max_reasoning_turns {
            eprintln!(
                "\x1b[93m\u{26a0}\u{fe0f} Max reasoning turns ({}) reached. Returning to prompt.\x1b[0m",
                config.max_reasoning_turns
            );
            end_reason = EndReason::MaxTurns;
            break 'reasoning_loop;
        }
        if settings.llm_rpm > 0 {
            let min_interval = std::time::Duration::from_secs_f64(60.0 / settings.llm_rpm as f64);
            if let Some(last_call) = settings.last_llm_call {
                let elapsed = last_call.elapsed();
                if elapsed < min_interval {
                    tokio::time::sleep(min_interval - elapsed).await;
                }
            }
        }
        settings.last_llm_call = Some(std::time::Instant::now());
        let llm_start = std::time::Instant::now();

        // Retry transient LLM errors (HTTP / connection) with exponential
        // backoff. Ctrl-C aborts immediately. Once `max_reasoning_llm_errors`
        // (0 = unlimited) consecutive failures are reached, stop the turn.
        // Only `LlmError` is retried here; empty responses have their own path.
        let (assistant_msg, usage_opt, request_info) = 'llm_call: loop {
            let attempt_start = std::time::Instant::now();
            let llm_future = call_llm(
                config,
                settings,
                provider,
                tool_policy,
                &session.messages,
                reasoning_turn,
            );
            let ctrl_c_future = tokio::signal::ctrl_c();
            let result = tokio::select! {
                r = llm_future => r,
                _ = ctrl_c_future => {
                    println!("\x1b[0m");
                    println!("\n\x1b[93m--- [LLM Thinking Interrupted by Ctrl+C] ---\x1b[0m");
                    end_reason = EndReason::Interrupted;
                    break 'reasoning_loop;
                }
            };
            let e = match result {
                Ok(tuple) => break 'llm_call tuple,
                Err(e) => e,
            };
            // Count the failed call (HTTP / connection error).
            let rec = LlmCallRecord {
                timestamp: jiff::Timestamp::now(),
                model: settings.llm_model.clone(),
                provider,
                call_label: call_label.to_string(),
                usage: Usage::default(),
                latency_ms: attempt_start.elapsed().as_millis(),
                ttft_ms: 0,
                request_bytes: 0,
                response_bytes: 0,
                retry_count: llm_error_count,
                status: CallStatus::HttpError,
            };
            record_and_save(config, metrics, rec, 0);
            // Retrying a deterministic 4xx just burns time and rate limit.
            if let Some(api_err) = e.downcast_ref::<LlmHttpError>()
                && !api_err.is_retryable()
            {
                crate::applog::event(
                    "error",
                    "llm_error",
                    &[
                        ("message", json!(e.to_string())),
                        ("status", json!(api_err.status.as_u16())),
                        ("retryable", json!(false)),
                    ],
                );
                println!(
                    "\x1b[91m⚠️ LLM API Error (HTTP {}; not retried): {}\x1b[0m",
                    api_err.status,
                    crate::secret::mask_registered_with_url(&e.to_string())
                );
                println!("Conversation history preserved. Fix the request or start a new session.");
                end_reason = EndReason::LlmError;
                break 'reasoning_loop;
            }
            llm_error_count += 1;
            crate::applog::event(
                "error",
                "llm_error",
                &[
                    ("message", json!(e.to_string())),
                    ("attempt", json!(llm_error_count)),
                ],
            );
            let limit = settings.max_reasoning_llm_errors;
            if limit > 0 && llm_error_count >= limit {
                println!(
                    "\x1b[91m⚠️ LLM Connection Error: {}\x1b[0m",
                    crate::secret::mask_registered_with_url(&e.to_string())
                );
                println!("Conversation history preserved. You can try again or rephrase.");
                end_reason = EndReason::LlmError;
                break 'reasoning_loop;
            }
            let delay = llm_error_backoff(llm_error_count);
            if limit > 0 {
                println!(
                    "\x1b[93m[retry {}/{}] LLM error: {}; retrying in {}s\x1b[0m",
                    llm_error_count,
                    limit,
                    crate::secret::mask_registered_with_url(&e.to_string()),
                    delay.as_secs()
                );
            } else {
                println!(
                    "\x1b[93m[retry {}] LLM error: {}; retrying in {}s\x1b[0m",
                    llm_error_count,
                    crate::secret::mask_registered_with_url(&e.to_string()),
                    delay.as_secs()
                );
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = tokio::signal::ctrl_c() => {
                    println!("\x1b[0m");
                    println!("\n\x1b[93m--- [LLM Retry Interrupted by Ctrl+C] ---\x1b[0m");
                    end_reason = EndReason::Interrupted;
                    break 'reasoning_loop;
                }
            }
        };
        llm_error_count = 0;
        dropped_tool_calls += request_info.dropped_tool_calls;

        // Guard: retry if the assistant returned no content and no tool calls.
        // `max_reasoning_empty_responses` stops the loop after N consecutive
        // empty responses (0 = unlimited retries).
        let has_content = !assistant_msg.content.trim().is_empty();
        let has_tools = assistant_msg.tool_calls.is_some();
        let empty = !has_content && !has_tools;

        // --- Resource accounting: build + record the call ---
        let tool_call_count = assistant_msg
            .tool_calls
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0);
        // Snapshot the previous input size before recording overwrites it.
        let prev_prompt_tokens = metrics.last_prompt_tokens;
        let record = LlmCallRecord {
            timestamp: jiff::Timestamp::now(),
            model: settings.llm_model.clone(),
            provider,
            call_label: call_label.to_string(),
            usage: usage_opt.clone().unwrap_or_default(),
            latency_ms: request_info.latency_ms,
            ttft_ms: request_info.ttft_ms,
            request_bytes: request_info.request_bytes,
            response_bytes: request_info.response_bytes,
            retry_count: empty_response_count as u32,
            status: if empty {
                CallStatus::Empty
            } else {
                CallStatus::Ok
            },
        };
        record_and_save(config, metrics, record, tool_call_count);

        if empty {
            empty_response_count += 1;
            let limit = settings.max_reasoning_empty_responses;
            let diag = empty_response_diag(&request_info, provider);
            if limit > 0 && empty_response_count >= limit as usize {
                if empty_response_count == 1 {
                    println!(
                        "\x1b[91m⚠️ {} returned an empty response (limit: {}). Stopping.{}\x1b[0m",
                        settings.llm_model, limit, diag
                    );
                } else {
                    println!(
                        "\x1b[91m⚠️ {} returned {} consecutive empty responses (limit: {}). Stopping.{}\x1b[0m",
                        settings.llm_model, empty_response_count, limit, diag
                    );
                }
                end_reason = EndReason::EmptyLimit;
                break 'reasoning_loop;
            }
            if limit > 0 {
                println!(
                    "\x1b[93m(Empty response from {}, retrying {}/{}...{})\x1b[0m",
                    settings.llm_model, empty_response_count, limit, diag
                );
            } else {
                println!(
                    "\x1b[93m(Empty response from {}, retrying {}...{})\x1b[0m",
                    settings.llm_model, empty_response_count, diag
                );
            }
            continue 'reasoning_loop;
        }
        empty_response_count = 0;

        // Clone the label first: push_message borrows session mutably.
        let label = session.label.clone();
        let last = session.push_message(assistant_msg.clone());
        // Was `let _ =` (swallowed). Propagate persistence errors now.
        persistence::append_message_to_session(&label, last).map_err(end_err)?;
        // Cache snapshot after assistant push but BEFORE tool pushes: drives
        // verbose-2 incremental display on the next `call_llm` (see Settings).
        settings.last_sent_count = session.messages.len();

        // Display timing (not in silent mode)
        let elapsed = llm_start.elapsed();
        if settings.verbose_level > 0 {
            let secs = elapsed.as_secs_f64();
            if secs >= 60.0 {
                println!(
                    "\x1b[90m[Time] {:.0}m {:.1}s\x1b[0m",
                    secs / 60.0,
                    secs % 60.0
                );
            } else {
                println!("\x1b[90m[Time] {:.1}s\x1b[0m", secs);
            }
        }

        // Accumulate and display statistics for each LLM call
        if let Some(usage) = &usage_opt {
            println!(
                "\x1b[90m[Tokens] {}\x1b[0m",
                format_token_line(usage, &metrics.totals, prev_prompt_tokens)
            );
            println!();
        } else {
            // No usage info captured - notify user
            println!("\x1b[90m[Tokens] (token info not available for this response)\x1b[0m");
            println!();
        }

        // Cut-off warning (same style as the max-turns notice).
        if let Some(reason) = request_info.finish_reason.as_deref()
            && is_truncated_finish_reason(reason)
        {
            eprintln!(
                "\x1b[93m⚠️ Output stopped early: token limit ({}) reached. Narrow the task or raise --max-output-tokens.\x1b[0m",
                settings.max_output_tokens
            );
        }

        if let Some(tool_calls) = assistant_msg.tool_calls {
            for call in tool_calls {
                // Normalize tool arguments: parse OpenAI's JSON string or use Ollama's JSON object directly.
                let (args, args_parse_error) = match &call.function.arguments {
                    serde_json::Value::String(s) => match serde_json::from_str(s) {
                        Ok(v) => (v, None),
                        Err(e) => (serde_json::Value::Null, Some(e.to_string())),
                    },
                    value => (value.clone(), None),
                };

                let pretty = settings.pretty_level > 0;
                let mut user_denied = false;

                // Display copies mask secrets; execution uses the raw args.
                let mut display_call = call.clone();
                match &mut display_call.function.arguments {
                    serde_json::Value::String(s) => *s = crate::secret::mask_registered_with_url(s),
                    value => crate::secret::mask_registered_with_url_json(value),
                }
                let mut display_args = args.clone();
                crate::secret::mask_registered_with_url_json(&mut display_args);

                // 0. Broken tool call diagnostic
                pretty::pretty_print_broken_tool_call(
                    &display_call,
                    &display_args,
                    args_parse_error.as_deref(),
                    &crate::secret::mask_registered_with_url(&assistant_msg.content),
                );

                // 1. Show tool call request (LLM to Application)
                println!("--- [TOOL EXECUTION REQUESTED] ---");
                println!("Tool: {}{}{}", C_YELLOW, call.function.name, RESET);
                if pretty {
                    println!("Args (truncated): {}", pretty::truncate(&display_args));
                } else {
                    println!("Args: {}{}{}", C_YELLOW, display_args, RESET);
                }

                // 2. Pretty print command
                if pretty {
                    pretty::pretty_print_command(&call.function.name, &display_args);
                }

                // 3. Confirm and execute
                let tool_result: serde_json::Value;

                let policy = crate::runtime::get();
                let tool_call_decision =
                    tools::confirm_execute_tool(&call.function.name, &args, &policy, |name| {
                        crate::session::tool_enabled(config, tool_policy, name)
                    })
                    .await;
                let tool_call_decision_reason = tool_call_decision.reason.as_deref().unwrap_or("");
                crate::applog::event(
                    if tool_call_decision.proceed {
                        "info"
                    } else {
                        "warn"
                    },
                    "tool_decision",
                    &[
                        ("tool", json!(call.function.name)),
                        (
                            "decision",
                            json!(if tool_call_decision.proceed {
                                "allow"
                            } else {
                                "deny"
                            }),
                        ),
                        ("kind", json!(format!("{:?}", tool_call_decision.kind))),
                        ("reason", json!(tool_call_decision_reason)),
                    ],
                );

                if !tool_call_decision.proceed {
                    match &tool_call_decision {
                        ToolRunDecision {
                            kind: ToolRunDecisionKind::UserCancel,
                            ..
                        } => {
                            println!(
                                "{}*{} Tool execution was canceled by user.",
                                C_YELLOW, RESET
                            );
                            tool_result = json!({"status": "denied", "message": "Tool execution skipped by user."});
                            user_denied = true;
                        }
                        ToolRunDecision {
                            kind: ToolRunDecisionKind::SystemError,
                            ..
                        } => {
                            println!(
                                "{}*{} Tool execution was canceled due to a system error: {}",
                                C_RED, RESET, tool_call_decision_reason
                            );
                            tool_result = json!({"status": "error", "message": format!("Tool execution skipped due to a system error: {}", tool_call_decision_reason)});
                        }
                        _ => {
                            println!(
                                "{}**{} Tool execution was canceled due to unknown app bug",
                                C_RED, RESET
                            );
                            tool_result = json!({"status": "error", "message": "unknown app bug"});
                        }
                    }
                } else {
                    match &tool_call_decision {
                        ToolRunDecision {
                            kind: ToolRunDecisionKind::UserConfirm,
                            ..
                        } => {
                            println!(
                                "     {} User-confirmed{}: {}{}",
                                C_GREEN, RESET, tool_call_decision_reason, RESET
                            );
                        }
                        ToolRunDecision {
                            kind: ToolRunDecisionKind::AutoConfirm,
                            ..
                        } => {
                            println!(
                                "     {} Auto-confirmed{}: {}{}",
                                C_MAGENTA, RESET, tool_call_decision_reason, RESET
                            );
                        }
                        _ => {
                            unreachable!("confirmed is true but decision is not a confirm variant")
                        }
                    }

                    // execute tool and get tool_result json for following steps
                    match tools::execute_tool(
                        &call.function.name,
                        &args,
                        &tool_context,
                        tool_call_decision.mini_python_mount,
                    )
                    .await
                    {
                        Ok(res) => {
                            println!("{}*{} Tool executed successfully.", C_GREEN, RESET);
                            let failed = res.get("status").and_then(|v| v.as_str())
                                == Some("error")
                                || res.get("error").is_some();
                            if failed {
                                let message = res
                                    .get("message")
                                    .or_else(|| res.get("error"))
                                    .map(|v| {
                                        v.as_str()
                                            .map(str::to_string)
                                            .unwrap_or_else(|| v.to_string())
                                    })
                                    .unwrap_or_default();
                                let message: String =
                                    crate::secret::mask_registered_with_url(&message)
                                        .chars()
                                        .take(512)
                                        .collect();
                                crate::applog::event(
                                    "error",
                                    "tool_error",
                                    &[
                                        ("tool", json!(call.function.name)),
                                        ("message", json!(message)),
                                    ],
                                );
                            }
                            tool_result = res;
                        }
                        Err(e) => {
                            crate::applog::error("tool_error", &e.to_string());
                            println!(
                                "{}*{} Tool execution failed: {}",
                                C_RED,
                                RESET,
                                crate::secret::mask_registered_with_url(&e.to_string())
                            );
                            tool_result = json!({"error": e.to_string()});
                        }
                    }
                }

                // Keep the raw result locally; registered secrets are masked when
                // the LLM request is built, and the display copy uses display masking.
                let tool_result_str = serde_json::to_string(&tool_result).unwrap();
                let mut display_result = tool_result.clone();
                crate::secret::mask_registered_with_url_json(&mut display_result);

                // 4. Pretty print result (only on Ok)
                if pretty && !user_denied {
                    pretty::pretty_print_result(
                        &call.function.name,
                        &display_result,
                        Some(&display_args),
                    );
                }

                // 5. Show tool call response (Application to LLM)
                let display_result_str = serde_json::to_string(&display_result).unwrap();
                if pretty {
                    println!(
                        "{}Tool Call Response: {}{}\n",
                        C_GRAY,
                        pretty::truncate(&display_result),
                        RESET
                    );
                } else {
                    println!("Tool Call Response: {}\n", display_result_str);
                }
                // Clone the label first: push_message borrows session mutably.
                let label = session.label.clone();
                let last = session.push_message(Message {
                    role: "tool".to_string(),
                    content: tool_result_str,
                    tool_call_id: Some(call.id.clone()),
                    tool_name: Some(call.function.name.clone()),
                    tool_call_decision: Some(tool_call_decision),
                    ..Default::default()
                });
                persistence::append_message_to_session(&label, last).map_err(end_err)?;
            }
            // Re-query LLM with tool execution results
            continue 'reasoning_loop;
        }
        // A truncated response whose tool call was dropped never ran the
        // intended action; report it instead of a clean completion.
        if request_info.dropped_tool_calls > 0
            && request_info
                .finish_reason
                .as_deref()
                .is_some_and(is_truncated_finish_reason)
        {
            end_reason = EndReason::Truncated;
        }
        break 'reasoning_loop;
    }
    let reason = match end_reason {
        EndReason::Completed => "completed",
        EndReason::LlmError => "llm-error",
        EndReason::Interrupted => "interrupted",
        EndReason::EmptyLimit => "empty",
        EndReason::MaxTurns => "max-turns",
        EndReason::Truncated => "truncated",
    };
    let mut line = format!("[END] turn: {}", reason);
    if dropped_tool_calls > 0 {
        line.push_str(&format!(
            " ({} tool call{} dropped)",
            dropped_tool_calls,
            if dropped_tool_calls == 1 { "" } else { "s" }
        ));
    }
    // Internal loops (job tasks, report condense) carry their session label;
    // the main dialogue does not.
    if call_label != "main" {
        line.push_str(&format!(" ({})", call_label));
    }
    println!("{}", line);
    Ok(end_reason)
}

/// LLM provider HTTP error, tagged so the retry loop can skip deterministic
/// 4xx responses (retrying them only wastes time and rate limit).
#[derive(Debug)]
pub(crate) struct LlmHttpError {
    pub(crate) status: reqwest::StatusCode,
    message: String,
}

impl LlmHttpError {
    /// Timeouts, rate limits, and 5xx are worth retrying; other 4xx are not.
    pub(crate) fn is_retryable(&self) -> bool {
        self.status == reqwest::StatusCode::REQUEST_TIMEOUT
            || self.status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || self.status.is_server_error()
    }
}

impl std::fmt::Display for LlmHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LlmHttpError {}

/// Format a failed-call error: status, raw response body, and the request
/// payload (truncated when long and verbose < 2).
fn api_error_msg(
    status: reqwest::StatusCode,
    body: &str,
    req_json: &str,
    verbose_lt_2: bool,
) -> anyhow::Error {
    let payload_display = if req_json.len() > 62 && verbose_lt_2 {
        let mut head = 30;
        while !req_json.is_char_boundary(head) {
            head += 1;
        }
        let mut tail_start = req_json.len().saturating_sub(30);
        while !req_json.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        format!(
            "{}...({}bytes)...{}",
            &req_json[..head],
            req_json.len(),
            &req_json[tail_start..]
        )
    } else {
        req_json.to_string()
    };
    anyhow::Error::new(LlmHttpError {
        status,
        message: format!(
            "API Error ({})\nResponse: {}\nRequest Payload: {}",
            status, body, payload_display
        ),
    })
}

pub(crate) async fn call_llm(
    config: &startup::Config,
    settings: &Settings,
    provider: LlmProvider,
    tool_policy: ToolPolicy,
    messages: &[Message],
    reasoning_turn: u32,
) -> Result<(Message, Option<Usage>, LlmRequestInfo)> {
    let client = reqwest::Client::new();
    let tools = tools::get_tool_definitions(
        config.db_type.as_deref(),
        cfg!(feature = "kb"),
        &crate::runtime::get(),
        |n| crate::session::tool_enabled(config, tool_policy, n),
    );
    let messages_vec = messages.to_vec();

    // Replaying signed thinking to the official API opts into `block_binding`:
    // a changed prefix drops the invalidated blocks instead of failing the
    // request. Gateways are excluded because they may not implement the option.
    let anthropic_block_binding = provider == LlmProvider::Anthropic
        && config
            .llm_url
            .to_ascii_lowercase()
            .contains("api.anthropic.com")
        && compat_provider::has_signed_thinking(&messages_vec);

    let mut req = ChatRequest {
        provider,
        model: settings.llm_model.clone(),
        max_output_tokens: settings.max_output_tokens as usize,
        messages: messages_vec,
        stream: true,
        tools,
        tool_result_format: config.tool_result_format,
        max_tokens_fallback: false,
        anthropic_block_binding,
    };
    // Mask registered secrets before any request body leaves the process.
    let mut req_value = req.to_provider_json()?;
    crate::secret::mask_registered_json(&mut req_value);
    let mut req_json = serde_json::to_string(&req_value)?;
    let mut request_bytes = req_json.len();
    let display_llm_url = crate::secret::mask_registered_with_url(&config.llm_url);

    // Debug output based on verbose_level
    match settings.verbose_level {
        3 | 4 => println!(
            "\x1b[90m--- [API REQUEST: {}] ---\n{}\x1b[0m",
            display_llm_url,
            crate::secret::mask_registered_with_url(&req_json)
        ),
        2 => {
            if settings.last_sent_count > 0 && settings.last_sent_count < req.messages.len() {
                let mut truncated_req = req.clone();
                truncated_req.messages =
                    truncated_req.messages[settings.last_sent_count..].to_vec();
                let trunc_json = serde_json::to_string(&truncated_req)?;
                println!(
                    "\x1b[90m--- [API REQUEST: {} (Verbose 2: Incremental)] ---\x1b[0m",
                    display_llm_url
                );
                println!(
                    "\x1b[92;2;3m... [{} messages omitted] ...\x1b[0m\n\x1b[90m{}\x1b[0m",
                    settings.last_sent_count,
                    crate::secret::mask_registered_with_url(&trunc_json)
                );
            } else {
                println!(
                    "\x1b[90m--- [API REQUEST: {}] ---\n{}\x1b[0m",
                    display_llm_url,
                    crate::secret::mask_registered_with_url(&req_json)
                );
            }
        }
        0 => {} // Verbose 0: Silent
        _ => {
            // Verbose 1+: Metadata
            println!(
                "\x1b[90m--- [API REQUEST: {}] (Content-Length: {}) ---\x1b[0m",
                display_llm_url,
                req_json.len()
            );
        }
    };

    // Turn budget display: [n/N], yellow when 5 or fewer remain.
    // Unlimited (0) shows nothing to avoid noise.
    let max_turns = config.max_reasoning_turns;
    let turn_mark = if max_turns == 0 {
        String::new()
    } else {
        let mark = format!(" [{}/{}]", reasoning_turn, max_turns);
        if max_turns.saturating_sub(reasoning_turn) <= 5 {
            format!("{}{}{}", C_YELLOW, mark, RESET)
        } else {
            mark
        }
    };
    println!(
        "... Waiting for response from {}{} (Ctrl+C to interrupt) ...",
        settings.llm_model, turn_mark
    );

    // Request builder with headers + auth; re-used by the max_tokens fallback retry.
    let apply_auth = |req_value: &serde_json::Value| {
        let builder = client
            .post(&config.llm_url)
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                format!("{}/{}", startup::APP_BIN_NAME, env!("CARGO_PKG_VERSION")),
            )
            .json(req_value);

        let builder = if let Some(api_key) = config.llm_api_key.as_deref() {
            let masked_key = "****".to_string();

            if provider == LlmProvider::Anthropic {
                if settings.verbose_level >= 1 {
                    println!(
                        "{}[AUTH: x-api-key] masked: {}{}",
                        C_DIM_GRAY, masked_key, RESET
                    );
                }
                builder
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01")
            } else {
                if settings.verbose_level >= 1 {
                    println!(
                        "{}[AUTH: Authorization/Bearer] masked: Bearer {}{}",
                        C_DIM_GRAY, masked_key, RESET
                    );
                }
                builder.header("Authorization", format!("Bearer {}", api_key))
            }
        } else {
            builder
        };

        // `thinking.block_binding` is beta-gated; send the header on every
        // request that carries the option (including retries).
        let builder = if anthropic_block_binding {
            builder.header("anthropic-beta", "thinking-binding-controls-2026-08-01")
        } else {
            builder
        };

        // OpenCode expects a stable session ID in `x-opencode-session` for
        // routing and prompt caching.
        if compat_provider::is_opencode_url(&config.llm_url)
            && let Some(sid) = messages
                .first()
                .map(|m| m.session_id.as_str())
                .filter(|s| !s.is_empty())
        {
            if settings.verbose_level >= 1 {
                println!(
                    "{}[SESSION: x-opencode-session] {}{}",
                    C_DIM_GRAY, sid, RESET
                );
            }
            builder.header("x-opencode-session", sid)
        } else {
            builder
        }
    };

    // Measure request-send to stream-completion latency.
    let mut send_start = std::time::Instant::now();
    let mut res = apply_auth(&req_value).send().await?;

    if !res.status().is_success() {
        let mut status = res.status();
        let mut body = res
            .text()
            .await
            .unwrap_or_else(|_| "Could not read body".to_string());

        // Legacy OpenAI models reject `max_completion_tokens` (400): retry once
        // with `max_tokens` (failure paths return so `res` stays valid).
        if provider == LlmProvider::OpenAi
            && !req.max_tokens_fallback
            && status == reqwest::StatusCode::BAD_REQUEST
            && body.contains("max_completion_tokens")
        {
            req.max_tokens_fallback = true;
            req_value = req.to_provider_json()?;
            crate::secret::mask_registered_json(&mut req_value);
            req_json = serde_json::to_string(&req_value)?;
            request_bytes = req_json.len();
            send_start = std::time::Instant::now();
            if settings.verbose_level >= 1 {
                println!(
                    "\x1b[93m[Fallback] 'max_completion_tokens' rejected (400); retrying with 'max_tokens'.{}",
                    RESET
                );
            }
            if settings.verbose_level >= 2 {
                println!(
                    "\x1b[90m--- [API REQUEST: {} (Fallback: max_tokens)] ---\n{}\x1b[0m",
                    display_llm_url,
                    crate::secret::mask_registered_with_url(&req_json)
                );
            }
            res = apply_auth(&req_value).send().await?;
            if !res.status().is_success() {
                status = res.status();
                body = res
                    .text()
                    .await
                    .unwrap_or_else(|_| "Could not read body".to_string());
                return Err(api_error_msg(
                    status,
                    &body,
                    &req_json,
                    settings.verbose_level < 2,
                ));
            }
        } else {
            return Err(api_error_msg(
                status,
                &body,
                &req_json,
                settings.verbose_level < 2,
            ));
        }
    }
    let mut full_message = Message {
        role: "assistant".to_string(),
        model: Some(settings.llm_model.clone()),
        ..Default::default()
    };

    let stream = res.bytes_stream();
    tokio::pin!(stream);
    let mut is_thinking = false;
    let mut usage_captured: Option<Usage> = None;
    let mut has_started_content = false;
    // Time to first received chunk (measurement only; no behavior change).
    let mut ttft_ms: Option<u128> = None;
    // Raw bytes received across chunks (SSE overhead included).
    let mut response_bytes: usize = 0;
    let mut anth_tool_index = 0;
    // Anthropic only: preserve the raw assistant content blocks (incl. the
    // opaque thinking signatures) so they can be replayed verbatim.
    let mut anth_blocks = compat_provider::AnthropicBlockAccumulator::default();
    let mut used_nonstandard_format = false;
    // Per-call stream health, reported on empty responses (verbose >= 1).
    let mut done_seen = false;
    let mut finish_reason: Option<String> = None;
    let mut backend_error: Option<String> = None;
    let mut sse_parse_errors: u32 = 0;
    let mut sse_utf8_errors: u32 = 0;

    // Buffer raw bytes because chunk boundaries may split multi-byte
    // UTF-8 characters. We only decode to str once a complete line
    // (terminated by \n, which is always a safe UTF-8 boundary) is available.
    let mut line_buf: Vec<u8> = Vec::new();

    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result?;
        if ttft_ms.is_none() {
            ttft_ms = Some(send_start.elapsed().as_millis());
        }
        response_bytes += chunk.len();
        line_buf.extend_from_slice(&chunk);

        // Drain complete lines (ending with \n) from the buffer.
        // Partial lines are kept in line_buf for the next chunk.
        while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes = &line_buf[..nl];
            let line = match std::str::from_utf8(line_bytes) {
                Ok(s) => s.trim().to_string(),
                Err(e) => {
                    sse_utf8_errors += 1;
                    if settings.verbose_level >= 1 {
                        println!("\x1b[93m[SSE UTF-8 Error] Skipping line: {}\x1b[0m", e);
                    }
                    line_buf.drain(..=nl);
                    continue;
                }
            };
            line_buf.drain(..=nl);
            if line.is_empty() {
                continue;
            }

            // SSE protocol lines (RFC 7320): event-type ("event:" prefix) and
            // comments (":" prefix). Both must be silently ignored by the client.
            if line.starts_with("event:") || line.starts_with(":") {
                if settings.verbose_level >= 4 {
                    println!(
                        "\x1b[90m[SSE] {}\x1b[0m",
                        crate::secret::mask_registered_with_url(&line)
                    );
                }
                continue;
            }

            let mut payload = line.as_str();
            // Handle OpenAI-compatible SSE prefix (with or without space after colon)
            if let Some(rest) = payload.strip_prefix("data:") {
                payload = rest.trim_start();
            }
            if payload == "[DONE]" {
                done_seen = true;
                break;
            }

            if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(payload) {
                // Terminal-event detection must run on the RAW event: the
                // provider conversions below strip the event `type` field.
                if is_provider_stream_end(provider, &json) {
                    done_seen = true;
                }
                // Convert provider events to the internal OpenAI delta format
                match provider {
                    LlmProvider::Anthropic => {
                        anth_blocks.handle(&json);
                        json = convert_anth_to_openai_format(json, &mut anth_tool_index);
                    }
                    LlmProvider::OpenAiResponses => {
                        json =
                            compat_provider::convert_openai_responses_event_to_openai_format(json);
                    }
                    LlmProvider::OpenAi | LlmProvider::Ollama => {}
                }
                // Normalize non-OpenAI tool call format (name/arguments at top level -> function wrapper)
                used_nonstandard_format |= compat_resilience::normalize_tool_call_format(&mut json);

                // 0. Verbose 4: Display all raw SSE lines
                if settings.verbose_level >= 4 {
                    println!(
                        "\x1b[90m[SSE] {}\x1b[0m",
                        crate::secret::mask_registered_with_url(payload)
                    );
                }

                // 0. Process Usage (Handle OpenAI format or Ollama native)
                compat_provider::accumulate_usage(&json, &mut usage_captured);

                let msg_base = extract_msg_base(&json);

                // Always capture (only the print is gated): feeds the cut-off
                // warning and empty-response diagnostics in silent mode too.
                let backend_msg =
                    capture_chunk_diagnostics(&json, &mut finish_reason, &mut backend_error);
                if settings.verbose_level >= 1
                    && let Some(msg) = backend_msg
                {
                    println!(
                        "\x1b[91m[Backend Error] {}\x1b[0m",
                        crate::secret::mask_registered_with_url(&msg)
                    );
                }

                // 0.5 Verbose 3: Display raw SSE line for tool_call deltas
                if settings.verbose_level == 3 {
                    let has_tool_calls = msg_base
                        .get("tool_calls")
                        .and_then(|v| v.as_array())
                        .is_some_and(|a| !a.is_empty());
                    if has_tool_calls {
                        println!(
                            "\x1b[90m[TOOL RAW] {}\x1b[0m",
                            crate::secret::mask_registered_with_url(payload)
                        );
                    }
                }

                // 1. Process Reasoning (Thinking) - Supports both 'reasoning_content' and 'reasoning'
                let reasoning_val = msg_base
                    .get("reasoning_content")
                    .or_else(|| msg_base.get("reasoning"));

                if let Some(reasoning) = reasoning_val.and_then(|v| v.as_str())
                    && !reasoning.is_empty()
                {
                    if !is_thinking {
                        print!("\n{}[Thinking]\n", C_DIM_GREEN);
                        is_thinking = true;
                    }
                    print!("{}", reasoning);
                    io::stdout().flush()?;
                    full_message
                        .reasoning_content
                        .get_or_insert_with(String::new)
                        .push_str(reasoning);
                }

                // 2. Process Content (OpenAI: fall back to `refusal`).
                if let Some(content) = openai_content_or_refusal(provider, msg_base) {
                    if is_thinking {
                        println!("\x1b[0m\n"); // End italics/gray and add space
                        is_thinking = false;
                    }
                    if !has_started_content {
                        print!("Assistant > ");
                        io::stdout().flush()?;
                        has_started_content = true;
                    }
                    print!("{}", content);
                    io::stdout().flush()?;

                    full_message.content.push_str(content);
                }

                // 3. Process Tool Calls
                if let Some(calls) = msg_base.get("tool_calls").and_then(|v| v.as_array()) {
                    let tool_calls = full_message.tool_calls.get_or_insert_with(Vec::new);
                    merge_tool_call_delta(tool_calls, calls, 0, true);
                }
            } else if let Err(e) = serde_json::from_str::<serde_json::Value>(payload) {
                sse_parse_errors += 1;
                if settings.verbose_level >= 1 {
                    let preview: String = crate::secret::mask_registered_with_url(payload)
                        .chars()
                        .take(120)
                        .collect();
                    println!(
                        "\x1b[93m[SSE Parse Warning] Skipping unparseable line: {} ({})\x1b[0m",
                        preview, e
                    );
                }
            }
        }
    }

    // Drain any remaining data in the buffer (the final line may lack a trailing \n).
    // This is a defensive edge case: standard SSE always terminates lines with \n,
    // but non-conforming servers or truncated streams could leave trailing data.
    let remainder = std::str::from_utf8(&line_buf).unwrap_or("").trim();
    if !remainder.is_empty() {
        let mut payload = remainder;
        if !payload.starts_with("event:") {
            if let Some(rest) = payload.strip_prefix("data:") {
                payload = rest.trim_start();
            }
            if payload == "[DONE]" {
                done_seen = true;
            } else if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(payload) {
                // See the main loop: terminal detection runs on the raw event.
                if is_provider_stream_end(provider, &json) {
                    done_seen = true;
                }
                match provider {
                    LlmProvider::Anthropic => {
                        anth_blocks.handle(&json);
                        json = convert_anth_to_openai_format(json, &mut anth_tool_index);
                    }
                    LlmProvider::OpenAiResponses => {
                        json =
                            compat_provider::convert_openai_responses_event_to_openai_format(json);
                    }
                    LlmProvider::OpenAi | LlmProvider::Ollama => {}
                }
                used_nonstandard_format |= compat_resilience::normalize_tool_call_format(&mut json);
                compat_provider::accumulate_usage(&json, &mut usage_captured);

                // Always capture: see the streaming loop above.
                let backend_msg =
                    capture_chunk_diagnostics(&json, &mut finish_reason, &mut backend_error);
                if settings.verbose_level >= 1
                    && let Some(msg) = backend_msg
                {
                    println!(
                        "\x1b[91m[Backend Error] {}\x1b[0m",
                        crate::secret::mask_registered_with_url(&msg)
                    );
                }

                let msg_base = extract_msg_base(&json);

                if let Some(reasoning) = msg_base
                    .get("reasoning_content")
                    .or_else(|| msg_base.get("reasoning"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    full_message
                        .reasoning_content
                        .get_or_insert_with(String::new)
                        .push_str(reasoning);
                }
                if let Some(content) = openai_content_or_refusal(provider, msg_base) {
                    full_message.content.push_str(content);
                }
                if let Some(calls) = msg_base.get("tool_calls").and_then(|v| v.as_array()) {
                    let tool_calls = full_message.tool_calls.get_or_insert_with(Vec::new);
                    let default_index = tool_calls.len();
                    merge_tool_call_delta(tool_calls, calls, default_index, false);
                }
            }
        }
    }

    // Post-process tool_calls assembled from SSE streaming:
    // - Fill in missing id/function.name (infer from args for index 0)
    // - Filter out unrecoverable calls (empty name or unparseable arguments)
    if provider == LlmProvider::Anthropic {
        let blocks = anth_blocks.into_blocks();
        // Keep the raw record only when it carries replayable thinking;
        // otherwise it would duplicate text/tool arguments in the session JSONL.
        if compat_provider::blocks_have_replayable_thinking(&blocks) {
            full_message.content_blocks = blocks;
        }
    }
    let mut dropped_tool_calls = 0usize;
    if let Some(tool_calls) = &mut full_message.tool_calls {
        let before = tool_calls.len();
        post_process_tool_calls(
            tool_calls,
            &tools::get_tool_definitions(
                config.db_type.as_deref(),
                cfg!(feature = "kb"),
                &crate::runtime::get(),
                |n| crate::session::tool_enabled(config, tool_policy, n),
            ),
        );
        dropped_tool_calls = before.saturating_sub(tool_calls.len());
        // If all tool calls were filtered out, set back to None
        // to avoid serializing an empty array which APIs reject.
        if tool_calls.is_empty() {
            full_message.tool_calls = None;
        }
    }

    // A stream that stops without its provider's normal terminal event was
    // cut short or is non-conforming (e.g. the connection was dropped).
    if !done_seen && settings.verbose_level >= 1 {
        println!(
            "\x1b[93m[SSE] stream ended without {} ({} bytes received) - connection may have been cut\x1b[0m",
            provider_stream_end_name(provider),
            response_bytes
        );
    }

    if is_thinking {
        println!("\x1b[0m\n");
    }

    if has_started_content {
        println!();
    } else {
        let has_tool = full_message
            .tool_calls
            .as_ref()
            .is_some_and(|v| !v.is_empty());
        let has_reasoning = full_message
            .reasoning_content
            .as_ref()
            .is_some_and(|r| !r.trim().is_empty());

        match (has_tool, has_reasoning) {
            (true, true) => println!("Assistant > [Tool Call] (after reasoning)"),
            (true, false) => println!("Assistant > [Tool Call]"),
            (false, true) => println!("Assistant > (Thought only)"),
            (false, false) => {
                if full_message.reasoning_content.is_none() {
                    println!("Assistant > (No response - reasoning not supported)");
                } else {
                    println!("Assistant > (No response)");
                }
            }
        }
        if used_nonstandard_format {
            println!(
                "\x1b[93m(Warning: tool call fields (name/arguments) at top level, not inside 'function'. \
                 Assuming non-OpenAI format)\x1b[0m"
            );
        }
    }

    println!();

    let latency_ms = send_start.elapsed().as_millis();
    Ok((
        full_message,
        usage_captured,
        LlmRequestInfo {
            latency_ms,
            ttft_ms: ttft_ms.unwrap_or(0),
            request_bytes,
            response_bytes,
            done_seen,
            finish_reason,
            backend_error,
            sse_parse_errors,
            sse_utf8_errors,
            dropped_tool_calls,
        },
    ))
}

#[cfg(test)]
#[path = "tests/reasoning_test.rs"]
mod tests;
