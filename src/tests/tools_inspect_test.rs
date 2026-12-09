use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::*;

/// Registers the package root as the workspace and returns a fresh directory
/// under `./tmp`.
fn temp_dir(name: &str) -> PathBuf {
    crate::tools::set_workspace_root(
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    );
    let mut dir = PathBuf::from("./tmp");
    fs::create_dir_all(&dir).ok();
    dir.push(format!(
        "agt_inspect_{}_{}",
        name,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn request(args: Value) -> Request {
    Request::parse(&args).unwrap()
}

fn parse_err(args: Value) -> String {
    match Request::parse(&args) {
        Ok(_) => panic!("expected an error"),
        Err(e) => e.to_string(),
    }
}

fn run_args(args: Value, max_output: usize) -> Value {
    run(request(args), max_output).unwrap()
}

fn number(value: &Value, key: &str) -> u64 {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("missing {key}: {value}"))
}

#[test]
fn head_pages_with_offset_and_next_offset() {
    let res = run_args(
        json!({ "mode": "head", "input": "a\nb\nc\nd\n", "limit": 2 }),
        0,
    );
    assert_eq!(res["mode"], "head");
    assert_eq!(number(&res, "returned"), 2);
    assert_eq!(res["lines"][0]["line"], 1);
    assert_eq!(res["lines"][0]["text"], "a");
    assert_eq!(res["lines"][1]["line"], 2);
    assert_eq!(res["truncated"], true);
    assert_eq!(res["truncated_reasons"], json!(["line_limit"]));
    assert_eq!(number(&res, "next_offset"), 2);

    let res = run_args(
        json!({ "mode": "head", "input": "a\nb\nc\nd\n", "limit": 2, "offset": 2 }),
        0,
    );
    assert_eq!(res["lines"][0]["line"], 3);
    assert_eq!(res["lines"][0]["text"], "c");
    assert_eq!(number(&res, "returned"), 2);
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());
}

#[test]
fn head_offset_past_eof_is_empty() {
    let res = run_args(
        json!({ "mode": "head", "input": "a\nb\n", "offset": 10 }),
        0,
    );
    assert_eq!(res["lines"], json!([]));
    assert_eq!(number(&res, "returned"), 0);
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());
}

#[test]
fn tail_returns_last_lines_and_total() {
    let res = run_args(
        json!({ "mode": "tail", "input": "a\nb\nc\nd\ne\n", "limit": 2 }),
        0,
    );
    assert_eq!(number(&res, "total_lines"), 5);
    assert_eq!(number(&res, "returned"), 2);
    assert_eq!(res["lines"][0]["line"], 4);
    assert_eq!(res["lines"][0]["text"], "d");
    assert_eq!(res["lines"][1]["line"], 5);
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());
}

#[test]
fn tail_empty_document() {
    let res = run_args(json!({ "mode": "tail", "input": "" }), 0);
    assert_eq!(number(&res, "total_lines"), 0);
    assert_eq!(number(&res, "returned"), 0);
    assert_eq!(res["lines"], json!([]));
}

#[test]
fn head_byte_cap_keeps_first_lines_and_continues() {
    // 100 short lines; a small budget keeps only the head of the window.
    let input = (0..100)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let res = run_args(
        json!({ "mode": "head", "input": input, "limit": 100 }),
        1000,
    );
    let returned = number(&res, "returned");
    assert!(returned > 0 && returned < 100, "got {returned}");
    assert_eq!(res["truncated"], true);
    assert_eq!(res["truncated_reasons"], json!(["byte_limit"]));
    assert_eq!(number(&res, "next_offset"), returned);
    assert!(number(&res, "output_bytes_omitted") > 0);
    assert_eq!(res["lines"][0]["line"], 1);
}

#[test]
fn head_byte_cap_with_no_room_is_empty() {
    let input = (0..10)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let res = run_args(json!({ "mode": "head", "input": input, "limit": 10 }), 1);
    assert_eq!(res["lines"], json!([]));
    assert_eq!(number(&res, "returned"), 0);
    assert_eq!(res["truncated"], true);
    assert_eq!(res["truncated_reasons"], json!(["byte_limit"]));
    assert!(res.get("next_offset").is_none());
    assert!(
        res["hint"]
            .as_str()
            .unwrap()
            .contains("--max-tool-result-bytes")
    );
}

#[test]
fn tail_byte_cap_keeps_last_lines_and_hints_recovery() {
    let input = (0..100)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let res = run_args(
        json!({ "mode": "tail", "input": input, "limit": 100 }),
        1000,
    );
    let returned = number(&res, "returned");
    assert!(returned > 0 && returned < 100, "got {returned}");
    assert_eq!(number(&res, "total_lines"), 100);
    assert_eq!(res["truncated"], true);
    assert_eq!(res["truncated_reasons"], json!(["byte_limit"]));
    assert!(number(&res, "output_bytes_omitted") > 0);
    // The window keeps the newest lines, so the last entry is line 100.
    assert_eq!(
        res["lines"].as_array().unwrap().last().unwrap()["line"],
        json!(100)
    );
    assert!(
        res["hint"].as_str().unwrap().contains("mode=head offset="),
        "tail must explain how to recover older lines: {}",
        res["hint"]
    );
}

#[test]
fn count_matches_wc() {
    let res = run_args(json!({ "mode": "count", "input": "a b\ncc\n" }), 0);
    assert_eq!(number(&res, "line_count"), 2);
    assert_eq!(number(&res, "word_count"), 3);
    assert_eq!(number(&res, "byte_count"), 7);
    assert_eq!(number(&res, "char_count"), 7);
    assert_eq!(number(&res, "max_line_bytes"), 3);

    // No trailing newline still counts the final partial line.
    let res = run_args(json!({ "mode": "count", "input": "a\nb" }), 0);
    assert_eq!(number(&res, "line_count"), 2);

    // CRLF: the trailing `\r` is not part of the line.
    let res = run_args(json!({ "mode": "count", "input": "a\r\nb\r\n" }), 0);
    assert_eq!(number(&res, "line_count"), 2);
    assert_eq!(number(&res, "max_line_bytes"), 1);

    // Vertical tab separates words but is not a line break.
    let res = run_args(json!({ "mode": "count", "input": "a\u{0b}b" }), 0);
    assert_eq!(number(&res, "line_count"), 1);
    assert_eq!(number(&res, "word_count"), 2);

    // Multibyte: char_count counts scalars, byte_count counts bytes.
    let res = run_args(json!({ "mode": "count", "input": "あ" }), 0);
    assert_eq!(number(&res, "char_count"), 1);
    assert_eq!(number(&res, "byte_count"), 3);

    let res = run_args(json!({ "mode": "count", "input": "" }), 0);
    for key in [
        "line_count",
        "word_count",
        "byte_count",
        "char_count",
        "max_line_bytes",
    ] {
        assert_eq!(
            number(&res, key),
            0,
            "{key} must be zero for an empty document"
        );
    }
}

#[test]
fn hash_known_vectors() {
    let res = run_args(json!({ "mode": "hash", "input": "" }), 0);
    assert_eq!(res["algorithm"], "sha256");
    assert_eq!(
        res["hex"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(number(&res, "bytes"), 0);

    let res = run_args(json!({ "mode": "hash", "input": "abc" }), 0);
    assert_eq!(
        res["hex"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let res = run_args(
        json!({ "mode": "hash", "input": "", "algorithm": "md5" }),
        0,
    );
    assert_eq!(res["algorithm"], "md5");
    assert_eq!(res["hex"], "d41d8cd98f00b204e9800998ecf8427e");

    let res = run_args(
        json!({ "mode": "hash", "input": "abc", "algorithm": "md5" }),
        0,
    );
    assert_eq!(res["hex"], "900150983cd24fb0d6963f7d28e17f72");
}

#[test]
fn sort_orders_by_bytes_with_source_lines() {
    // Byte order: "1" < "10" < "2".
    let res = run_args(json!({ "mode": "sort", "input": "2\n10\n1\n" }), 0);
    let texts: Vec<&str> = res["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["1", "10", "2"]);
    assert_eq!(res["lines"][0]["line"], json!(3));
    assert_eq!(res["lines"][1]["line"], json!(2));
    assert_eq!(res["lines"][2]["line"], json!(1));
    assert_eq!(number(&res, "total_lines"), 3);
    assert_eq!(res["reverse"], false);
    assert_eq!(res["unique"], false);
}

#[test]
fn sort_reverse_and_unique_keep_smallest_source_line() {
    // b@1 a@2 b@3 a@4 -> descending stable b,b,a,a -> dedupe first: b@1, a@2.
    let res = run_args(
        json!({ "mode": "sort", "input": "b\na\nb\na\n", "reverse": true, "unique": true }),
        0,
    );
    let texts: Vec<&str> = res["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["b", "a"]);
    assert_eq!(res["lines"][0]["line"], json!(1));
    assert_eq!(res["lines"][1]["line"], json!(2));
    assert_eq!(number(&res, "total_lines"), 2);
}

#[test]
fn uniq_preserves_first_occurrence_order() {
    let res = run_args(json!({ "mode": "uniq", "input": "b\na\nb\nc\na\n" }), 0);
    let texts: Vec<&str> = res["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["b", "a", "c"]);
    let lines: Vec<u64> = res["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, [1, 2, 4]);
    assert_eq!(number(&res, "total_lines"), 3);
}

#[test]
fn sort_paginates_and_handles_offset_eof() {
    let input = (0..5).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    let res = run_args(
        json!({ "mode": "sort", "input": input, "limit": 2, "offset": 3 }),
        0,
    );
    assert_eq!(number(&res, "total_lines"), 5);
    assert_eq!(number(&res, "returned"), 2);
    assert_eq!(res["lines"][0]["text"], "3");
    assert_eq!(res["lines"][1]["text"], "4");
    assert_eq!(res["truncated"], false);

    let input = (0..5).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    let res = run_args(json!({ "mode": "sort", "input": input, "offset": 99 }), 0);
    assert_eq!(res["lines"], json!([]));
    assert_eq!(number(&res, "returned"), 0);
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());
}

#[test]
fn sort_byte_cap_keeps_head_and_continues() {
    let input = (0..100)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let res = run_args(
        json!({ "mode": "sort", "input": input, "limit": 100 }),
        1000,
    );
    let returned = number(&res, "returned");
    assert!(returned > 0 && returned < 100, "got {returned}");
    assert_eq!(res["truncated"], true);
    assert_eq!(res["truncated_reasons"], json!(["byte_limit"]));
    assert_eq!(number(&res, "next_offset"), returned);
    assert!(number(&res, "output_bytes_omitted") > 0);
}

#[test]
fn rejects_mode_inapplicable_flags() {
    assert!(
        parse_err(json!({ "mode": "head", "input": "x", "reverse": true }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "uniq", "input": "x", "unique": true }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "sort", "input": "x", "algorithm": "md5" }))
            .contains("INVALID_ARGUMENTS")
    );
}

#[test]
fn false_booleans_are_treated_as_unspecified() {
    // Defaults serialized as false must not trip the mode check.
    for mode in ["head", "tail", "uniq", "sort"] {
        assert!(
            Request::parse(
                &json!({ "mode": mode, "input": "x", "reverse": false, "unique": false })
            )
            .is_ok(),
            "{mode} must accept false booleans"
        );
    }
}

#[test]
fn rejects_bad_arguments() {
    // Missing/unknown mode.
    assert!(parse_err(json!({ "input": "x" })).contains("INVALID_ARGUMENTS"));
    assert!(parse_err(json!({ "mode": "nope", "input": "x" })).contains("INVALID_ARGUMENTS"));
    // Exactly one of path/input.
    assert!(parse_err(json!({ "mode": "head" })).contains("INVALID_ARGUMENTS"));
    assert!(
        parse_err(json!({ "mode": "head", "input": "x", "path": "y" }))
            .contains("INVALID_ARGUMENTS")
    );
    // Mode-inapplicable arguments are rejected, not ignored.
    assert!(
        parse_err(json!({ "mode": "count", "input": "x", "limit": 5 }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "tail", "input": "x", "offset": 1 }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "head", "input": "x", "algorithm": "md5" }))
            .contains("INVALID_ARGUMENTS")
    );
    // Ranges and enums.
    assert!(
        parse_err(json!({ "mode": "head", "input": "x", "limit": 0 }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "head", "input": "x", "limit": 1001 }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "head", "input": "x", "offset": 10001 }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        parse_err(json!({ "mode": "hash", "input": "x", "algorithm": "sha1" }))
            .contains("INVALID_ARGUMENTS")
    );
    assert!(parse_err(json!({ "mode": "head", "path": "" })).contains("INVALID_ARGUMENTS"));
}

#[test]
fn rejects_oversized_input_without_echoing_it() {
    let input = "SENTINEL".repeat(MAX_INPUT_BYTES / "SENTINEL".len() + 1);
    let err = parse_err(json!({ "mode": "head", "input": input }));
    assert!(err.contains("INVALID_ARGUMENTS"), "{err}");
    assert!(!err.contains("SENTINEL"), "input must not be echoed: {err}");
}

#[test]
fn rejects_oversized_file() {
    let dir = temp_dir("big_file");
    let path = dir.join("big.bin");
    fs::write(&path, vec![0u8; MAX_FILE_BYTES as usize + 1]).unwrap();
    let err = parse_err(json!({ "mode": "count", "path": path.to_str().unwrap() }));
    assert!(err.contains("INVALID_ARGUMENTS"), "{err}");
    fs::remove_dir_all(dir).ok();
}

#[test]
fn reads_files_including_dot_git_and_hidden() {
    let dir = temp_dir("files");
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::write(dir.join(".git").join("config"), "[core]\n").unwrap();
    fs::write(dir.join(".hidden"), "secret\n").unwrap();

    let git = dir.join(".git").join("config");
    let res = run_args(json!({ "mode": "count", "path": git.to_str().unwrap() }), 0);
    assert_eq!(number(&res, "line_count"), 1);

    let hidden = dir.join(".hidden");
    let res = run_args(
        json!({ "mode": "head", "path": hidden.to_str().unwrap() }),
        0,
    );
    assert_eq!(res["lines"][0]["text"], "secret");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn renders_lossy_and_truncated_lines() {
    let dir = temp_dir("render");
    let path = dir.join("data.bin");
    let mut bytes = b"ok\n\xff\xfe\n".to_vec();
    bytes.extend(std::iter::repeat_n(
        b'x',
        crate::tools_text::MAX_LINE_BYTES + 10,
    ));
    fs::write(&path, &bytes).unwrap();

    let res = run_args(
        json!({ "mode": "head", "path": path.to_str().unwrap(), "limit": 3 }),
        0,
    );
    assert_eq!(res["lines"][0]["text"], "ok");
    assert_eq!(res["lines"][0]["text_lossy"], false);
    assert_eq!(res["lines"][1]["text_lossy"], true);
    assert_eq!(res["lines"][2]["text_truncated"], true);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn security_rejects_path_outside_workspace() {
    let err = parse_err(json!({ "mode": "head", "path": "../etc/passwd" }));
    assert!(err.contains("SECURITY_VIOLATION"), "{err}");
    assert!(!err.contains("passwd"), "path must not be echoed: {err}");
}

#[test]
fn missing_and_directory_paths_are_invalid() {
    let err = parse_err(json!({ "mode": "head", "path": "tmp/does_not_exist.txt" }));
    assert!(err.contains("INVALID_ARGUMENTS"), "{err}");

    let dir = temp_dir("dir_arg");
    let err = parse_err(json!({ "mode": "head", "path": dir.to_str().unwrap() }));
    assert!(err.contains("INVALID_ARGUMENTS"), "{err}");
    assert!(
        !err.contains("agt_inspect"),
        "path must not be echoed: {err}"
    );

    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn dispatches_through_execute_tool() {
    // Exercises the real dispatch path (enabled check, path validation, call).
    let context = crate::tools::ToolExecutionContext::new(None, None, None, |_| true);
    let res = crate::tools::execute_tool(
        "text_inspect",
        &json!({ "mode": "count", "input": "a b" }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["line_count"], json!(1));
    assert_eq!(res["word_count"], json!(2));
}

#[test]
fn does_not_spawn_processes() {
    let source = include_str!("../tools_inspect.rs");
    for needle in ["std::process", "run_captured", "Command::new"] {
        assert!(!source.contains(needle), "must not use {needle}");
    }
}
