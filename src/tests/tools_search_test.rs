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
        "agt_search_{}_{}",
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

fn search(args: Value) -> Value {
    run(request(args), None, 0).unwrap()
}

fn texts(result: &Value) -> Vec<&str> {
    result["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect()
}

#[test]
fn basic_match_has_full_schema() {
    let dir = temp_dir("basic");
    fs::write(dir.join("a.txt"), "alpha beta\n").unwrap();
    fs::write(dir.join("b.txt"), "gamma\n").unwrap();

    let res = search(json!({ "pattern": "alpha", "path": dir.to_str().unwrap() }));
    let matches = res["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["text"], "alpha beta");
    assert_eq!(matches[0]["text_truncated"], false);
    assert_eq!(matches[0]["text_lossy"], false);
    assert!(matches[0].get("before").is_none());
    assert_eq!(res["offset"], 0);
    assert_eq!(res["total_matches"], 1);
    assert_eq!(res["truncated"], false);
    assert_eq!(res["truncated_reasons"], json!([]));
    assert_eq!(res["skipped_large_files"], 0);
    assert_eq!(res["skipped_binary_files"], 0);
    assert_eq!(res["skipped_symlinks"], 0);
    assert_eq!(res["skipped_non_utf8_paths"], 0);
    assert!(res.get("next_offset").is_none());
    assert!(res.get("output_bytes_omitted").is_none());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn files_with_matches_lists_sorted_paths() {
    let dir = temp_dir("files");
    fs::write(dir.join("b.txt"), "needle\n").unwrap();
    fs::write(dir.join("a.txt"), "needle\n").unwrap();
    fs::write(dir.join("c.txt"), "other\n").unwrap();

    let res = search(json!({
        "pattern": "needle",
        "path": dir.to_str().unwrap(),
        "files_with_matches": true
    }));
    let files: Vec<&str> = res["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(files.len(), 2);
    assert!(files[0].ends_with("a.txt"));
    assert!(files[1].ends_with("b.txt"));
    assert_eq!(res["total_files"], 2);
    assert!(res.get("matches").is_none());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn context_lines_have_stable_shape() {
    let dir = temp_dir("context");
    fs::write(dir.join("a.txt"), "one\ntwo\nneedle\nfour\nfive\n").unwrap();

    let res = search(json!({
        "pattern": "needle",
        "path": dir.to_str().unwrap(),
        "context": 1
    }));
    let m = &res["matches"][0];
    assert_eq!(m["line"], 3);
    assert_eq!(
        m["before"],
        json!([{ "line": 2, "text": "two", "text_truncated": false, "text_lossy": false }])
    );
    assert_eq!(
        m["after"],
        json!([{ "line": 4, "text": "four", "text_truncated": false, "text_lossy": false }])
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn include_and_exclude_globs() {
    let dir = temp_dir("glob");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join("other")).unwrap();
    fs::write(dir.join("src/a.rs"), "needle\n").unwrap();
    fs::write(dir.join("src/b.txt"), "needle\n").unwrap();
    fs::write(dir.join("other/c.rs"), "needle\n").unwrap();
    let path = dir.to_str().unwrap();

    // Include by path glob.
    let res = search(json!({ "pattern": "needle", "path": path, "include": ["**/*.rs"] }));
    assert_eq!(texts(&res).len(), 2);

    // Exclude wins over include.
    let res = search(json!({
        "pattern": "needle",
        "path": path,
        "include": ["**/*.rs"],
        "exclude": ["**/src/**"]
    }));
    let paths: Vec<&str> = res["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths.len(), 1);
    assert!(paths[0].ends_with("other/c.rs"));

    // A slashless pattern matches the basename.
    let res = search(json!({ "pattern": "needle", "path": path, "include": ["*.txt"] }));
    assert_eq!(texts(&res).len(), 1);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn fixed_strings_are_literal() {
    let dir = temp_dir("fixed");
    fs::write(dir.join("a.txt"), "a.b\naXb\n").unwrap();

    let regex = search(json!({ "pattern": "a.b", "path": dir.to_str().unwrap() }));
    assert_eq!(texts(&regex).len(), 2);

    let fixed = search(json!({
        "pattern": "a.b",
        "path": dir.to_str().unwrap(),
        "fixed_strings": true
    }));
    assert_eq!(texts(&fixed), vec!["a.b"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn case_sensitivity_toggles() {
    let dir = temp_dir("case");
    fs::write(dir.join("a.txt"), "Foo\nfoo\n").unwrap();
    let path = dir.to_str().unwrap();

    assert_eq!(
        texts(&search(json!({ "pattern": "foo", "path": path }))).len(),
        1
    );
    assert_eq!(
        texts(&search(
            json!({ "pattern": "foo", "path": path, "case_sensitive": false })
        ))
        .len(),
        2
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn invert_returns_non_matching_lines() {
    let dir = temp_dir("invert");
    fs::write(dir.join("a.txt"), "keep\nskip\n").unwrap();

    let res = search(json!({
        "pattern": "skip",
        "path": dir.to_str().unwrap(),
        "invert": true
    }));
    assert_eq!(texts(&res), vec!["keep"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn line_endings_are_normalized() {
    let dir = temp_dir("eol");
    fs::write(dir.join("a.txt"), "a\r\nb\r\nc").unwrap();

    let res = search(json!({ "pattern": "^.", "path": dir.to_str().unwrap() }));
    let matches = res["matches"].as_array().unwrap();
    let lines: Vec<(u64, &str)> = matches
        .iter()
        .map(|m| (m["line"].as_u64().unwrap(), m["text"].as_str().unwrap()))
        .collect();
    assert_eq!(lines, vec![(1, "a"), (2, "b"), (3, "c")]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn invalid_utf8_text_is_lossy() {
    let dir = temp_dir("lossy");
    fs::write(dir.join("a.txt"), b"bad\xff\n").unwrap();

    let res = search(json!({ "pattern": "bad", "path": dir.to_str().unwrap() }));
    let m = &res["matches"][0];
    assert_eq!(m["text_lossy"], true);
    assert!(m["text"].as_str().unwrap().starts_with("bad"));

    fs::remove_dir_all(dir).ok();
}

#[cfg(unix)]
#[test]
fn invalid_utf8_paths_are_skipped() {
    use std::os::unix::ffi::OsStrExt;

    let dir = temp_dir("bad_path");
    let name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
    fs::write(dir.join(name), "needle\n").unwrap();

    let res = search(json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
    assert_eq!(res["matches"].as_array().unwrap().len(), 0);
    assert_eq!(res["skipped_non_utf8_paths"], 1);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn offset_and_limit_paginate() {
    let dir = temp_dir("page");
    let body: String = (1..=5).map(|i| format!("line{i}\n")).collect();
    fs::write(dir.join("a.txt"), body).unwrap();
    let path = dir.to_str().unwrap();

    let page = search(json!({ "pattern": "^line", "path": path, "limit": 2, "offset": 2 }));
    assert_eq!(texts(&page), vec!["line3", "line4"]);
    assert_eq!(page["total_matches"], 2);
    assert_eq!(page["next_offset"], 4);
    assert_eq!(page["truncated"], true);
    assert!(
        page["truncated_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "match_limit")
    );

    let last = search(json!({ "pattern": "^line", "path": path, "limit": 2, "offset": 4 }));
    assert_eq!(texts(&last), vec!["line5"]);
    assert_eq!(last["truncated"], false);
    assert!(last.get("next_offset").is_none());

    let beyond = search(json!({ "pattern": "^line", "path": path, "offset": 100 }));
    assert_eq!(beyond["total_matches"], 0);
    assert_eq!(beyond["truncated"], false);
    assert!(beyond.get("next_offset").is_none());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn output_limit_trims_the_page() {
    let dir = temp_dir("bytes");
    let body: String = (1..=30).map(|i| format!("needle{i}\n")).collect();
    fs::write(dir.join("a.txt"), body).unwrap();

    let res = run(
        request(json!({ "pattern": "needle", "path": dir.to_str().unwrap() })),
        None,
        800,
    )
    .unwrap();
    assert_eq!(res["truncated"], true);
    assert!(
        res["truncated_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "byte_limit")
    );
    assert!(res["output_bytes_omitted"].as_u64().unwrap() > 0);
    assert!(serde_json::to_vec(&res).unwrap().len() <= 800);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn binary_files_are_skipped_with_hint() {
    let dir = temp_dir("binary");
    fs::write(dir.join("a.txt"), b"needle\x00\n").unwrap();

    let res = search(json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
    assert_eq!(res["matches"].as_array().unwrap().len(), 0);
    assert_eq!(res["skipped_binary_files"], 1);
    assert!(res["hint"].as_str().unwrap().contains("binary"));

    fs::remove_dir_all(dir).ok();
}

#[test]
fn invalid_arguments_are_rejected() {
    for args in [
        json!({ "pattern": "x", "limit": 0 }),
        json!({ "pattern": "x", "limit": 1001 }),
        json!({ "pattern": "x", "offset": 10_001 }),
        json!({ "pattern": "x", "context": 11 }),
        json!({ "pattern": "x", "include": ["["] }),
        json!({ "pattern": "x", "files_with_matches": "yes" }),
        json!({ "pattern": "x", "path": "" }),
        json!({ "pattern": 1 }),
    ] {
        let err = parse_err(args);
        assert!(
            err.contains("[INVALID_ARGUMENTS]") || err.contains("[MISSING_PARAMETER]"),
            "{err}"
        );
    }
}

#[test]
fn invalid_patterns_are_rejected() {
    for q in ["", "(?s)", "a\\nb", "(?=x)"] {
        let err = parse_err(json!({ "pattern": q }));
        assert!(err.contains("[INVALID_PATTERN]"), "{q:?}: {err}");
        assert!(
            !err.contains(q) || q.is_empty(),
            "must not echo the pattern"
        );
    }
}

#[test]
fn dot_git_is_rejected() {
    let err = run(request(json!({ "pattern": "x", "path": ".git" })), None, 0)
        .unwrap_err()
        .to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
}

#[test]
fn secret_paths_are_never_searched_or_replaced() {
    let dir = temp_dir("secret");
    fs::create_dir_all(dir.join(".ssh")).unwrap();
    fs::write(dir.join(".ssh/config"), "needle\n").unwrap();
    fs::write(dir.join(".env"), "needle\n").unwrap();
    fs::write(dir.join(".env.local"), "needle\n").unwrap();
    fs::write(dir.join(".envrc"), "needle\n").unwrap();
    fs::write(dir.join("normal.txt"), "needle\n").unwrap();
    let path = dir.to_str().unwrap();

    let res = search(json!({
        "pattern": "needle",
        "path": path,
        "include_hidden": true,
        "files_with_matches": true
    }));
    let files: Vec<&str> = res["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("normal.txt"));

    let res = replace(json!({
        "pattern": "needle",
        "replacement": "changed",
        "path": path,
        "include_hidden": true,
        "dry_run": true
    }));
    assert_eq!(res["files_changed"], 1);
    assert_eq!(res["replacements"], 1);

    for name in [".env", ".env.local", ".envrc", ".ssh/config"] {
        let direct = format!("{path}/{name}");
        let err = run(
            request(json!({ "pattern": "needle", "path": direct })),
            None,
            0,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("[SECURITY_VIOLATION]"), "{name}: {err}");
        let err = replace_err(json!({
            "pattern": "needle",
            "replacement": "changed",
            "path": direct
        }));
        assert!(err.contains("[SECURITY_VIOLATION]"), "{name}: {err}");
    }

    fs::remove_dir_all(dir).ok();
}

#[test]
fn search_module_spawns_no_process() {
    let src = include_str!("../tools_search.rs");
    for needle in ["Command::new", "run_captured", "std::process"] {
        assert!(!src.contains(needle), "search must not use {needle}");
    }
}

fn replace(args: Value) -> Value {
    let request = ReplaceRequest::parse(&args).unwrap();
    run_replace(request, None, 0).unwrap()
}

fn replace_err(args: Value) -> String {
    match ReplaceRequest::parse(&args) {
        Err(e) => e.to_string(),
        Ok(request) => match run_replace(request, None, 0) {
            Ok(_) => panic!("expected an error"),
            Err(e) => e.to_string(),
        },
    }
}

#[test]
fn replace_rewrites_every_match() {
    let dir = temp_dir("replace_basic");
    let file = dir.join("a.rs");
    fs::write(&file, "let old_name = 1;\nlet x = old_name;\n").unwrap();

    let res = replace(json!({
        "pattern": "old_name",
        "replacement": "new_name",
        "path": dir.to_str().unwrap()
    }));
    assert_eq!(res["files_changed"], 1);
    assert_eq!(res["replacements"], 2);
    assert_eq!(res["dry_run"], false);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "let new_name = 1;\nlet x = new_name;\n"
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_dry_run_writes_nothing() {
    let dir = temp_dir("replace_dry");
    let file = dir.join("a.txt");
    fs::write(&file, "alpha alpha\n").unwrap();

    let res = replace(json!({
        "pattern": "alpha",
        "replacement": "beta",
        "path": dir.to_str().unwrap(),
        "dry_run": true
    }));
    assert_eq!(res["dry_run"], true);
    assert_eq!(res["replacements"], 2);
    assert_eq!(fs::read_to_string(&file).unwrap(), "alpha alpha\n");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_keeps_line_endings_and_can_insert_lines() {
    let dir = temp_dir("replace_crlf");
    let file = dir.join("a.txt");
    fs::write(&file, b"one\r\ntwo\r\n").unwrap();

    replace(json!({
        "pattern": "two",
        "replacement": "TWO\nthree",
        "path": file.to_str().unwrap()
    }));
    assert_eq!(fs::read(&file).unwrap(), b"one\r\nTWO\nthree\r\n");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_fixed_strings_keeps_dollar_literal() {
    let dir = temp_dir("replace_literal");
    let file = dir.join("a.txt");
    fs::write(&file, "cost\n").unwrap();

    replace(json!({
        "pattern": "cost",
        "replacement": "$HOME",
        "fixed_strings": true,
        "path": file.to_str().unwrap()
    }));
    assert_eq!(fs::read_to_string(&file).unwrap(), "$HOME\n");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_expands_capture_groups_and_rejects_unknown_ones() {
    let dir = temp_dir("replace_groups");
    let file = dir.join("a.txt");
    fs::write(&file, "ab\n").unwrap();

    replace(json!({
        "pattern": "(a)(b)",
        "replacement": "$2$1",
        "path": file.to_str().unwrap()
    }));
    assert_eq!(fs::read_to_string(&file).unwrap(), "ba\n");

    // `$1` with no group would expand to an empty string.
    let err = replace_err(json!({ "pattern": "a+", "replacement": "$1" }));
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");
    let err = replace_err(json!({ "pattern": "a", "replacement": "cost $HOME" }));
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_anchors_match_each_line() {
    let dir = temp_dir("replace_anchor");
    let file = dir.join("a.txt");
    fs::write(&file, "foo\r\nbar\r\n").unwrap();

    // `search_text` sees two lines; `^foo$` must match the first on both LF
    // and CRLF files, exactly like the search view.
    let res = replace(json!({
        "pattern": "^foo$",
        "replacement": "baz",
        "path": file.to_str().unwrap()
    }));
    assert_eq!(res["replacements"], 1);
    assert_eq!(fs::read(&file).unwrap(), b"baz\r\nbar\r\n");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_expands_the_whole_match_as_dollar_zero() {
    let dir = temp_dir("replace_zero");
    let file = dir.join("a.txt");
    fs::write(&file, "id=42\n").unwrap();

    // Group 0 is the whole match, so `$0` / `${0}` are valid without any group.
    replace(json!({
        "pattern": "\\d+",
        "replacement": "<$0|${0}>",
        "path": file.to_str().unwrap()
    }));
    assert_eq!(fs::read_to_string(&file).unwrap(), "id=<42|42>\n");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_skips_binary_files() {
    let dir = temp_dir("replace_binary");
    let file = dir.join("a.bin");
    fs::write(&file, b"needle\x00\n").unwrap();

    let res = replace(json!({
        "pattern": "needle",
        "replacement": "x",
        "path": dir.to_str().unwrap()
    }));
    assert_eq!(res["files_changed"], 0);
    assert_eq!(res["skipped_binary_files"], 1);
    assert_eq!(fs::read(&file).unwrap(), b"needle\x00\n");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_refuses_to_write_past_the_hit_limit() {
    let dir = temp_dir("replace_limit");
    let file = dir.join("big.txt");
    let content = "needle\n".repeat(MAX_REPLACE_HITS + 1);
    fs::write(&file, &content).unwrap();

    let err = replace_err(json!({
        "pattern": "needle",
        "replacement": "x",
        "path": file.to_str().unwrap()
    }));
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");
    assert_eq!(fs::read_to_string(&file).unwrap(), content);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn replace_rejects_search_only_arguments() {
    for args in [
        json!({ "pattern": "a", "replacement": "b", "limit": 1 }),
        json!({ "pattern": "a", "replacement": "b", "offset": 0 }),
        json!({ "pattern": "a", "replacement": "b", "context": 1 }),
        json!({ "pattern": "a", "replacement": "b", "invert": true }),
        json!({ "pattern": "a", "replacement": "b", "input": "a" }),
        json!({ "pattern": "a" }),
        json!({ "pattern": "", "replacement": "b" }),
        json!({ "pattern": "(?s)a", "replacement": "b" }),
    ] {
        let err = replace_err(args);
        assert!(
            err.contains("[INVALID_ARGUMENTS]")
                || err.contains("[INVALID_PATTERN]")
                || err.contains("[MISSING_PARAMETER]"),
            "{err}"
        );
    }
}

/// The old `query` key must fail loudly instead of rewriting nothing.
#[test]
fn both_text_tools_reject_the_old_query_key() {
    let err = parse_err(json!({ "query": "x" }));
    assert!(err.contains("[MISSING_PARAMETER]"), "{err}");

    let err = replace_err(json!({ "query": "x", "replacement": "y" }));
    assert!(err.contains("[MISSING_PARAMETER]"), "{err}");
}

#[cfg(unix)]
#[test]
fn replace_keeps_file_mode_and_skips_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = temp_dir("replace_mode");
    let file = dir.join("run.sh");
    fs::write(&file, "echo needle\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let link = dir.join("link.sh");
    symlink(&file, &link).unwrap();

    replace(json!({
        "pattern": "needle",
        "replacement": "stone",
        "path": dir.to_str().unwrap()
    }));

    let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "mode must survive the rewrite");
    assert_eq!(fs::read_to_string(&file).unwrap(), "echo stone\n");
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());

    fs::remove_dir_all(dir).ok();
}
