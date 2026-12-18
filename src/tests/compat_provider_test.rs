use super::*;
use crate::model::{FunctionCall, ToolCall};
use serde_json::json;

// ------------------------------------------------------------------
// Anthropic image conversion tests
// ------------------------------------------------------------------

#[test]
fn test_anthropic_converts_image_url_to_image_source() {
    let msg = json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "Describe this image"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
        ]
    });
    let result = convert_message_for_anthropic(&msg);

    assert_eq!(result["role"], "user");
    let blocks = result["content"]
        .as_array()
        .expect("content should be array");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["type"], "base64");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    assert_eq!(blocks[1]["source"]["data"], "iVBORw0KGgo=");
}

#[test]
fn test_anthropic_passes_text_only_user_message_unchanged() {
    let msg = json!({
        "role": "user",
        "content": "Hello, world!"
    });
    let result = convert_message_for_anthropic(&msg);
    assert_eq!(result, msg);
}

#[test]
fn test_anthropic_user_with_text_only_blocks_passes_through() {
    let msg = json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "Query"},
            {"type": "text", "text": "<attached_file path=\"f.txt\">content</attached_file>"}
        ]
    });
    let result = convert_message_for_anthropic(&msg);
    assert_eq!(result["role"], "user");
    let blocks = result["content"].as_array().expect("should be array");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "text");
}

// ------------------------------------------------------------------
// ------------------------------------------------------------------
// Anthropic message_delta: stop_reason must survive as finish_reason
// ------------------------------------------------------------------

#[test]
fn test_anthropic_message_delta_keeps_stop_reason_and_usage() {
    // A cut-off response: usage for accounting plus max_tokens for the
    // cut-off warning downstream.
    let event = json!({
        "type": "message_delta",
        "delta": { "stop_reason": "max_tokens" },
        "usage": { "output_tokens": 100 }
    });
    let converted = convert_anth_to_openai_format(event, &mut 0);
    assert_eq!(
        converted["usage"],
        json!({ "prompt_tokens": 0, "completion_tokens": 100 })
    );
    assert_eq!(
        converted["choices"][0]["finish_reason"],
        json!("max_tokens")
    );
}

#[test]
fn test_anthropic_message_delta_without_usage_keeps_stop_reason() {
    // stop_reason alone (no usage block) must still surface.
    let event = json!({
        "type": "message_delta",
        "delta": { "stop_reason": "end_turn" }
    });
    let converted = convert_anth_to_openai_format(event, &mut 0);
    assert_eq!(converted["choices"][0]["finish_reason"], json!("end_turn"));
    assert!(converted.get("usage").is_none());
}

// Ollama image extraction tests
// ------------------------------------------------------------------

#[test]
fn test_ollama_extracts_images_and_collapses_content() {
    let msgs = vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "What is this?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,ABC123"}}
        ]
    })];
    let result = convert_messages_for_ollama(msgs);
    let msg = &result[0];

    assert_eq!(msg["role"], "user");
    assert_eq!(msg["content"], "What is this?");
    let images = msg["images"].as_array().expect("images should be array");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0], "ABC123");
}

#[test]
fn test_ollama_text_only_blocks_collapse_to_string() {
    let msgs = vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "Query"},
            {"type": "text", "text": "<attached_file path=\"f.txt\">content</attached_file>"}
        ]
    })];
    let result = convert_messages_for_ollama(msgs);
    let msg = &result[0];

    assert_eq!(msg["role"], "user");
    // Two text blocks joined by newline
    assert!(msg["content"].as_str().unwrap().contains("Query"));
    assert!(msg["content"].as_str().unwrap().contains("attached_file"));
    // No images field
    assert!(msg.get("images").is_none());
}

#[test]
fn test_ollama_plain_string_unchanged() {
    let msgs = vec![json!({
        "role": "user",
        "content": "Hello"
    })];
    let result = convert_messages_for_ollama(msgs);
    // Plain string content is not an array -> function skips it
    assert_eq!(result[0]["content"], "Hello");
    assert!(result[0].get("images").is_none());
}

#[test]
fn test_ollama_non_user_messages_untouched() {
    let msgs = vec![
        json!({"role": "system", "content": "You are helpful"}),
        json!({"role": "assistant", "content": "Sure!"}),
    ];
    let result = convert_messages_for_ollama(msgs);
    assert_eq!(result[0]["content"], "You are helpful");
    assert_eq!(result[1]["content"], "Sure!");
}

// ------------------------------------------------------------------
// OpenAI document -> image_url conversion tests
// ------------------------------------------------------------------

#[test]
fn test_openai_converts_document_to_file() {
    let msgs = vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "Analyze this"},
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "PDF123"}}
        ]
    })];
    let result = convert_messages_for_openai(msgs);
    let msg = &result[0];

    assert_eq!(msg["role"], "user");
    let blocks = msg["content"].as_array().expect("content should be array");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "file");
    assert_eq!(
        blocks[1]["file"]["file_data"],
        "data:application/pdf;base64,PDF123"
    );
}

#[test]
fn test_openai_passes_non_document_blocks_unchanged() {
    let msgs = vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "Query"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,ABC"}}
        ]
    })];
    let result = convert_messages_for_openai(msgs);
    let msg = &result[0];
    let blocks = msg["content"].as_array().expect("content should be array");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image_url");
    assert_eq!(blocks[1]["image_url"]["url"], "data:image/png;base64,ABC");
}

// ------------------------------------------------------------------
// Golden request-payload snapshots + measurement-junk guards
// ------------------------------------------------------------------
//
// These tests pin the provider request payloads byte-for-byte so that the
// resource-accounting feature can never change what is sent to the LLM (or
// leak measurement keys into it). `include_usage` in the OpenAI payload is a
// pre-existing request stream option, not measurement data.

/// Deterministic request used by the golden / no-junk tests.
fn sample_request(provider: LlmProvider) -> ChatRequest {
    let messages = vec![
        Message {
            role: "system".to_string(),
            content: "You are a helpful assistant.".to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "Hello".to_string(),
            ..Default::default()
        },
    ];
    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file",
            "parameters": {
                "type": "object",
                "properties": { "path": { "type": "string" } }
            }
        }
    })];
    ChatRequest {
        provider,
        model: "gpt-4o".to_string(),
        max_output_tokens: 100,
        tools,
        stream: true,
        messages,
        tool_result_format: ToolResultFormat::JsonString,
        max_tokens_fallback: false,
        anthropic_block_binding: false,
    }
}

fn request_json(provider: LlmProvider) -> String {
    serde_json::to_string(&sample_request(provider).to_provider_json().unwrap()).unwrap()
}

/// Golden snapshots: provider payloads must match the fixtures byte-for-byte.
#[test]
fn test_golden_provider_payloads() {
    assert_eq!(
        request_json(LlmProvider::OpenAi),
        include_str!("fixtures/openai_request.json").trim(),
        "golden mismatch for OpenAi"
    );
    assert_eq!(
        request_json(LlmProvider::OpenAiResponses),
        include_str!("fixtures/openai_responses_request.json").trim(),
        "golden mismatch for OpenAiResponses"
    );
    assert_eq!(
        request_json(LlmProvider::Ollama),
        include_str!("fixtures/ollama_request.json").trim(),
        "golden mismatch for Ollama"
    );
    assert_eq!(
        request_json(LlmProvider::Anthropic),
        include_str!("fixtures/anthropic_request.json").trim(),
        "golden mismatch for Anthropic"
    );
}

/// The request payload must never carry resource-accounting keys, and the
/// conversation `messages` array must not carry a `usage`/`metrics` key.
#[test]
fn test_request_payload_has_no_measurement_junk() {
    for provider in [
        LlmProvider::OpenAi,
        LlmProvider::OpenAiResponses,
        LlmProvider::Ollama,
        LlmProvider::Anthropic,
    ] {
        let val = sample_request(provider).to_provider_json().unwrap();
        let text = serde_json::to_string(&val).unwrap();
        for banned in [
            "metrics",
            "latency_ms",
            "request_bytes",
            "response_bytes",
            "ttft_ms",
            "retry_count",
            "llm_stats",
            "call_label",
            "session_id",
        ] {
            assert!(
                !text.contains(banned),
                "{:?} payload must not contain '{}': {}",
                provider,
                banned,
                text
            );
        }
        if let Some(msgs) = val.get("messages").and_then(|v| v.as_array()) {
            for m in msgs {
                assert!(
                    m.get("usage").is_none() && m.get("metrics").is_none(),
                    "{:?} message must not carry measurement keys: {}",
                    provider,
                    m
                );
            }
        }
    }
}

// ------------------------------------------------------------------
// Session ID: must never leak into any provider payload
// ------------------------------------------------------------------

/// Golden payloads must stay byte-identical even when every message carries a
/// session ID (strongest pin: the stable-ID feature cannot change or leak into
/// what is sent to the LLM).
#[test]
fn test_golden_payloads_unchanged_when_session_id_set() {
    for provider in [
        LlmProvider::OpenAi,
        LlmProvider::OpenAiResponses,
        LlmProvider::Ollama,
        LlmProvider::Anthropic,
    ] {
        let mut req = sample_request(provider);
        for m in &mut req.messages {
            m.session_id = "550e8400-e29b-41d4-a716-446655440000".to_string();
        }
        let text = serde_json::to_string(&req.to_provider_json().unwrap()).unwrap();
        let expected = match provider {
            LlmProvider::OpenAi => include_str!("fixtures/openai_request.json"),
            LlmProvider::OpenAiResponses => include_str!("fixtures/openai_responses_request.json"),
            LlmProvider::Ollama => include_str!("fixtures/ollama_request.json"),
            LlmProvider::Anthropic => include_str!("fixtures/anthropic_request.json"),
        };
        assert_eq!(
            text,
            expected.trim(),
            "golden mismatch for {:?} with session_id set",
            provider
        );
    }
}

/// Explicit session ID values on messages must never appear in the provider
/// payload, for any provider (key or value).
#[test]
fn test_session_id_never_reaches_provider_payload() {
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    for provider in [
        LlmProvider::OpenAi,
        LlmProvider::OpenAiResponses,
        LlmProvider::Ollama,
        LlmProvider::Anthropic,
    ] {
        let mut req = sample_request(provider);
        for m in &mut req.messages {
            m.session_id = uuid.to_string();
        }
        let val = req.to_provider_json().unwrap();
        let text = serde_json::to_string(&val).unwrap();
        assert!(
            !text.contains("session_id"),
            "{:?} payload must not contain the 'session_id' key: {}",
            provider,
            text
        );
        assert!(
            !text.contains(uuid),
            "{:?} payload must not contain the session UUID value: {}",
            provider,
            text
        );
        if let Some(msgs) = val.get("messages").and_then(|v| v.as_array()) {
            for m in msgs {
                assert!(
                    m.get("session_id").is_none(),
                    "{:?} message must not carry session_id: {}",
                    provider,
                    m
                );
            }
        }
    }
}

// ------------------------------------------------------------------
// OpenAI max_completion_tokens -> max_tokens fallback
// ------------------------------------------------------------------

#[test]
fn test_openai_fallback_swaps_max_completion_tokens_for_max_tokens() {
    // Primary payload: max_completion_tokens only (golden format).
    let mut req = sample_request(LlmProvider::OpenAi);
    assert!(!req.max_tokens_fallback);
    let primary = req.to_provider_json().unwrap();
    assert_eq!(primary["max_completion_tokens"], 100);
    assert!(primary.get("max_tokens").is_none());

    // Fallback payload: max_tokens only, everything else unchanged.
    req.max_tokens_fallback = true;
    let fallback = req.to_provider_json().unwrap();
    assert!(fallback.get("max_completion_tokens").is_none());
    assert_eq!(fallback["max_tokens"], 100);
    assert_eq!(fallback["model"], primary["model"]);
    assert_eq!(fallback["messages"], primary["messages"]);
    assert_eq!(fallback["tools"], primary["tools"]);
    assert_eq!(fallback["stream"], primary["stream"]);
}

// ------------------------------------------------------------------
// Anthropic: parallel tool results must merge into one user message
// ------------------------------------------------------------------

/// Request shape: system, user, assistant (2 tool_use), tool, tool - the
/// exact sequence `run_reasoning_loop` produces for parallel tool calls.
fn parallel_tool_request() -> ChatRequest {
    let messages = vec![
        Message {
            role: "system".to_string(),
            content: "sys".to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "list both dirs".to_string(),
            ..Default::default()
        },
        Message {
            role: "assistant".to_string(),
            content: String::new(),
            tool_calls: Some(vec![
                ToolCall {
                    id: "call_1".to_string(),
                    tool_type: "function".to_string(),
                    function: FunctionCall {
                        name: "list_directory".to_string(),
                        arguments: json!({ "path": "a" }),
                    },
                    thought_signature: None,
                },
                ToolCall {
                    id: "call_2".to_string(),
                    tool_type: "function".to_string(),
                    function: FunctionCall {
                        name: "list_directory".to_string(),
                        arguments: json!({ "path": "b" }),
                    },
                    thought_signature: None,
                },
            ]),
            ..Default::default()
        },
        Message {
            role: "tool".to_string(),
            content: json!({ "entries": [] }).to_string(),
            tool_call_id: Some("call_1".to_string()),
            ..Default::default()
        },
        Message {
            role: "tool".to_string(),
            content: json!({ "entries": [] }).to_string(),
            tool_call_id: Some("call_2".to_string()),
            ..Default::default()
        },
    ];
    ChatRequest {
        provider: LlmProvider::Anthropic,
        model: "claude-sonnet-4-5".to_string(),
        max_output_tokens: 100,
        tools: vec![json!({
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "List files",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                }
            }
        })],
        stream: true,
        messages,
        tool_result_format: ToolResultFormat::JsonString,
        max_tokens_fallback: false,
        anthropic_block_binding: false,
    }
}

#[test]
fn test_anthropic_merges_parallel_tool_results_into_one_user_message() {
    let val = parallel_tool_request().to_provider_json().unwrap();
    let msgs = val["messages"].as_array().expect("messages array");

    // [user, assistant(tool_use x2), user(tool_result x2)] - exactly 3
    // messages with alternating roles, no consecutive users.
    assert_eq!(
        msgs.len(),
        3,
        "got: {}",
        serde_json::to_string_pretty(&val).unwrap()
    );
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[2]["role"], "user");

    // Assistant holds both tool_use blocks.
    let asst_blocks = msgs[1]["content"].as_array().expect("assistant blocks");
    assert_eq!(asst_blocks.len(), 2);
    assert_eq!(asst_blocks[0]["type"], "tool_use");
    assert_eq!(asst_blocks[0]["id"], "call_1");
    assert_eq!(asst_blocks[1]["type"], "tool_use");
    assert_eq!(asst_blocks[1]["id"], "call_2");

    // Both tool results live in ONE user message, in call order.
    let result_blocks = msgs[2]["content"].as_array().expect("tool_result blocks");
    assert_eq!(result_blocks.len(), 2);
    assert_eq!(result_blocks[0]["type"], "tool_result");
    assert_eq!(result_blocks[0]["tool_use_id"], "call_1");
    assert_eq!(result_blocks[1]["type"], "tool_result");
    assert_eq!(result_blocks[1]["tool_use_id"], "call_2");
    assert!(result_blocks[0]["content"].is_string());
}

#[test]
fn test_anthropic_single_tool_result_stays_one_user_message() {
    let mut req = parallel_tool_request();
    req.messages.truncate(4); // drop the second tool result
    let val = req.to_provider_json().unwrap();
    let msgs = val["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    let blocks = msgs[2]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "call_1");
}

// ------------------------------------------------------------------
// Ollama native request shaping: options, tool_name, thinking.
// ------------------------------------------------------------------

#[test]
fn test_ollama_options_contain_num_predict_only() {
    let req = sample_request(LlmProvider::Ollama);
    let val = req.to_provider_json().unwrap();
    assert_eq!(val["options"]["num_predict"], 100);
    // num_ctx is intentionally unset; the model's own default applies.
    assert!(val["options"].get("num_ctx").is_none());
}

fn tool_round_trip_request(provider: LlmProvider) -> ChatRequest {
    ChatRequest {
        provider,
        model: "gpt-4o".to_string(),
        max_output_tokens: 100,
        tools: vec![],
        stream: true,
        messages: vec![
            Message {
                role: "user".to_string(),
                content: "read it".to_string(),
                ..Default::default()
            },
            Message {
                role: "assistant".to_string(),
                content: String::new(),
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    tool_type: "function".to_string(),
                    function: FunctionCall {
                        name: "read_file".to_string(),
                        arguments: json!({ "path": "a.txt" }),
                    },
                    thought_signature: None,
                }]),
                ..Default::default()
            },
            Message {
                role: "tool".to_string(),
                content: r#"{"status":"ok"}"#.to_string(),
                tool_call_id: Some("call_1".to_string()),
                tool_name: Some("read_file".to_string()),
                ..Default::default()
            },
        ],
        tool_result_format: ToolResultFormat::JsonString,
        max_tokens_fallback: false,
        anthropic_block_binding: false,
    }
}

#[test]
fn test_ollama_tool_result_message_includes_tool_name() {
    let val = tool_round_trip_request(LlmProvider::Ollama)
        .to_provider_json()
        .unwrap();
    let msgs = val["messages"].as_array().unwrap();
    let tool_msg = msgs
        .iter()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
        .expect("tool message");
    assert_eq!(tool_msg["tool_name"], "read_file");
    assert!(tool_msg["content"].is_string());
}

#[test]
fn test_tool_name_not_leaked_to_openai_payload() {
    let val = tool_round_trip_request(LlmProvider::OpenAi)
        .to_provider_json()
        .unwrap();
    let msgs = val["messages"].as_array().unwrap();
    let tool_msg = msgs
        .iter()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
        .expect("tool message");
    assert!(tool_msg.get("tool_name").is_none());
    assert_eq!(tool_msg["tool_call_id"], "call_1");
}

#[test]
fn test_ollama_assistant_reasoning_content_renamed_to_thinking() {
    let msgs = vec![json!({
        "role": "assistant",
        "content": "",
        "reasoning_content": "thinking text"
    })];
    let result = convert_messages_for_ollama(msgs);
    let msg = &result[0];
    assert_eq!(msg["thinking"], "thinking text");
    assert!(msg.get("reasoning_content").is_none());
}

#[test]
fn test_ollama_assistant_without_reasoning_untouched() {
    let msgs = vec![json!({
        "role": "assistant",
        "content": "Sure!",
        "tool_calls": [{ "id": "call_1", "function": { "name": "read_file" } }]
    })];
    let result = convert_messages_for_ollama(msgs);
    assert_eq!(result[0]["content"], "Sure!");
    assert!(result[0].get("thinking").is_none());
    assert!(result[0].get("reasoning_content").is_none());
}

// ------------------------------------------------------------------
// OpenAI Responses API: conversation -> input items, tools, stream events
// ------------------------------------------------------------------

#[test]
fn test_openai_responses_round_trips_tool_conversation_into_input_items() {
    let msgs = vec![
        json!({ "role": "system", "content": "sys" }),
        json!({ "role": "user", "content": "list both dirs" }),
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [
                { "id": "call_1", "type": "function", "function": { "name": "list_directory", "arguments": { "path": "a" } } },
                { "id": "call_2", "type": "function", "function": { "name": "list_directory", "arguments": { "path": "b" } } }
            ]
        }),
        json!({ "role": "tool", "tool_call_id": "call_1", "content": "{\"entries\":[]}" }),
        json!({ "role": "tool", "tool_call_id": "call_2", "content": "{\"entries\":[]}" }),
        json!({ "role": "assistant", "content": "done" }),
    ];
    let items = convert_messages_for_openai_responses(msgs);

    // system dropped, everything else becomes an input item in order:
    // user, function_call x2, function_call_output x2, assistant text
    assert_eq!(items.len(), 6);
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["content"][0]["type"], "input_text");

    assert_eq!(items[1]["type"], "function_call");
    assert_eq!(items[1]["call_id"], "call_1");
    assert_eq!(items[1]["name"], "list_directory");
    assert_eq!(items[1]["arguments"], "{\"path\":\"a\"}");
    assert_eq!(items[2]["type"], "function_call");
    assert_eq!(items[2]["call_id"], "call_2");

    assert_eq!(items[3]["type"], "function_call_output");
    assert_eq!(items[3]["call_id"], "call_1");
    assert_eq!(items[3]["output"], "{\"entries\":[]}");
    assert_eq!(items[4]["type"], "function_call_output");
    assert_eq!(items[4]["call_id"], "call_2");

    assert_eq!(items[5]["role"], "assistant");
    assert_eq!(items[5]["content"][0]["type"], "output_text");
    assert_eq!(items[5]["content"][0]["text"], "done");
}

#[test]
fn test_openai_responses_synthesizes_call_ids_when_missing() {
    let msgs = vec![
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{ "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a.txt\"}" } }]
        }),
        json!({ "role": "tool", "content": "\"ok\"" }),
    ];
    let items = convert_messages_for_openai_responses(msgs);
    assert_eq!(items[0]["type"], "function_call");
    assert_eq!(items[0]["call_id"], "call_openai_responses_1");
    // Empty tool_call_id falls back to the pending call's synthesized id.
    assert_eq!(items[1]["type"], "function_call_output");
    assert_eq!(items[1]["call_id"], "call_openai_responses_1");
    assert_eq!(items[1]["output"], "\"ok\"");
}

#[test]
fn test_openai_responses_user_content_blocks_converted() {
    let msgs = vec![json!({
        "role": "user",
        "content": [
            { "type": "text", "text": "Describe" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,ABC123" } },
            { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": "PDF123" } },
            { "type": "file", "file": { "file_data": "data:application/pdf;base64,FILE456" } }
        ]
    })];
    let items = convert_messages_for_openai_responses(msgs);
    let blocks = items[0]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "input_text");
    assert_eq!(blocks[0]["text"], "Describe");
    assert_eq!(blocks[1]["type"], "input_image");
    assert_eq!(blocks[1]["image_url"], "data:image/png;base64,ABC123");
    assert_eq!(blocks[2]["type"], "input_file");
    assert_eq!(blocks[2]["file_data"], "PDF123");
    // data: URL prefix is stripped for Responses `file_data`.
    assert_eq!(blocks[3]["type"], "input_file");
    assert_eq!(blocks[3]["file_data"], "FILE456");
}

#[test]
fn test_openai_responses_tool_definition_flattened() {
    let tools = vec![
        json!({ "type": "function", "function": { "name": "read_file", "description": "Read a file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } }),
        json!({ "type": "function", "function": { "name": "no_desc", "parameters": { "type": "object" } } }),
    ];
    let result = convert_tools_to_openai_responses(&tools);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0]["type"], "function");
    assert_eq!(result[0]["name"], "read_file");
    assert_eq!(result[0]["description"], "Read a file");
    assert_eq!(result[0]["parameters"]["type"], "object");
    assert!(result[0].get("function").is_none());
    assert!(result[1].get("description").is_none());
}

#[test]
fn test_openai_responses_stream_text_and_reasoning_events() {
    let text = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.output_text.delta",
        "delta": "Hello"
    }));
    assert_eq!(text["choices"][0]["delta"]["content"], "Hello");

    // Refusals are surfaced as text, mirroring the Chat Completions fallback.
    let refusal = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.refusal.delta",
        "delta": "I cannot help with that."
    }));
    assert_eq!(
        refusal["choices"][0]["delta"]["content"],
        "I cannot help with that."
    );

    let reasoning = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.reasoning_summary_text.delta",
        "delta": "thinking..."
    }));
    assert_eq!(
        reasoning["choices"][0]["delta"]["reasoning_content"],
        "thinking..."
    );

    let raw = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.reasoning_text.delta",
        "delta": "raw..."
    }));
    assert_eq!(raw["choices"][0]["delta"]["reasoning_content"], "raw...");

    // Irrelevant events are ignored (empty object, like other providers).
    let ignored =
        convert_openai_responses_event_to_openai_format(json!({ "type": "response.created" }));
    assert!(ignored.as_object().unwrap().is_empty());
}

#[test]
fn test_openai_responses_stream_function_call_items() {
    let added = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.output_item.added",
        "output_index": 0,
        "item": { "type": "function_call", "call_id": "call_abc", "name": "read_file", "arguments": "" }
    }));
    assert_eq!(added["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
    assert_eq!(
        added["choices"][0]["delta"]["tool_calls"][0]["id"],
        "call_abc"
    );
    assert_eq!(
        added["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );

    let done = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "type": "function_call",
            "call_id": "call_abc",
            "name": "read_file",
            "arguments": "{\"path\":\"src/main.rs\"}"
        }
    }));
    assert_eq!(
        done["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
        "{\"path\":\"src/main.rs\"}"
    );

    // Message items (already streamed as deltas) are not re-emitted.
    let msg_done = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.output_item.done",
        "output_index": 1,
        "item": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "full" }] }
    }));
    assert!(msg_done.as_object().unwrap().is_empty());
}

#[test]
fn test_openai_responses_stream_completed_maps_usage() {
    let completed = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.completed",
        "response": {
            "id": "resp_123",
            "status": "completed",
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": { "cached_tokens": 40, "cache_write_tokens": 0 },
                "output_tokens": 30,
                "output_tokens_details": { "reasoning_tokens": 12 },
                "total_tokens": 130
            }
        }
    }));
    assert_eq!(completed["usage"]["prompt_tokens"], 100);
    assert_eq!(completed["usage"]["completion_tokens"], 30);
    assert_eq!(
        completed["usage"]["prompt_tokens_details"]["cached_tokens"],
        40
    );
    assert_eq!(
        completed["usage"]["completion_tokens_details"]["reasoning_tokens"],
        12
    );
    // The terminal event also maps `response.status` to the internal
    // finish_reason (for the empty-response diagnostics).
    assert_eq!(
        completed["choices"][0]["finish_reason"],
        "completed (responses)"
    );

    // No usage payload: still emit the finish_reason, no usage object.
    let no_usage = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.completed",
        "response": { "id": "resp_123", "status": "completed" }
    }));
    assert_eq!(
        no_usage["choices"][0]["finish_reason"],
        "completed (responses)"
    );
    assert!(no_usage.get("usage").is_none());
}

#[test]
fn test_openai_responses_stream_incomplete_maps_finish_reason() {
    // `response.incomplete` is the abnormal terminal event: no usage, but the
    // incomplete_details.reason explains why generation stopped.
    let incomplete = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.incomplete",
        "response": {
            "id": "resp_123",
            "status": "incomplete",
            "incomplete_details": { "reason": "max_output_tokens" }
        }
    }));
    assert_eq!(
        incomplete["choices"][0]["finish_reason"],
        "incomplete (responses: max_output_tokens)"
    );
    assert!(incomplete.get("usage").is_none());
}

#[test]
fn test_openai_responses_accumulates_usage_through_pipeline() {
    // The converter output feeds straight into accumulate_usage.
    let completed = convert_openai_responses_event_to_openai_format(json!({
        "type": "response.completed",
        "response": {
            "usage": {
                "input_tokens": 5,
                "output_tokens": 7,
                "output_tokens_details": { "reasoning_tokens": 2 }
            }
        }
    }));
    let mut usage: Option<crate::model::Usage> = None;
    accumulate_usage(&completed, &mut usage);
    let u = usage.expect("usage captured");
    assert_eq!(u.prompt_tokens, 5);
    assert_eq!(u.completion_tokens, 7);
    assert_eq!(
        u.completion_tokens_details
            .expect("reasoning details")
            .reasoning_tokens,
        2
    );
}

// ------------------------------------------------------------------
// Anthropic: tool defs, tool results, provider detection.
// ------------------------------------------------------------------

#[test]
fn test_anthropic_tool_definition_description_optional() {
    let tools = vec![
        json!({ "type": "function", "function": { "name": "no_desc", "parameters": { "type": "object" } } }),
        json!({ "type": "function", "function": { "name": "with_desc", "description": "d", "parameters": { "type": "object" } } }),
        json!({ "type": "function", "function": { "name": "no_params" } }), // dropped
    ];
    let result = convert_tools_to_anthropic(&tools);
    assert_eq!(result.len(), 2);
    assert!(result[0].get("description").is_none());
    assert_eq!(result[0]["name"], "no_desc");
    assert_eq!(result[1]["description"], "d");
}

#[test]
fn test_anthropic_tool_result_object_stringified() {
    let msg = json!({
        "role": "tool",
        "tool_call_id": "call_1",
        "content": { "stdout": "ok", "exit_code": 0 }
    });
    let result = convert_message_for_anthropic(&msg);
    let block = &result["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["content"], r#"{"exit_code":0,"stdout":"ok"}"#);
}

#[test]
fn test_detect_provider_routes_deepseek_anthropic_endpoint() {
    assert_eq!(
        detect_provider("https://api.deepseek.com/anthropic"),
        LlmProvider::Anthropic
    );
    assert_eq!(
        detect_provider("https://api.anthropic.com/v1/messages"),
        LlmProvider::Anthropic
    );
    assert_eq!(
        detect_provider("http://localhost:11434/api/chat"),
        LlmProvider::Ollama
    );
    assert_eq!(
        detect_provider("https://api.openai.com/v1/chat/completions"),
        LlmProvider::OpenAi
    );
    assert_eq!(
        detect_provider("https://api.openai.com/v1/responses"),
        LlmProvider::OpenAiResponses
    );
    assert_eq!(
        detect_provider("https://api.deepseek.com"),
        LlmProvider::OpenAi
    );
}

#[test]
fn session_header_for_gateway_hosts() {
    for (url, header) in [
        (
            "https://opencode.ai/inference/go/openai/v1/chat/completions",
            "x-opencode-session",
        ),
        (
            "https://api.opencode.ai/v1/chat/completions",
            "x-opencode-session",
        ),
        (
            "https://api.commandcode.ai/provider/v1/chat/completions",
            "CommandCode-Session-Id",
        ),
        (
            "https://commandcode.ai/provider/v1/models",
            "CommandCode-Session-Id",
        ),
        (
            "https://API.COMMANDCODE.AI/provider/v1/models",
            "CommandCode-Session-Id",
        ),
    ] {
        assert_eq!(session_header_for(url), Some(header), "{url}");
    }
}

#[test]
fn session_header_for_rejects_other_hosts() {
    for url in [
        "https://opencode.ai.example.com/v1",
        "https://notopencode.ai/v1",
        "https://commandcode.ai.example.com/provider/v1",
        "https://notcommandcode.ai/v1",
        "https://opencode.ai@evil.example/v1",
        "https://api.openai.com/v1/chat/completions",
        "http://localhost:11434/api/chat",
        "not a url",
    ] {
        assert_eq!(session_header_for(url), None, "{url}");
    }
}

// ------------------------------------------------------------------
// Anthropic thinking-block preservation (signatures / redacted_thinking)
// ------------------------------------------------------------------

/// Anthropic request replaying a signed thinking block followed by a tool call
/// and its result, shaped exactly like `run_reasoning_loop` produces.
fn signed_thinking_request() -> ChatRequest {
    ChatRequest {
        provider: LlmProvider::Anthropic,
        model: "claude-sonnet-5-5".to_string(),
        max_output_tokens: 4096,
        tools: vec![],
        stream: true,
        messages: vec![
            Message {
                role: "system".to_string(),
                content: "sys".to_string(),
                ..Default::default()
            },
            Message {
                role: "user".to_string(),
                content: "read a.txt".to_string(),
                ..Default::default()
            },
            Message {
                role: "assistant".to_string(),
                content: String::new(),
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    tool_type: "function".to_string(),
                    function: FunctionCall {
                        name: "read_file".to_string(),
                        arguments: json!({ "path": "a.txt" }),
                    },
                    thought_signature: None,
                }]),
                content_blocks: vec![
                    json!({"type": "thinking", "thinking": "", "signature": "sig-1"}),
                    json!({
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "read_file",
                        "input": {"path": "a.txt"}
                    }),
                ],
                ..Default::default()
            },
            Message {
                role: "tool".to_string(),
                content: r#"{"status":"ok"}"#.to_string(),
                tool_call_id: Some("call_1".to_string()),
                tool_name: Some("read_file".to_string()),
                ..Default::default()
            },
        ],
        tool_result_format: ToolResultFormat::JsonString,
        max_tokens_fallback: false,
        anthropic_block_binding: true,
    }
}

#[test]
fn test_anthropic_replays_signed_thinking_and_rebuilds_tool_use() {
    let val = signed_thinking_request().to_provider_json().unwrap();
    let msgs = val["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);

    let blocks = msgs[1]["content"].as_array().expect("assistant blocks");
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0],
        json!({"type": "thinking", "thinking": "", "signature": "sig-1"})
    );
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["id"], "call_1");
    assert_eq!(blocks[1]["name"], "read_file");
    assert_eq!(blocks[1]["input"]["path"], "a.txt");

    // The replay record itself must never reach the wire payload.
    assert!(msgs[1].get("content_blocks").is_none());
    assert!(msgs[1].get("reasoning_content").is_none());
}

#[test]
fn test_anthropic_block_binding_option_is_gated() {
    let val = signed_thinking_request().to_provider_json().unwrap();
    assert_eq!(val["thinking"]["type"], "adaptive");
    assert_eq!(
        val["thinking"]["block_binding"]["prefix_mismatch_behavior"],
        "drop_block"
    );

    let mut req = signed_thinking_request();
    req.anthropic_block_binding = false;
    let val = req.to_provider_json().unwrap();
    assert!(val.get("thinking").is_none());
}

#[test]
fn test_anthropic_drops_unsigned_thinking_and_every_later_thinking_block() {
    let msg = json!({
        "role": "assistant",
        "content": "done",
        "content_blocks": [
            {"type": "thinking", "thinking": "", "signature": ""},
            {"type": "text", "text": "done"},
            {"type": "thinking", "thinking": "", "signature": "late-sig"}
        ]
    });
    let out = convert_message_for_anthropic(&msg);
    let blocks = out["content"].as_array().unwrap();
    // The unsigned block invalidates itself and every later thinking block;
    // non-thinking blocks are kept in place.
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "done");
}

#[test]
fn test_anthropic_replays_redacted_thinking() {
    let msg = json!({
        "role": "assistant",
        "content": "hi",
        "content_blocks": [
            {"type": "redacted_thinking", "data": "opaque-data"},
            {"type": "text", "text": "hi"}
        ]
    });
    let out = convert_message_for_anthropic(&msg);
    let blocks = out["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0],
        json!({"type": "redacted_thinking", "data": "opaque-data"})
    );
}

#[test]
fn test_anthropic_legacy_reasoning_is_not_sent_as_unsigned_thinking() {
    // Messages persisted before content_blocks existed have only
    // reasoning_content; sending it as a thinking block would be unsigned and
    // rejected by the API, so it is dropped.
    let msg = json!({
        "role": "assistant",
        "content": "answer",
        "reasoning_content": "some old reasoning"
    });
    let out = convert_message_for_anthropic(&msg);
    assert!(out.get("reasoning_content").is_none());
    assert_eq!(out["content"], "answer");
}

#[test]
fn test_anthropic_plain_assistant_text_keeps_legacy_shape() {
    // No content_blocks: plain assistant text must stay a string, as before.
    let msg = json!({"role": "assistant", "content": "plain answer"});
    let out = convert_message_for_anthropic(&msg);
    assert_eq!(out, msg);
}

#[test]
fn test_anthropic_non_thinking_content_blocks_keep_legacy_shape() {
    // content_blocks without a signed thinking block must not switch shaping.
    let msg = json!({
        "role": "assistant",
        "content": "done",
        "content_blocks": [
            {"type": "text", "text": "done"},
            {"type": "thinking", "thinking": "", "signature": ""}
        ]
    });
    let out = convert_message_for_anthropic(&msg);
    assert_eq!(out["content"], "done");
    assert!(out.get("content_blocks").is_none());
}

#[test]
fn test_anthropic_tool_calls_without_content_blocks_rebuild_text_and_tool_use() {
    let msg = json!({
        "role": "assistant",
        "content": "working",
        "reasoning_content": "ignored",
        "tool_calls": [{
            "id": "call_9",
            "type": "function",
            "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
        }]
    });
    let out = convert_message_for_anthropic(&msg);
    let blocks = out["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["input"]["path"], "a.txt");
}

#[test]
fn test_has_signed_thinking_requires_non_empty_signature() {
    let mut signed = Message {
        role: "assistant".to_string(),
        ..Default::default()
    };
    signed.content_blocks = vec![json!({"type": "thinking", "signature": "sig"})];
    assert!(has_signed_thinking(std::slice::from_ref(&signed)));

    let mut unsigned = Message {
        role: "assistant".to_string(),
        ..Default::default()
    };
    unsigned.content_blocks = vec![json!({"type": "thinking", "signature": ""})];
    assert!(!has_signed_thinking(std::slice::from_ref(&unsigned)));

    let mut redacted = Message {
        role: "assistant".to_string(),
        ..Default::default()
    };
    redacted.content_blocks = vec![json!({"type": "redacted_thinking", "data": "blob"})];
    assert!(has_signed_thinking(std::slice::from_ref(&redacted)));
}

#[test]
fn test_content_blocks_never_leak_to_non_anthropic() {
    for provider in [
        LlmProvider::OpenAi,
        LlmProvider::OpenAiResponses,
        LlmProvider::Ollama,
    ] {
        let mut req = signed_thinking_request();
        req.provider = provider;
        let json = serde_json::to_string(&req.to_provider_json().unwrap()).unwrap();
        assert!(
            !json.contains("content_blocks"),
            "content_blocks leaked into {provider}: {json}"
        );
        assert!(
            !json.contains("sig-1"),
            "signature leaked into {provider}: {json}"
        );
        assert!(
            !json.contains("anthropic_block_binding"),
            "internal flag leaked into {provider}: {json}"
        );
    }
}

#[test]
fn test_anthropic_block_accumulator_reconstructs_blocks_in_order() {
    let mut acc = AnthropicBlockAccumulator::default();

    // Thinking block: empty text (display "omitted") + signature.
    acc.handle(&json!({
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "thinking", "thinking": "", "signature": ""}
    }));
    acc.handle(&json!({
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "thinking_delta", "thinking": ""}
    }));
    acc.handle(&json!({
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "signature_delta", "signature": "sig-0"}
    }));
    acc.handle(&json!({"type": "content_block_stop", "index": 0}));

    // Text block.
    acc.handle(&json!({
        "type": "content_block_start", "index": 1,
        "content_block": {"type": "text", "text": ""}
    }));
    acc.handle(&json!({
        "type": "content_block_delta", "index": 1,
        "delta": {"type": "text_delta", "text": "Hello"}
    }));
    acc.handle(&json!(
        {"type": "content_block_stop", "index": 1}
    ));

    // Redacted thinking block (no deltas).
    acc.handle(&json!({
        "type": "content_block_start", "index": 2,
        "content_block": {"type": "redacted_thinking", "data": "opaque"}
    }));
    acc.handle(&json!({"type": "content_block_stop", "index": 2}));

    // Tool use: its streamed input is intentionally not stored; replay rebuilds
    // it from the finalized `tool_calls`.
    acc.handle(&json!({
        "type": "content_block_start", "index": 3,
        "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}
    }));
    acc.handle(&json!({
        "type": "content_block_delta", "index": 3,
        "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.txt\"}"}
    }));
    acc.handle(&json!({"type": "content_block_stop", "index": 3}));

    let blocks = acc.into_blocks();
    assert_eq!(blocks.len(), 4);
    assert_eq!(
        blocks[0],
        json!({"type": "thinking", "thinking": "", "signature": "sig-0"})
    );
    assert_eq!(blocks[1], json!({"type": "text", "text": "Hello"}));
    assert_eq!(
        blocks[2],
        json!({"type": "redacted_thinking", "data": "opaque"})
    );
    assert_eq!(blocks[3]["type"], "tool_use");
    assert_eq!(blocks[3]["id"], "toolu_1");
    assert_eq!(blocks[3]["input"], json!({}));
}

#[test]
fn test_anthropic_block_accumulator_returns_partial_blocks_when_truncated() {
    let mut acc = AnthropicBlockAccumulator::default();
    acc.handle(&json!({
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "thinking", "thinking": "", "signature": ""}
    }));
    acc.handle(&json!({
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "signature_delta", "signature": "sig"}
    }));
    // Stream truncated before content_block_stop.
    let blocks = acc.into_blocks();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["signature"], "sig");
}

#[test]
fn test_render_search_files_as_text() {
    let result = json!({
        "files": ["src/a.rs", "src/b.rs"],
        "total_files": 2,
        "truncated": false
    });
    assert_eq!(
        render_tool_text(&result, "search_text").unwrap(),
        "src/a.rs\nsrc/b.rs\n\u{2192} 2 files"
    );

    let empty = json!({"files": [], "total_files": 0, "truncated": false});
    assert_eq!(
        render_tool_text(&empty, "search_text").unwrap(),
        "No matching files."
    );

    let truncated = json!({"files": [], "total_files": 0, "truncated": true});
    assert!(
        render_tool_text(&truncated, "search_text")
            .unwrap()
            .contains("truncated")
    );
}

#[test]
fn test_render_replace_as_text() {
    let result = json!({
        "dry_run": false,
        "files_changed": 2,
        "replacements": 7,
        "files": [
            {"path": "src/a.rs", "replacements": 3},
            {"path": "src/b.rs", "replacements": 4}
        ],
        "truncated": false
    });
    assert_eq!(
        render_tool_text(&result, "replace_text").unwrap(),
        "src/a.rs (3)\nsrc/b.rs (4)\n\u{2192} 7 replacements in 2 files"
    );

    let dry = json!({
        "dry_run": true,
        "files_changed": 1,
        "replacements": 2,
        "files": [{"path": "a.txt", "replacements": 2}],
        "truncated": false
    });
    let text = render_tool_text(&dry, "replace_text").unwrap();
    assert!(text.contains("dry run"), "{text}");
}

#[test]
fn test_render_list_directory_text() {
    let result = json!({
        "entries": [
            {"name": "dir", "type": "directory"},
            {"name": "file.txt", "type": "file", "size": 3}
        ],
        "truncated": true,
        "next_offset": 2,
        "hint": "Results truncated; continue with offset=2 or narrow the path."
    });
    assert_eq!(
        render_tool_text(&result, "list_directory").unwrap(),
        "dir\tdirectory\nfile.txt\tfile\t3 bytes\n(Results truncated; continue with offset=2 or narrow the path.)"
    );

    let empty = json!({"entries": [], "truncated": false});
    assert_eq!(
        render_tool_text(&empty, "list_directory").unwrap(),
        "(empty directory)"
    );
}

#[test]
fn text_mode_shows_tool_errors_instead_of_success_text() {
    // `write_file` has a renderer, so an error payload must win over it.
    let error = json!({"error": "[FILE_WRITE_FAILED] 'a.txt': Permission denied"});
    assert_eq!(
        render_tool_text(&error, "write_file").unwrap(),
        "[FILE_WRITE_FAILED] 'a.txt': Permission denied"
    );

    // Approval/system errors use `status`/`message`.
    let denied = json!({"status": "error", "message": "[TOOL_DISABLED] nope"});
    assert_eq!(
        render_tool_text(&denied, "repo_status").unwrap(),
        "[TOOL_DISABLED] nope"
    );
    let denied = json!({"status": "denied", "message": "[TOOL_DENIED] nope"});
    assert_eq!(
        render_tool_text(&denied, "repo_status").unwrap(),
        "[TOOL_DENIED] nope"
    );

    // Structured error objects keep their JSON form (calc / mini_python).
    let structured = json!({"error": {"code": "TIMEOUT", "message": "time budget"}});
    assert!(render_tool_text(&structured, "mini_python_interpreter").is_none());
}

#[test]
fn text_mode_renders_delete_and_move_results() {
    let deleted = json!({"path": "a.txt", "deleted": true});
    assert_eq!(
        render_tool_text(&deleted, "delete_file").unwrap(),
        "Deleted a.txt"
    );

    let moved = json!({"old_path": "a.txt", "new_path": "b.txt", "moved": true});
    assert_eq!(
        render_tool_text(&moved, "move_file").unwrap(),
        "Moved a.txt -> b.txt"
    );
}

#[test]
fn text_mode_renders_git_update_results() {
    // Same style as the read tools: tab-separated listings and one-line summaries.
    let add = json!({"staged": ["a.txt", "b.txt"], "removed": ["gone.txt"]});
    assert_eq!(
        render_tool_text(&add, "repo_add").unwrap(),
        "staged\ta.txt\nstaged\tb.txt\nremoved\tgone.txt"
    );

    let restore = json!({"restored": ["a.txt"]});
    assert_eq!(
        render_tool_text(&restore, "repo_restore").unwrap(),
        "restored\ta.txt"
    );

    let commit = json!({"short": "1234567", "subject": "[AI] feat: x", "files": [{}]});
    assert_eq!(
        render_tool_text(&commit, "repo_commit").unwrap(),
        "1234567 [AI] feat: x (1 file)"
    );

    let reset = json!({"mode": "mixed", "head": "1234567890"});
    assert_eq!(
        render_tool_text(&reset, "repo_reset").unwrap(),
        "mixed reset to 1234567"
    );

    let branch = json!({"name": "topic", "sha": "1234567890", "switched": true});
    assert_eq!(
        render_tool_text(&branch, "repo_create_branch").unwrap(),
        "created topic at 1234567 (HEAD moved)"
    );
}

#[test]
fn tool_error_message_covers_tool_failures_only() {
    let failed = serde_json::json!({ "error": "[BASH_NOT_WHITELISTED] Command not in whitelist." });
    assert!(tool_error_message(&failed).is_some());

    let cancelled = serde_json::json!({ "status": "denied", "message": "skipped" });
    assert!(tool_error_message(&cancelled).is_some());

    // `mini_python_interpreter` reports errors as an object with no top-level
    // `message`, so it must keep its own rendering.
    let mini = serde_json::json!({
        "status": "error",
        "error": { "code": "PYTHON_ERROR", "message": "boom" }
    });
    assert!(tool_error_message(&mini).is_none());

    let kb_ok = serde_json::json!({ "status": "ok", "units": [] });
    assert!(tool_error_message(&kb_ok).is_none());
}
