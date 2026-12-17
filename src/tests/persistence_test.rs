//! Tests for `src/persistence.rs` (conversation + stats JSONL round-trips).

use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::json;

use super::*;
use crate::compat_provider::LlmProvider;
use crate::llm_stats::{CallStatus, LlmCallRecord};
use crate::model::{FunctionCall, ToolCall, Usage};

fn load_current_session(label: &str) -> anyhow::Result<Vec<crate::model::Message>> {
    let path = super::last_session_path(label)
        .map_err(|e| anyhow::anyhow!("Could not determine session file path: {e}"))?;
    super::read_messages_from(&path)
}

/// Serializes persistence tests (`AGT_TEST_ROOT` is process-global).
static PERSIST_LOCK: Mutex<()> = Mutex::new(());

/// Points the layout at a unique temp root, cleaned up on drop.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "agt_persist_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Rust 2024 marks `set_var` unsafe; `PERSIST_LOCK` serializes tests so
        // no other thread observes the override mid-window. The override is
        // honoured in debug builds only (`AGT_TEST_ROOT`).
        unsafe { std::env::set_var("AGT_TEST_ROOT", &dir) };
        Self(dir)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        unsafe { std::env::remove_var("AGT_TEST_ROOT") };
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_conversation_round_trip_preserves_wire_format() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "rt_test";

    let user_with_attach = Message {
        role: "user".to_string(),
        content: "hi @file".to_string(),
        attached_files: vec![crate::attach::AttachedFile {
            path: "a.txt".to_string(),
            content: "irrelevant (excluded)".to_string(),
            attach_type: crate::file::FileType::Text,
            page_range: None,
        }],
        ..Default::default()
    };

    let msgs = vec![
        Message {
            role: "system".to_string(),
            content: "sys".to_string(),
            ..Default::default()
        },
        user_with_attach,
        Message {
            role: "assistant".to_string(),
            content: "answer".to_string(),
            reasoning_content: Some("thought".to_string()),
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                tool_type: "function".to_string(),
                function: FunctionCall {
                    name: "read_file".to_string(),
                    arguments: json!({"path": "a.txt"}),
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
    ];

    for m in &msgs {
        append_message_to_session(label, m).unwrap();
    }

    let path = last_session_path(label).unwrap();
    let restored = read_messages_from(&path).unwrap();
    assert_eq!(restored.len(), msgs.len());

    for (saved, restored) in msgs.iter().zip(restored.iter()) {
        // The wire (serde-visible) representation must be byte-identical, so
        // nothing rewritten on restore can ever change a later LLM request.
        assert_eq!(
            serde_json::to_string(saved).unwrap(),
            serde_json::to_string(restored).unwrap(),
            "wire format changed for role={}",
            saved.role
        );
        // Attached-file paths are persisted manually; verify they survived.
        assert_eq!(
            serde_json::to_string(&saved.attached_files).unwrap(),
            serde_json::to_string(&restored.attached_files).unwrap()
        );
    }
}

/// A session whose messages contained a registered secret cannot be restored
/// (its masked history would be an oracle for the LLM).
#[test]
fn tainted_session_restore_is_refused() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "taint_restore";
    let secret = "persist-taint-secret-0123456789abcd";
    assert!(crate::secret::register(secret));

    let message = Message {
        role: "user".to_string(),
        content: format!("value {secret} end"),
        ..Default::default()
    };
    append_message_to_session(label, &message).unwrap();
    assert!(last_taint_path(label).unwrap().exists());

    init_session(label).unwrap();
    assert!(previous_taint_path(label).unwrap().exists());

    let err = restore_previous_session(label).unwrap_err().to_string();
    assert!(err.contains("[SESSION_TAINTED]"), "{err}");
    assert!(load_current_session(label).unwrap().is_empty());
}

/// Rewriting away the secret-bearing message clears the taint marker.
#[test]
fn rewrite_without_secret_clears_taint() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "taint_clear";
    let secret = "persist-taint-secret-9876543210abcd";
    assert!(crate::secret::register(secret));

    let tainted = Message {
        role: "user".to_string(),
        content: format!("value {secret}"),
        ..Default::default()
    };
    append_message_to_session(label, &tainted).unwrap();
    assert!(last_taint_path(label).unwrap().exists());

    let clean = Message {
        role: "user".to_string(),
        content: "clean".to_string(),
        ..Default::default()
    };
    rewrite_session(label, &[clean]).unwrap();
    assert!(!last_taint_path(label).unwrap().exists());

    init_session(label).unwrap();
    assert!(!previous_taint_path(label).unwrap().exists());
    let restored = restore_previous_session(label).unwrap();
    assert_eq!(restored.len(), 1);
}

/// `rewrite_session` must fully overwrite the on-disk session to match the
/// in-memory `messages`: a truncated conversation must not leave the discarded
/// turns in the file, and the rewritten wire format must round-trip exactly
/// (including manually injected `attached_files`).
#[test]
fn test_rewrite_session_overwrites_and_round_trips() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "rewrite_test";

    // First append a 3-turn history as if turns 1..3 were completed.
    let full = vec![
        Message {
            role: "system".to_string(),
            content: "sys".to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "q1".to_string(),
            ..Default::default()
        },
        Message {
            role: "assistant".to_string(),
            content: "a1".to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "q2".to_string(),
            ..Default::default()
        },
        Message {
            role: "assistant".to_string(),
            content: "a2".to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "q3".to_string(),
            ..Default::default()
        },
        Message {
            role: "assistant".to_string(),
            content: "a3".to_string(),
            ..Default::default()
        },
    ];
    for m in &full {
        append_message_to_session(label, m).unwrap();
    }

    // /rewind to turn 1: rewrite with only system + turn 1.
    let kept: Vec<Message> = full[..3].to_vec();
    rewrite_session(label, &kept).unwrap();

    let path = last_session_path(label).unwrap();
    let restored = read_messages_from(&path).unwrap();

    // The file must now hold exactly `kept`; discarded turns (q2/q3) are gone.
    assert_eq!(restored.len(), kept.len());
    assert_eq!(
        serde_json::to_string(&restored).unwrap(),
        serde_json::to_string(&kept).unwrap()
    );
    assert!(
        !restored
            .iter()
            .any(|m| m.content == "q2" || m.content == "q3"),
        "discarded turns must not survive a rewrite"
    );

    // Attached-file metadata must survive the rewrite with the same wire
    // format `append_message_to_session` produces.
    let with_attach = Message {
        role: "user".to_string(),
        content: "hi @file".to_string(),
        attached_files: vec![crate::attach::AttachedFile {
            path: "a.txt".to_string(),
            content: "excluded (not serialized)".to_string(),
            attach_type: crate::file::FileType::Text,
            page_range: None,
        }],
        ..Default::default()
    };
    let with_tool = Message {
        role: "assistant".to_string(),
        content: "answer".to_string(),
        reasoning_content: Some("thought".to_string()),
        ..Default::default()
    };
    let msgs = vec![kept[0].clone(), with_attach, with_tool];
    rewrite_session(label, &msgs).unwrap();

    let restored2 = read_messages_from(&path).unwrap();
    assert_eq!(restored2.len(), msgs.len());
    for (saved, got) in msgs.iter().zip(restored2.iter()) {
        assert_eq!(
            serde_json::to_string(saved).unwrap(),
            serde_json::to_string(got).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&saved.attached_files).unwrap(),
            serde_json::to_string(&got.attached_files).unwrap()
        );
    }
}

#[test]
fn test_stats_round_trip() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "stats_test";

    let rec = LlmCallRecord {
        timestamp: jiff::Timestamp::now(),
        model: "gpt-4o".to_string(),
        provider: LlmProvider::OpenAi,
        call_label: "main".to_string(),
        usage: Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            ..Default::default()
        },
        latency_ms: 1234,
        ttft_ms: 100,
        request_bytes: 512,
        response_bytes: 9800,
        retry_count: 1,
        status: CallStatus::Ok,
    };

    save_call_record(label, &rec).unwrap();
    let loaded = load_stats(label).unwrap();
    assert_eq!(loaded.len(), 1);
    let l = &loaded[0];
    assert_eq!(l.model, "gpt-4o");
    assert_eq!(l.provider, LlmProvider::OpenAi);
    assert_eq!(l.call_label, "main");
    assert_eq!(l.usage.prompt_tokens, 100);
    assert_eq!(l.latency_ms, 1234);
    assert_eq!(l.ttft_ms, 100);
    assert_eq!(l.request_bytes, 512);
    assert_eq!(l.response_bytes, 9800);
    assert_eq!(l.retry_count, 1);
    assert_eq!(l.status, CallStatus::Ok);
    assert_eq!(l.timestamp, rec.timestamp);
}

#[test]
fn test_load_stats_missing_file_is_empty() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    assert!(load_stats("no_such_label").unwrap().is_empty());
}

/// Stats records must never leak into the conversation JSONL (separate files).
#[test]
fn test_stats_do_not_mix_into_conversation() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "mix_guard";

    save_call_record(
        label,
        &LlmCallRecord {
            timestamp: jiff::Timestamp::now(),
            model: "gpt-4o".to_string(),
            provider: LlmProvider::OpenAi,
            call_label: "main".to_string(),
            usage: Usage::default(),
            latency_ms: 1,
            ttft_ms: 1,
            request_bytes: 1,
            response_bytes: 1,
            retry_count: 0,
            status: CallStatus::Ok,
        },
    )
    .unwrap();

    let path = last_session_path(label).unwrap();
    // No conversation file exists (only stats were written) -> empty restore.
    assert!(!path.exists() || read_messages_from(&path).unwrap().is_empty());
    // Conversation restore yields nothing, which is the correct "no session" case.
    assert!(restore_previous_session(label).unwrap().is_empty());
}

/// Each archive run gets its own timestamped file; nothing is overwritten.
#[test]
fn test_todo_archive_keeps_each_run() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "archive_keep";
    let task_index = 3usize;
    let archives_dir = crate::app_dirs::get().unwrap().archives_dir();

    append_message_to_session(
        label,
        &Message {
            role: "user".to_string(),
            content: "first".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    archive_todo_session(label, task_index).unwrap();

    // Sleep a second so the two timestamped names cannot collide on file
    // systems with second resolution.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    append_message_to_session(
        label,
        &Message {
            role: "user".to_string(),
            content: "second".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    archive_todo_session(label, task_index).unwrap();

    let mut files: Vec<_> = std::fs::read_dir(&archives_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("todo_{task_index}_{label}.")))
        })
        .collect();
    files.sort();
    assert_eq!(files.len(), 2, "one archive per run: {files:?}");

    let contents: Vec<String> = files
        .iter()
        .flat_map(|p| read_messages_from(p).unwrap())
        .map(|m| m.content)
        .collect();
    assert!(contents.iter().any(|c| c == "first"));
    assert!(contents.iter().any(|c| c == "second"));
}

/// Archives land under the state directory (so a test/root override relocates
/// sessions, stats and archives together and `rename` never crosses devices).
#[test]
fn test_todo_archive_uses_state_override() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "archive_test";
    let task_index = 3usize;

    // Create the session file that would be archived.
    append_message_to_session(
        label,
        &Message {
            role: "user".to_string(),
            content: "hi".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let last = last_session_path(label).unwrap();
    assert!(last.exists(), "last session must exist before archiving");

    archive_todo_session(label, task_index).unwrap();

    let archives_dir = crate::app_dirs::get().unwrap().archives_dir();
    let archived: Vec<_> = std::fs::read_dir(&archives_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(
        archived.len(),
        1,
        "archive must live under the state directory"
    );
    // And the original session file must be renamed away.
    assert!(
        !last.exists(),
        "session file should be renamed to the archive"
    );
}

// ------------------------------------------------------------------
// Stable session ID: wire format round-trips (append + rewrite + restore)
// ------------------------------------------------------------------

#[test]
fn test_session_id_round_trips_through_append_and_rewrite() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "sid_roundtrip";
    let sid = "6f0a8f3e-1f2b-4c3d-9e8a-0123456789ab";

    let msgs = vec![
        Message {
            role: "system".to_string(),
            content: "sys".to_string(),
            session_id: sid.to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "q1".to_string(),
            ..Default::default()
        },
    ];
    for m in &msgs {
        append_message_to_session(label, m).unwrap();
    }

    // The raw JSONL line must carry the ID (local wire format only).
    let path = last_session_path(label).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        raw.contains("session_id"),
        "wire format must carry session_id"
    );
    assert!(raw.contains(sid), "wire format must carry the ID value");

    // Append path round-trips the ID.
    let loaded = load_current_session(label).unwrap();
    assert_eq!(loaded[0].session_id, sid);

    // rewrite_session (used by /rewind) must preserve it too.
    let mut all = msgs.clone();
    all[1].session_id = sid.to_string();
    rewrite_session(label, &all).unwrap();
    let loaded = load_current_session(label).unwrap();
    assert_eq!(loaded[0].session_id, sid);
    assert_eq!(loaded[1].session_id, sid);
}

#[test]
fn test_restore_previous_session_preserves_session_id() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "sid_restore";
    let sid = "restored-session-uuid-0001";

    let msgs = vec![
        Message {
            role: "system".to_string(),
            content: "sys".to_string(),
            session_id: sid.to_string(),
            ..Default::default()
        },
        Message {
            role: "user".to_string(),
            content: "q1".to_string(),
            session_id: sid.to_string(),
            ..Default::default()
        },
    ];
    for m in &msgs {
        append_message_to_session(label, m).unwrap();
    }
    // Rotate last -> previous (the restorable state) via the startup routine.
    init_session(label).unwrap();

    let restored = restore_previous_session(label).unwrap();
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0].session_id, sid, "restore must keep the ID");
    assert_eq!(restored[1].session_id, sid);
}

#[test]
fn test_legacy_lines_without_session_id_still_load() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "sid_legacy";

    // Hand-written pre-session-ID wire format: no session_id key anywhere.
    let legacy =
        "{\"role\":\"system\",\"content\":\"sys\"}\n{\"role\":\"user\",\"content\":\"q1\"}\n";
    let path = last_session_path(label).unwrap();
    crate::app_dirs::ensure_parent(&path).unwrap();
    std::fs::write(&path, legacy).unwrap();

    let loaded = load_current_session(label).unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].role, "system");
    assert_eq!(
        loaded[0].session_id, "",
        "legacy lines must load with empty ID"
    );
    assert_eq!(loaded[1].content, "q1");
}

#[test]
fn test_content_blocks_round_trip() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "cb_rt";

    let msg = Message {
        role: "assistant".to_string(),
        content: String::new(),
        content_blocks: vec![
            json!({"type": "thinking", "thinking": "", "signature": "sig-1"}),
            json!({"type": "redacted_thinking", "data": "blob"}),
        ],
        ..Default::default()
    };

    append_message_to_session(label, &msg).unwrap();
    let restored = load_current_session(label).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        restored[0].content_blocks, msg.content_blocks,
        "signed thinking blocks must survive persistence"
    );
}

#[test]
fn test_legacy_lines_without_content_blocks_still_load() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let label = "cb_legacy";

    let legacy = "{\"role\":\"assistant\",\"content\":\"old answer\"}\n";
    let path = last_session_path(label).unwrap();
    crate::app_dirs::ensure_parent(&path).unwrap();
    std::fs::write(&path, legacy).unwrap();

    let loaded = load_current_session(label).unwrap();
    assert_eq!(loaded.len(), 1);
    assert!(loaded[0].content_blocks.is_empty());
    assert_eq!(loaded[0].content, "old answer");
}

/// Count-based retention keeps the newest dated files; `max_files = 0` keeps
/// all of them.
#[test]
fn test_prune_dir_enforces_file_count() {
    let _g = PERSIST_LOCK.lock().unwrap();
    let _d = TestDir::new();
    let dir = crate::app_dirs::get().unwrap().logs_dir();
    crate::app_dirs::ensure_dir(&dir).unwrap();

    for day in 0..5 {
        std::fs::write(dir.join(format!("agent.2026010{day}.jsonl")), "").unwrap();
    }

    super::prune_dir(&dir, 30, 0);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5, "0 = no cap");

    super::prune_dir(&dir, 30, 2);
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["agent.20260103.jsonl", "agent.20260104.jsonl"]);
}
