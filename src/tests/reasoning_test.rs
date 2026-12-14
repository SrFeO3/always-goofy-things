//! Tests for `src/reasoning.rs`: tool-run regression guard.
//!
//! The per-call accounting/formatting logic lives in `llm_stats.rs` and is
//! tested in `llm_stats_test.rs`; these tests only guard that the tool path
//! fed by the reasoning loop keeps working.

// --------------------------------------------------------------------------
// Tool-run regression guard (spec step 0): tool definitions and representative
// executions must keep working; the accounting feature must not disturb them.
// --------------------------------------------------------------------------

#[tokio::test]
async fn test_tool_smoke_read_file_and_grep() {
    // Register the package root as the workspace root (OnceLock, first call
    // wins, matching the other tool tests) so path validation works.
    crate::tools::set_workspace_root(std::env::current_dir().unwrap_or_else(|_| ".".into()));
    // Tool paths are validated against the workspace root; create the probe
    // inside the project with a CWD-relative path and clean up on drop.
    let dirname = format!("._smtool_{}", std::process::id());
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = Cleanup(dirname.clone());
    std::fs::create_dir_all(&dirname).unwrap();
    let probe = format!("{}/probe.txt", dirname);
    std::fs::write(&probe, "unique_probe_token_42\n").unwrap();

    // get_tool_definitions exposes the standard toolset.
    let defs =
        crate::tools::get_tool_definitions(None, false, &crate::runtime::Policy::default(), |_| {
            true
        });
    assert!(!defs.is_empty());
    let names = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"search_text"));

    // read_file reads a text file.
    let context = crate::tools::ToolExecutionContext::new(None, None, None, |_| true);
    let res = crate::tools::execute_tool(
        "read_file",
        &serde_json::json!({ "path": probe }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert!(res.to_string().contains("unique_probe_token_42"));

    // search_text finds the token in the temp dir.
    let res = crate::tools::execute_tool(
        "search_text",
        &serde_json::json!({ "pattern": "unique_probe_token_42", "path": dirname }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert!(res.to_string().contains("unique_probe_token_42"));
}

#[test]
fn test_truncated_finish_reason_matching() {
    // Token-limit stops across providers; Ollama appends " (ollama)",
    // Responses reports "max_output_tokens".
    for hit in [
        "length",
        "LENGTH",
        "length (ollama)",
        "max_tokens",
        "MAX_TOKENS",
        "max_output_tokens (responses)",
    ] {
        assert!(super::is_truncated_finish_reason(hit), "must match {hit}");
    }
    // Normal stops, tool calls, filters, and bare abnormal states.
    for miss in [
        "stop",
        "end_turn",
        "tool_calls",
        "content_filter",
        "incomplete (responses)",
        "",
    ] {
        assert!(
            !super::is_truncated_finish_reason(miss),
            "must not match {miss}"
        );
    }
}

#[tokio::test]
async fn test_tool_smoke_disabled_tool_refused() {
    // Defense in depth: disabled tools must be refused even if called.
    let context = crate::tools::ToolExecutionContext::new(None, None, None, |_| false);
    let res = crate::tools::execute_tool(
        "read_file",
        &serde_json::json!({ "path": "._smtool_disabled_probe.txt" }),
        &context,
        None,
    )
    .await;
    assert!(res.is_err());
}

#[test]
fn test_api_error_msg_multibyte_payload() {
    // Regression: head/tail payload slicing used raw byte offsets, which
    // panicked when the JSON contained multi-byte text (e.g. Japanese).
    let req_json = format!(r#"{{"content": "{}"}}"#, "あ".repeat(40));
    let err =
        crate::reasoning::api_error_msg(reqwest::StatusCode::BAD_REQUEST, "boom", &req_json, true);
    let msg = err.to_string();
    assert!(msg.contains("...("), "got: {}", msg);
    assert!(msg.contains("bytes)..."), "got: {}", msg);
    assert!(msg.contains('あ'), "payload must be kept: {}", msg);
    assert!(!msg.contains('\u{FFFD}'), "no split chars: {}", msg);
}

#[test]
fn test_api_error_retry_classification() {
    for (status, retryable) in [
        (reqwest::StatusCode::BAD_REQUEST, false),
        (reqwest::StatusCode::UNAUTHORIZED, false),
        (reqwest::StatusCode::FORBIDDEN, false),
        (reqwest::StatusCode::NOT_FOUND, false),
        (reqwest::StatusCode::UNPROCESSABLE_ENTITY, false),
        (reqwest::StatusCode::REQUEST_TIMEOUT, true),
        (reqwest::StatusCode::TOO_MANY_REQUESTS, true),
        (reqwest::StatusCode::INTERNAL_SERVER_ERROR, true),
        (reqwest::StatusCode::BAD_GATEWAY, true),
        (reqwest::StatusCode::SERVICE_UNAVAILABLE, true),
    ] {
        let err = crate::reasoning::api_error_msg(status, "x", "{}", true);
        let api = err
            .downcast_ref::<crate::reasoning::LlmHttpError>()
            .expect("API errors must be tagged");
        assert_eq!(api.is_retryable(), retryable, "status {status}");
    }
}

#[test]
fn test_extract_backend_error_shapes() {
    use serde_json::json;
    let e = |v: serde_json::Value| crate::reasoning::extract_backend_error(&v);
    assert_eq!(e(json!({ "error": "boom" })), Some("boom".to_string()));
    assert_eq!(
        e(json!({ "error": { "message": "model not loaded", "code": 100 } })),
        Some("model not loaded".to_string())
    );
    // Normal streaming chunks must never be misdetected.
    assert_eq!(
        e(json!({ "choices": [{ "delta": { "content": "hi" } }] })),
        None
    );
    assert_eq!(e(json!({ "error": null })), None);
    assert_eq!(e(json!({ "done": true })), None);
}

#[test]
fn test_capture_chunk_diagnostics_first_wins() {
    use serde_json::json;
    let mut fr: Option<String> = None;
    let mut be: Option<String> = None;
    // OpenAI finish_reason (`choices[0].finish_reason`) is captured.
    assert_eq!(
        crate::reasoning::capture_chunk_diagnostics(
            &json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
            &mut fr,
            &mut be,
        ),
        None
    );
    assert_eq!(fr.as_deref(), Some("stop"));
    // The first backend error is returned / stored; `finish_reason` is kept.
    assert_eq!(
        crate::reasoning::capture_chunk_diagnostics(
            &json!({ "error": { "message": "model not loaded" } }),
            &mut fr,
            &mut be,
        ),
        Some("model not loaded".to_string())
    );
    assert_eq!(fr.as_deref(), Some("stop"));
    assert_eq!(be.as_deref(), Some("model not loaded"));
    // Later backend errors must not overwrite the first one.
    assert_eq!(
        crate::reasoning::capture_chunk_diagnostics(
            &json!({ "error": "second" }),
            &mut fr,
            &mut be,
        ),
        None
    );
    assert_eq!(be.as_deref(), Some("model not loaded"));
    // Ollama native `done_reason` fallback.
    let mut fr2: Option<String> = None;
    let mut be2: Option<String> = None;
    assert_eq!(
        crate::reasoning::capture_chunk_diagnostics(
            &json!({ "done": true, "done_reason": "length" }),
            &mut fr2,
            &mut be2,
        ),
        None
    );
    assert_eq!(fr2.as_deref(), Some("length (ollama)"));
}

#[test]
fn test_empty_response_diag_compact() {
    use crate::llm_stats::LlmRequestInfo;
    let ri = |done_seen: bool,
              finish_reason: Option<String>,
              backend_error: Option<String>,
              sse_parse_errors: u32,
              sse_utf8_errors: u32| LlmRequestInfo {
        latency_ms: 1,
        ttft_ms: 1,
        request_bytes: 1,
        response_bytes: 1,
        done_seen,
        finish_reason,
        backend_error,
        sse_parse_errors,
        sse_utf8_errors,
        dropped_tool_calls: 0,
    };
    // A cleanly empty response carries no diagnostics.
    assert_eq!(
        crate::reasoning::empty_response_diag(
            &ri(true, None, None, 0, 0),
            crate::compat_provider::LlmProvider::OpenAi
        ),
        ""
    );
    // Truncated stream + finish reason + backend error are all reported.
    let d = crate::reasoning::empty_response_diag(
        &ri(
            false,
            Some("stop".to_string()),
            Some("model not loaded".to_string()),
            2,
            1,
        ),
        crate::compat_provider::LlmProvider::OpenAi,
    );
    assert!(d.contains("finish_reason=stop"));
    assert!(d.contains("stream ended without [DONE]"));
    assert!(d.contains("2 unparseable line(s)"));
    assert!(d.contains("1 invalid-UTF-8 line(s)"));
    assert!(d.contains("backend error: model not loaded"));
    // Each provider reports its own terminal event name.
    assert_eq!(
        crate::reasoning::empty_response_diag(
            &ri(false, None, None, 0, 0),
            crate::compat_provider::LlmProvider::OpenAiResponses
        ),
        " (stream ended without response.completed)"
    );
    assert_eq!(
        crate::reasoning::empty_response_diag(
            &ri(false, None, None, 0, 0),
            crate::compat_provider::LlmProvider::Anthropic
        ),
        " (stream ended without message_stop)"
    );
    assert_eq!(
        crate::reasoning::empty_response_diag(
            &ri(false, None, None, 0, 0),
            crate::compat_provider::LlmProvider::Ollama
        ),
        " (stream ended without done: true)"
    );
}

// --------------------------------------------------------------------------
// OpenAI `refusal` fallback (text in `refusal` while `content` is empty).
// --------------------------------------------------------------------------

#[test]
fn test_openai_refusal_used_when_content_empty() {
    let msg_base = serde_json::json!({
        "content": null,
        "refusal": "I can't help with that."
    });
    assert_eq!(
        crate::reasoning::openai_content_or_refusal(
            crate::compat_provider::LlmProvider::OpenAi,
            &msg_base
        ),
        Some("I can't help with that.")
    );
}

#[test]
fn test_openai_content_preferred_over_refusal() {
    let msg_base = serde_json::json!({
        "content": "Partial answer",
        "refusal": "I can't help with that."
    });
    assert_eq!(
        crate::reasoning::openai_content_or_refusal(
            crate::compat_provider::LlmProvider::OpenAi,
            &msg_base
        ),
        Some("Partial answer")
    );
}

#[test]
fn test_refusal_ignored_outside_openai_provider() {
    let msg_base = serde_json::json!({ "content": null, "refusal": "I can't help with that." });
    for provider in [
        crate::compat_provider::LlmProvider::Ollama,
        crate::compat_provider::LlmProvider::Anthropic,
    ] {
        assert_eq!(
            crate::reasoning::openai_content_or_refusal(provider, &msg_base),
            None
        );
    }
}

#[test]
fn test_empty_refusal_ignored() {
    let msg_base = serde_json::json!({ "content": null, "refusal": "   " });
    assert_eq!(
        crate::reasoning::openai_content_or_refusal(
            crate::compat_provider::LlmProvider::OpenAi,
            &msg_base
        ),
        None
    );
}

#[test]
fn test_provider_stream_end_detection() {
    let done_true = serde_json::json!({ "done": true, "done_reason": "stop" });
    let done_false = serde_json::json!({ "done": false });
    assert!(crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::Ollama,
        &done_true
    ));
    assert!(!crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::Ollama,
        &done_false
    ));

    let stop = serde_json::json!({ "type": "message_stop" });
    let delta =
        serde_json::json!({ "type": "content_block_delta", "delta": { "type": "text_delta" } });
    assert!(crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::Anthropic,
        &stop
    ));
    assert!(!crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::Anthropic,
        &delta
    ));

    // OpenAI ends via the inline `data: [DONE]` handling.
    assert!(!crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::OpenAi,
        &done_true
    ));

    // OpenAI Responses ends via the `response.completed` event (raw payload),
    // or via `response.incomplete` when generation ended abnormally.
    let completed =
        serde_json::json!({ "type": "response.completed", "response": { "status": "completed" } });
    let incomplete = serde_json::json!({
        "type": "response.incomplete",
        "response": { "status": "incomplete", "incomplete_details": { "reason": "max_output_tokens" } }
    });
    let text_delta = serde_json::json!({ "type": "response.output_text.delta", "delta": "hi" });
    assert!(crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::OpenAiResponses,
        &completed
    ));
    assert!(crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::OpenAiResponses,
        &incomplete
    ));
    assert!(!crate::reasoning::is_provider_stream_end(
        crate::compat_provider::LlmProvider::OpenAiResponses,
        &text_delta
    ));
}

// --------------------------------------------------------------------------
// LLM error retry backoff (P1-5).
// --------------------------------------------------------------------------

#[test]
fn llm_error_backoff_is_exponential_and_capped() {
    use std::time::Duration;
    let secs: Vec<u64> = (1..=8)
        .map(|n| crate::reasoning::llm_error_backoff(n).as_secs())
        .collect();
    // 1, 2, 4, 8, 16, 30 (cap), 30, 30
    assert_eq!(secs, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    assert_eq!(
        crate::reasoning::llm_error_backoff(0),
        Duration::from_secs(1)
    );
}
