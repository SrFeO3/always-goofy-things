use super::*;
use std::env;
use std::fs;

fn get_temp_path(name: &str) -> std::path::PathBuf {
    let mut path = env::temp_dir();
    path.push(format!(
        "agt_diff_test_{}_{}",
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path
}

fn create_test_file(path: &std::path::Path) {
    let content = r#"#!/usr/bin/env python3

print("hello world");
print("how are you?");

for i in range(1, 3):
    print("hello times: ", i);
"#;
    fs::write(path, content).expect("Failed to create test file");
}

#[test]
fn test_show_diff_preview_hello_world() {
    let temp_path = get_temp_path("hello_world");
    create_test_file(&temp_path);

    let args = serde_json::json!({
        "new_string": "print(\"bonjour le monde\");",
        "old_string": "print(\"hello world\");",
        "path": temp_path.to_string_lossy()
    });

    if let Some((path, start_line, diff, match_type)) = compute_str_replace_diff(&args) {
        show_diff_preview(&path, start_line, diff, Some(&match_type));
    }
    let _ = fs::remove_file(&temp_path);
}

#[test]
fn test_show_diff_preview_how_are_you() {
    let temp_path = get_temp_path("how_are_you");
    create_test_file(&temp_path);

    let args = serde_json::json!({
        "new_string": "print(\"comment allez-vous ?\");",
        "old_string": "print(\"how are you?\");",
        "path": temp_path.to_string_lossy()
    });

    if let Some((path, start_line, diff, match_type)) = compute_str_replace_diff(&args) {
        show_diff_preview(&path, start_line, diff, Some(&match_type));
    }
    let _ = fs::remove_file(&temp_path);
}

#[test]
fn test_show_diff_preview_multiline() {
    let temp_path = get_temp_path("multiline");
    fs::write(
        &temp_path,
        "#!/usr/bin/env python3

print(\"hello world\");
print(\"how are you?\");
print(\"foo\");

for i in range(1, 3):
 print(\"hello times: \", i);
",
    )
    .expect("Failed to create test file");

    let args = serde_json::json!({
        "new_string": "print(\"bonjour\");\nprint(\"comment allez-vous ?\");\nprint(\"bar\");",
        "old_string": "print(\"hello world\");\nprint(\"how are you?\");\nprint(\"foo\");",
        "path": temp_path.to_string_lossy()
    });

    if let Some((path, start_line, diff, match_type)) = compute_str_replace_diff(&args) {
        show_diff_preview(&path, start_line, diff, Some(&match_type));
    }
    let _ = fs::remove_file(&temp_path);
}

#[test]
fn test_show_diff_preview_two_blocks() {
    let temp_path = get_temp_path("two_blocks");
    fs::write(
        &temp_path,
        "abcdefg\nhijklmn\n12345\n67890\nopqrstu\nvwxyz\n",
    )
    .expect("Failed to create test file");

    let args = serde_json::json!({
        "new_string": "ABCDEFG\nHIJKLMN\n12345\n67890\nOPQRSTU\nVWXYZ",
        "old_string": "abcdefg\nhijklmn\n12345\n67890\nopqrstu\nvwxyz",
        "path": temp_path.to_string_lossy()
    });

    if let Some((path, start_line, diff, match_type)) = compute_str_replace_diff(&args) {
        show_diff_preview(&path, start_line, diff, Some(&match_type));
    }
    let _ = fs::remove_file(&temp_path);
}

#[test]
fn test_show_diff_preview_not_found() {
    let temp_path = get_temp_path("not_found");
    create_test_file(&temp_path);

    let args = serde_json::json!({
        "new_string": "print(\"new stuff\");",
        "old_string": "print(\"this does not exist\");",
        "path": temp_path.to_string_lossy()
    });
    if let Some((path, start_line, diff, match_type)) = compute_str_replace_diff(&args) {
        show_diff_preview(&path, start_line, diff, Some(&match_type));
    }
    let _ = fs::remove_file(&temp_path);
}

#[test]
fn test_pretty_print_command_write_file() {
    let args = serde_json::json!({
        "path": "new_file.txt",
        "content": "hello\nworld\nfoo"
    });
    // Should not panic; renders all lines as Added (green) with line numbers starting at 1
    pretty_print_command("write_file", &args);
}

#[test]
fn test_pretty_print_command_write_file_empty() {
    let args = serde_json::json!({
        "path": "empty.txt",
        "content": ""
    });
    // Should not panic even with empty content
    pretty_print_command("write_file", &args);
}

#[test]
fn test_pretty_print_command_write_file_multiline() {
    let args = serde_json::json!({
        "path": "multi.py",
        "content": "#!/usr/bin/env python3\n\nprint(\"hello\")\nprint(\"world\")"
    });
    // Should render 4 lines (including blank line) as Added with line numbers 1-4
    pretty_print_command("write_file", &args);
}

#[test]
fn test_pretty_print_command_mini_python() {
    let args = serde_json::json!({
        "code": "import math\n\nprint(math.sqrt(2))\nprint(\"done\")"
    });
    // Should render every line of the program with line numbers, like write_file
    pretty_print_command("mini_python_interpreter", &args);
}

#[test]
fn test_pretty_print_command_mini_python_empty() {
    let args = serde_json::json!({ "code": "" });
    // Should not panic even with empty code
    pretty_print_command("mini_python_interpreter", &args);
}

#[test]
fn test_pretty_print_result_write_file_success() {
    let result = serde_json::json!({
        "success": true,
        "path": "output.txt",
        "bytes_written": 128
    });
    // Should print a success summary line without panicking
    pretty_print_result("write_file", &result, None);
}

#[test]
fn test_pretty_print_result_write_file_error() {
    let result = serde_json::json!({
        "success": false,
        "error": "Permission denied"
    });
    // Should print an error line without panicking
    pretty_print_result("write_file", &result, None);
}

#[test]
fn test_pretty_print_command_delete_and_move() {
    pretty_print_command("delete_file", &serde_json::json!({ "path": "a.txt" }));
    pretty_print_command(
        "move_file",
        &serde_json::json!({ "old_path": "a.txt", "new_path": "b.txt" }),
    );
}

#[test]
fn test_pretty_print_result_delete_and_move() {
    pretty_print_result(
        "delete_file",
        &serde_json::json!({ "path": "a.txt", "deleted": true }),
        None,
    );
    pretty_print_result(
        "move_file",
        &serde_json::json!({ "old_path": "a.txt", "new_path": "b.txt", "moved": true }),
        None,
    );
}

#[test]
fn test_pretty_print_result_search_files_mode() {
    let result = serde_json::json!({
        "files": ["src/a.rs", "src/b.rs"],
        "total_files": 2,
        "truncated": false
    });
    // Must select the files branch instead of printing "0 matches".
    pretty_print_result("search_text", &result, None);

    let empty = serde_json::json!({
        "files": [],
        "total_files": 0,
        "truncated": false
    });
    pretty_print_result("search_text", &empty, None);
}

#[test]
fn test_pretty_print_result_search_truncated_hint() {
    let result = serde_json::json!({
        "matches": [{"path": "src/a.rs", "line": 1, "text": "x"}],
        "total_matches": 1,
        "truncated": true,
        "output_bytes_omitted": 4096,
        "hint": "Results capped at 1024 bytes; narrow the path or query."
    });
    // The summary and hint must not be dropped when results were cut short.
    pretty_print_result("search_text", &result, None);
}

#[test]
fn test_pretty_print_command_search_files_only() {
    let args = serde_json::json!({
        "pattern": "fn main",
        "path": "src",
        "files_with_matches": true
    });
    pretty_print_command("search_text", &args);
}

#[test]
fn test_pretty_print_replace_result_and_command() {
    let result = serde_json::json!({
        "dry_run": false,
        "files_changed": 1,
        "replacements": 3,
        "files": [{"path": "src/a.rs", "replacements": 3}],
        "truncated": false
    });
    pretty_print_result("replace_text", &result, None);

    // A partial failure keeps the success summary, so the per-file errors must
    // be printed as well.
    let partial = serde_json::json!({
        "dry_run": false,
        "files_changed": 1,
        "replacements": 3,
        "files": [{"path": "src/a.rs", "replacements": 3}],
        "errors": [{"path": "src/b.rs", "error": "[FILE_WRITE_FAILED] denied"}],
        "truncated": false
    });
    pretty_print_result("replace_text", &partial, None);

    let args = serde_json::json!({
        "pattern": "old_name",
        "replacement": "new_name\n// note",
        "path": "src",
        "dry_run": true
    });
    pretty_print_command("replace_text", &args);
}

#[test]
fn short_one_line_stays_on_one_line() {
    let text = short_one_line("a\nb\tc").to_string();
    assert!(!text.contains('\n'));
    let long = short_one_line(&"x".repeat(200));
    assert!(long.ends_with("..."), "{long}");
    assert!(long.chars().count() <= 63, "{long}");
}

#[test]
fn test_list_directory_filter_summary() {
    // No scope flags or filters: no summary.
    assert_eq!(
        list_directory_filter_summary(&serde_json::json!({ "path": "." })),
        None
    );
    // Empty and default values are treated as unset.
    assert_eq!(
        list_directory_filter_summary(
            &serde_json::json!({ "path": ".", "file_name_ends_with": "", "entry_type": "both" })
        ),
        None
    );
    // Scope flags, name filters, exclusions, and kind in one line.
    assert_eq!(
        list_directory_filter_summary(&serde_json::json!({
            "path": ".",
            "recursive": true,
            "file_name_ends_with": ".rs",
            "exclude_dirs": ["target"],
            "entry_type": "file",
        })),
        Some("recursive; ends with \".rs\"; excluding \"target\"; file only".to_string())
    );
    // Control characters are escaped; unknown entry types never show.
    assert_eq!(
        list_directory_filter_summary(&serde_json::json!({
            "path": ".",
            "exclude_dirs": ["a\nb", "x\ty"],
            "entry_type": "symlink",
        })),
        Some("excluding \"a\\nb\", \"x\\ty\"".to_string())
    );
    // Non-array / non-string filter values are ignored here (the tool gate rejects them).
    assert_eq!(
        list_directory_filter_summary(&serde_json::json!({
            "path": ".",
            "exclude_dirs": "target",
            "entry_type": 1,
        })),
        None
    );
}

#[test]
fn test_pretty_print_result_tool_failure() {
    let result = serde_json::json!({ "error": "[SEARCH_FAILED] search failed." });
    // Must not fall through to a success-shaped "[0 matches]" summary.
    pretty_print_result("search_text", &result, None);
    pretty_print_result("execute_bash", &result, None);
}

#[test]
fn match_stage_label_maps_result_tags() {
    // `str_replace_editor` results carry a stable `match_type` tag.
    assert!(match_stage_label(Some("exact_match")).contains("Perfect match."));
    assert!(match_stage_label(Some("space_fuzzy_match")).contains("Space-only fuzzy match."));
    assert!(match_stage_label(Some("tab_fuzzy_match")).contains("Tab characters detected"));
    assert!(match_stage_label(Some("tab_skip_blank_match")).contains("blank lines ignored"));
    assert!(match_stage_label(Some("full_fuzzy_match")).contains("Major mismatch in line breaks"));
    assert!(
        match_stage_label(Some("full_skip_blank_match"))
            .contains("Major mismatch, blank lines ignored")
    );
    assert_eq!(match_stage_label(Some("unknown")), "");
    assert_eq!(match_stage_label(None), "");
}

#[test]
fn test_pretty_print_result_read_file_truncated_hint() {
    let result = serde_json::json!({
        "path": "big.txt",
        "start": 1,
        "end": 10,
        "total": 100,
        "unit": "lines",
        "content": "head\ntail",
        "truncated": true,
        "hint": "Output capped at 1024 bytes; continue with start=11."
    });
    pretty_print_result("read_file", &result, None);
}

#[test]
fn test_pretty_print_result_read_file_image() {
    let result = serde_json::json!({
        "path": "pic.png",
        "content_type": "image",
        "mime": "image/png",
        "content": "data:image/png;base64,AAAA"
    });
    // No line range exists for encoded payloads.
    pretty_print_result("read_file", &result, None);
}

#[test]
fn test_pretty_print_command_data_schema() {
    pretty_print_command("data_schema", &serde_json::json!({ "table": "users" }));
    pretty_print_command("data_schema", &serde_json::json!({}));
}

#[cfg(feature = "kb")]
#[test]
fn test_pretty_print_result_kb_search_truncated_notice() {
    let result = serde_json::json!({
        "content": "h1,h2\n1,2\n3,4\n5,6\n7,8\n[KB_TRUNCATED] Result truncated at 40 bytes."
    });
    // The notice must be split from the CSV body and still shown.
    pretty_print_result("kb_search", &result, None);
}

#[test]
fn test_pretty_print_result_execute_bash_signal_hint() {
    let result = serde_json::json!({
        "stdout": "",
        "stderr": "",
        "exit_code": 1,
        "signal": 9,
        "truncated": true,
        "hint": "Output was truncated by the display limit 1000 bytes (--max-bash-output-bytes)."
    });
    pretty_print_result("execute_bash", &result, None);
}

#[test]
fn test_pretty_print_result_data_empty() {
    pretty_print_result("data_search", &serde_json::json!({ "content": "" }), None);
    pretty_print_result("data_schema", &serde_json::json!({ "content": "" }), None);
}

#[test]
fn test_pretty_print_result_calc_whole_call_error() {
    let result = serde_json::json!({
        "error": { "code": "LIMIT_EXCEEDED", "message": "too many expressions" }
    });
    pretty_print_result("calc", &result, None);
}
