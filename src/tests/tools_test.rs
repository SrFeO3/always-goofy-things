use super::*;
use std::fs;

use crate::startup::{GitAutoConfirm, KbAutoConfirm, MiniPythonAutoConfirm};

fn execute_str_replace(args: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    super::execute_str_replace(args)
}

fn tool_context<F>(is_enabled: F) -> ToolExecutionContext<'static, F>
where
    F: Fn(&str) -> bool,
{
    ToolExecutionContext::new(None, None, None, is_enabled)
}

// Helper to generate a unique temporary path for testing (relative path)
fn get_temp_path(name: &str) -> std::path::PathBuf {
    // Tests run with CWD = package root; register it as the workspace root
    crate::tools::set_workspace_root(
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
    );
    fs::create_dir_all("./tmp").ok();
    let mut path = std::path::Path::new("./tmp").to_path_buf();
    path.push(format!(
        "agt_test_{}_{}",
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    path
}

#[test]
fn test_read_file() {
    let path = get_temp_path("read");
    fs::write(&path, "line1\nline2\nline3\nline4").unwrap();
    let path_str = path.to_str().unwrap();

    // Test full file read
    let args = json!({
        "path": path_str,
    });
    let val = execute_read_file(&args).unwrap();
    assert_eq!(val["total"], 4);
    assert_eq!(val["unit"], "lines");
    assert!(val["content"].as_str().unwrap().contains("line4"));

    // Test specific line range read (lines 2-3)
    let args = json!({
        "path": path_str,
        "start": Some(2),
        "end": Some(3)
    });
    let val = execute_read_file(&args).unwrap();
    assert_eq!(val["content"], "line2\nline3");
    assert_eq!(val["start"], 2);
    assert_eq!(val["end"], 3);
    assert!(val["truncated"].as_bool().unwrap());

    fs::remove_file(path).ok();
}

#[test]
fn test_read_file_text_range_errors() {
    let path = get_temp_path("read_errors");
    fs::write(&path, "line1\nline2\nline3\nline4").unwrap();
    let path_str = path.to_str().unwrap();

    // start=0 violates 1-based numbering.
    let args = json!({ "path": path_str, "start": 0, "end": 2 });
    let err = execute_read_file(&args).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("[INVALID_ARGUMENTS]"), "{}", msg);
    assert!(msg.contains("1 <= start <= end <= total"), "{}", msg);
    assert!(msg.contains("total lines: 4"), "{}", msg);

    // start > end (including end=0).
    let args = json!({ "path": path_str, "start": 3, "end": 2 });
    assert!(
        execute_read_file(&args)
            .unwrap_err()
            .to_string()
            .contains("[INVALID_ARGUMENTS]")
    );
    let args = json!({ "path": path_str, "start": 1, "end": 0 });
    assert!(
        execute_read_file(&args)
            .unwrap_err()
            .to_string()
            .contains("[INVALID_ARGUMENTS]")
    );

    // Out of bounds: never clamped, always an error.
    let args = json!({ "path": path_str, "start": 1, "end": 99 });
    let err = execute_read_file(&args).unwrap_err();
    assert!(err.to_string().contains("total lines: 4"), "{}", err);
    let args = json!({ "path": path_str, "start": 99, "end": 100 });
    assert!(
        execute_read_file(&args)
            .unwrap_err()
            .to_string()
            .contains("[INVALID_ARGUMENTS]")
    );

    fs::remove_file(path).ok();
}

#[test]
fn test_read_file_rejects_range_on_image() {
    // classify_file keys off the extension; a dummy file suffices.
    let path = get_temp_path("read_img");
    fs::write(&path, "not really a png").unwrap();
    let mut img_path = path.clone();
    img_path.set_extension("png");
    fs::rename(&path, &img_path).unwrap();
    let img_str = img_path.to_str().unwrap();

    // A range on an image is rejected with guidance, not silently ignored.
    let args = json!({ "path": img_str, "start": 1, "end": 2 });
    let err = execute_read_file(&args).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("[INVALID_ARGUMENTS]"), "{}", msg);
    assert!(msg.contains("only apply to text and PDF"), "{}", msg);

    // Without a range the image is read normally.
    let args = json!({ "path": img_str });
    assert!(execute_read_file(&args).is_ok());

    fs::remove_file(img_path).ok();
}

#[test]
fn test_read_file_pdf_pages() {
    use pdf_oxide::api::Pdf;

    let path = std::env::temp_dir().join(format!("read_file_pdf_{}.pdf", std::process::id()));
    let mut pdf =
        Pdf::from_markdown("# One\n\nBody one.\n\n## Two\n\nBody two.").expect("create pdf");
    pdf.save(&path).expect("save pdf");
    let path_str = path.to_string_lossy().to_string();

    // Full read: pages unit, review text as content.
    let args = json!({ "path": path_str });
    let val = execute_read_file(&args).unwrap();
    assert_eq!(val["unit"], "pages");
    assert!(val["total"].as_u64().unwrap() >= 1);
    assert!(val["content"].as_str().unwrap().contains("[pdf-review]"));
    assert!(val["content"].as_str().unwrap().contains("--- page 1 ---"));

    // Page range read.
    let args = json!({ "path": path_str, "start": 1, "end": 1 });
    let val = execute_read_file(&args).unwrap();
    assert_eq!(val["start"], 1);
    assert_eq!(val["end"], 1);
    assert!(val["content"].as_str().unwrap().contains("extracted p.1"));

    // Invalid page range.
    let args = json!({ "path": path_str, "start": 99, "end": 100 });
    let err = execute_read_file(&args).unwrap_err();
    assert!(err.to_string().contains("[INVALID_ARGUMENTS]"), "{}", err);

    fs::remove_file(path).ok();
}

#[test]
fn test_write_file() {
    let path = get_temp_path("write");
    let path_str = path.to_str().unwrap();
    let content = "test content for write_file";
    let args = json!({
        "path": path_str,
        "content": content
    });

    let val = execute_write_file(&args).unwrap();
    assert_eq!(val["path"], path_str);
    assert_eq!(val["bytes_written"], content.len() as u64);

    let actual_content = fs::read_to_string(path_str).unwrap();
    assert_eq!(actual_content, content);

    fs::remove_file(path).ok();
}

#[test]
fn test_str_replace_exact_and_fuzzy() {
    let path = get_temp_path("replace");
    fs::write(&path, "fn main() {\n    println!( \"hello\" );\n}").unwrap();
    let path_str = path.to_str().unwrap();

    // Match
    let _res1 = execute_str_replace(
        &json!({ "path": path_str, "old_string": "println!( \"hello\" );", "new_string": "println!(\"world\");" }),
    );

    let content = fs::read_to_string(path_str).unwrap();
    assert!(content.contains("println!(\"world\");"));

    // Fuzzy match
    let res2 = execute_str_replace(
        &json!({ "path": path_str, "old_string": "println! ( \"world\" ) ;", "new_string": "fixed();" }),
    );
    let res2 = res2.unwrap();
    assert_ne!(res2["match_type"], "exact_match", "expected a fuzzy stage");
    assert!(
        res2["match_message"].as_str().unwrap().contains("mismatch"),
        "Fuzzy match failed: {}",
        res2
    );

    let content = fs::read_to_string(path_str).unwrap();
    assert!(content.contains("fixed();"));

    fs::remove_file(path).ok();
}

#[test]
fn test_four_stage_fuzzy_match() {
    let path = get_temp_path("four_stage");
    let path_str = path.to_str().unwrap();

    // Case 1: Exact match
    fs::write(&path, "fn hello() {\n    println!(\"hi\");\n}").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "println!(\"hi\");",
        "new_string": "println!(\"bye\");"
    }));
    assert_eq!(res.as_ref().unwrap()["match_type"], "exact_match");
    assert!(
        res.as_ref().unwrap().get("match_message").is_none(),
        "exact match needs no explanatory message"
    );
    assert!(
        fs::read_to_string(path_str)
            .unwrap()
            .contains("println!(\"bye\");")
    );

    // Case 2: Space-fuzzy match (Space count difference - avoid substring match)
    fs::write(&path, "let x = 1  +  2;").unwrap(); // double spaces
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "let x = 1 + 2;", // single spaces
        "new_string": "let x = 3;"
    }));
    assert_eq!(res.as_ref().unwrap()["match_type"], "space_fuzzy_match");
    assert_eq!(
        res.as_ref().unwrap()["match_message"],
        "Space count mismatch: matched by allowing flexible space runs."
    );
    assert!(res.as_ref().unwrap().get("fuzzy_match_detail").is_some());

    // Case 3: Tab-fuzzy match (Tab vs Space)
    fs::write(&path, "fn hello() {\n\tprintln!(\"hi\");\n}").unwrap(); // tab
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "    println!(\"hi\");", // 4 spaces
        "new_string": "println!(\"bye\");"
    }));
    assert_eq!(res.as_ref().unwrap()["match_type"], "tab_fuzzy_match");
    assert_eq!(
        res.as_ref().unwrap()["match_message"],
        "Tab/Space mismatch: matched by treating tabs and spaces as equivalent."
    );
    assert!(res.as_ref().unwrap().get("fuzzy_match_detail").is_some());

    // Case 4: Full-fuzzy match (Line break/Structure difference)
    fs::write(&path, "fn hello() {\n    println!(\"hi\");\n}").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn hello() { println!(\"hi\"); }", // flattened
        "new_string": "fn hello() { /* replaced */ }"
    }));
    assert_eq!(res.as_ref().unwrap()["match_type"], "full_fuzzy_match");
    assert_eq!(
        res.as_ref().unwrap()["match_message"],
        "Line break/Structure mismatch: matched by ignoring all whitespace and newlines."
    );
    assert!(res.as_ref().unwrap().get("fuzzy_match_detail").is_some());

    // Case 5: Regex meta-characters in full-fuzzy (Ensure they are escaped)
    fs::write(&path, "fn foo(x: i32) { x + 1 }").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn foo ( x : i32 ) { x + 1 }", // added spaces
        "new_string": "fn foo(x: i32) { x + 2 }"
    }));
    assert_eq!(res.as_ref().unwrap()["match_type"], "tab_fuzzy_match");
    assert_eq!(
        res.as_ref().unwrap()["match_message"],
        "Tab/Space mismatch: matched by treating tabs and spaces as equivalent."
    );
    assert!(
        fs::read_to_string(path_str)
            .unwrap()
            .contains("fn foo(x: i32) { x + 2 }")
    );

    fs::remove_file(path).ok();
}

#[test]
fn test_str_replace_ambiguous_and_no_match() {
    let path = get_temp_path("ambiguous_no_match");
    let path_str = path.to_str().unwrap();

    // 1. Ambiguous match: multiple fuzzy matches
    // Content has double spaces, search string has single spaces.
    // This avoids the "Exact Match" shortcut (since count != 1) and
    // triggers the Space-Fuzzy stage which should find 2 matches.
    fs::write(
        &path,
        r"fn  foo() {}
fn  foo() {}
",
    )
    .unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn foo() {}",
        "new_string": "fixed();"
    }));

    assert!(res.is_err(), "Expected error for ambiguous match");
    assert!(res.unwrap_err().to_string().contains("AMBIGUOUS_MATCH"));

    // 2. No match at all
    fs::write(&path, "purely different content").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "not found",
        "new_string": "replacement"
    }));
    assert!(res.is_err(), "Expected error for no match");
    assert!(res.unwrap_err().to_string().contains("NO_MATCH"));

    fs::remove_file(path).ok();
}

#[test]
fn test_str_replace_escape_hint_in_no_match_error() {
    // Spec example: file has plain quotes, LLM sends `\"` (backslash + quote) pairs.
    let path = get_temp_path("escape_hint");
    let path_str = path.to_str().unwrap();
    let original = "- [ ] Verify the \"Verify list\" in todo.md\n";
    fs::write(&path, original).unwrap();
    // Over-escape every quote, as the LLM did in the spec example.
    let old_s = original.replace('"', "\\\"").trim_end().to_string();
    let new_s = old_s.replace("- [ ]", "- [x]");
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": old_s,
        "new_string": new_s
    }));
    let err = res.unwrap_err().to_string();
    assert!(err.contains("NO_MATCH"), "{}", err);
    assert!(err.contains("ESCAPE_HINT"), "{}", err);
    assert!(err.contains("(backslash + quote) x 2"), "{}", err);
    assert!(err.contains("Note: your new_string"), "{}", err);
    // Feedback only: the file must stay unchanged.
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    fs::remove_file(path).ok();
}

#[test]
fn test_str_replace_literal_backslash_n_still_matches_exactly() {
    // Non-regression: literal `\n` in the file still matches exactly.
    let path = get_temp_path("literal_backslash_n");
    let path_str = path.to_str().unwrap();
    let old_s = "let s = \"a\\nb\";"; // literal backslash + n inside the code
    let new_s = "let s = \"c\\nd\";";
    fs::write(&path, format!("{}\n", old_s)).unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": old_s,
        "new_string": new_s
    }));
    assert!(
        res.is_ok(),
        "literal `\\n` must match exactly, got: {:?}",
        res.err()
    );
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains(new_s), "{}", content);
    fs::remove_file(path).ok();
}

#[test]
fn test_fuzzy_mismatch_report_all_patterns() {
    // 1. whitespace_only - leading indentation diff
    let report = build_fuzzy_mismatch_report("foo bar", "  foo bar");
    println!("\n=== whitespace_only: leading indent ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    // 2. whitespace_only - trailing whitespace diff
    let report = build_fuzzy_mismatch_report("foo bar", "foo bar    ");
    println!("\n=== whitespace_only: trailing ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    // 3. whitespace_only - internal spacing diff
    let report = build_fuzzy_mismatch_report("foo  bar", "foo   bar");
    println!("\n=== whitespace_only: internal gap ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    // 4. whitespace_only - different internal gap count (per-gap values differ)
    let report = build_fuzzy_mismatch_report("foo  bar  baz", "foo bar baz");
    println!("\n=== whitespace_only: per-gap diff ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    // 5. whitespace_only - tab vs space (unspecified)
    let report = build_fuzzy_mismatch_report("foo\tbar", "foo bar");
    println!("\n=== whitespace_only: tab vs space (unspecified) ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    // 6. extra_line - different line counts (same tokens)
    let report = build_fuzzy_mismatch_report("foo bar\nbaz", "foo\nbar\nbaz");
    println!("\n=== whitespace_only: extra line ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}

#[test]
fn test_fuzzy_vs_report_gap_analysis() {
    // Simulate the fuzzy matching regex to find mismatches
    // between what fuzzy CAN match vs what report CAN detect

    // CASE A: provided has tab, actual has spaces
    // Fuzzy regex: "foo\tbar" -> regex::escape -> "foo\tbar" (tab stays literal, NOT \s*)
    // So fuzzy would FAIL to match "foo  bar" (no mismatch report generated!)
    // This is a GAP: NO_REPORT because fuzzy itself fails
    let re = Regex::new(r"foo\tbar").unwrap();
    assert!(
        !re.is_match("foo  bar"),
        "Expected fuzzy match to FAIL (tab in provided, spaces in file)"
    );
    println!("\n=== CASE A: tab vs spaces -> fuzzy FAILs, NO report generated ===");

    // CASE B: provided has space, actual has tab
    // Fuzzy regex: "foo bar" -> regex::escape -> "foo" + "\s*" + "bar"
    // So fuzzy WOULD match "foo\tbar" (mismatch report IS generated)
    let re = Regex::new(r"foo\s*bar").unwrap();
    assert!(
        re.is_match("foo\tbar"),
        "Expected fuzzy match to SUCCEED (space in provided, tab in file)"
    );
    // What does the report say?
    let report = build_fuzzy_mismatch_report("foo bar", "foo\tbar");
    println!("\n=== CASE B: space vs tab -> fuzzy SUCCEEDS, report says ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    // split_whitespace splits both on space and tab -> tokens are ["foo", "bar"] == ["foo", "bar"]
    // So report says "whitespace_only" with "unspecified whitespace difference" (tab vs space)

    // CASE C: provided has newline, actual has spaces
    // Fuzzy regex: "foo\nbar" -> regex::escape -> "foo\nbar" (newline stays literal, NOT \s*)
    // So fuzzy would FAIL to match "foo  bar" (no mismatch report generated!)
    let re = Regex::new(r"foo\nbar").unwrap();
    assert!(
        !re.is_match("foo  bar"),
        "Expected fuzzy match to FAIL (newline in provided, spaces in file)"
    );
    println!("\n=== CASE C: newline vs spaces -> fuzzy FAILs, NO report generated ===");

    // CASE D: provided has space, actual has newline (cross-line match!)
    // Fuzzy regex: "foo bar" -> regex::escape -> "foo\s*bar"
    // \s* matches newline -> fuzzy WOULD match "foo\nbar"
    let re = Regex::new(r"foo\s*bar").unwrap();
    assert!(
        re.is_match("foo\nbar"),
        "Expected fuzzy match to SUCCEED (space in provided, newline in file)"
    );
    let report = build_fuzzy_mismatch_report("foo bar", "foo\nbar");
    println!("\n=== CASE D: space vs newline -> fuzzy SUCCEEDS (cross-line!), report says ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    // split_whitespace: ["foo", "bar"] == ["foo", "bar"] -> whitespace_only, but
    // provided has 1 line, actual has 2 lines -> extra_line + unspecified diff

    // CASE E: provided has extra internal whitespace run (double space vs single space)
    // Fuzzy regex: "foo  bar" -> regex::escape -> "foo  bar" -> replace space -> "foo\s*\s*bar"
    // (each space independently becomes \s*)
    // This still matches "foo bar" (single space), because \s* matches 0
    let re = Regex::new(r"foo\s*\s*bar").unwrap();
    assert!(
        re.is_match("foo bar"),
        "Expected fuzzy match to SUCCEED (double space in provided, single in file)"
    );
    let report = build_fuzzy_mismatch_report("foo  bar", "foo bar");
    println!("\n=== CASE E: double space vs single -> fuzzy SUCCEEDS, report says ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    // split_whitespace: ["foo", "bar"] == ["foo", "bar"] -> whitespace_only
    // leading=0,0  trailing=0,0  internal_ws: provided="  " (2), actual=" " (1)

    // CASE F: provided has trailing newline, actual does not
    // Fuzzy regex: "foo bar\n" -> escape -> "foo bar\n" -> replace space -> "foo\s*bar\n"
    // The trailing \n is literal -> requires actual to end with newline
    let re = Regex::new(r"foo\s*bar\n").unwrap();
    assert!(
        !re.is_match("foo bar"),
        "Expected fuzzy match to FAIL (trailing newline in provided, none in file)"
    );
    println!("\n=== CASE F: trailing newline -> fuzzy FAILs, NO report generated ===");
}

#[test]
fn test_list_directory() {
    // Test directory listing for the project root
    let res = execute_list_directory(&json!({ "path": "." }), 0).unwrap();
    let entries: Vec<&str> = res["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(entries.contains(&"src"));
    assert!(entries.contains(&"Cargo.toml") || entries.contains(&"Cargo.lock"));
}

fn list_names(res: &serde_json::Value) -> Vec<String> {
    res["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_list_directory_hidden_and_sorted() {
    let dir = get_temp_path("ls_hidden");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("b.txt"), "b").unwrap();
    fs::write(dir.join("a.txt"), "a").unwrap();
    fs::write(dir.join(".hidden"), "h").unwrap();

    let res = execute_list_directory(&json!({ "path": dir.to_str().unwrap() }), 0).unwrap();
    assert_eq!(list_names(&res), vec!["a.txt", "b.txt", "sub"]);
    assert_eq!(res["truncated"], false);
    assert!(res.get("hint").is_none());

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "include_hidden": true }),
        0,
    )
    .unwrap();
    assert!(list_names(&res).contains(&".hidden".to_string()));

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_pagination() {
    let dir = get_temp_path("ls_page");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..5 {
        fs::write(dir.join(format!("f{i}.txt")), "x").unwrap();
    }

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "offset": 2, "limit": 2 }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["f2.txt", "f3.txt"]);
    assert_eq!(res["truncated"], true);
    assert_eq!(res["next_offset"], json!(4));
    assert!(res.get("hint").is_some());

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "offset": 4, "limit": 2 }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["f4.txt"]);
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());

    // An offset past the end yields an empty, non-truncated page.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "offset": 10, "limit": 2 }),
        0,
    )
    .unwrap();
    assert!(list_names(&res).is_empty());
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_recursive() {
    let dir = get_temp_path("ls_rec");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("top.txt"), "t").unwrap();
    fs::write(dir.join("sub").join("deep.txt"), "d").unwrap();

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["sub", "sub/deep.txt", "top.txt"]);
    let sub = res["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "sub")
        .unwrap();
    assert_eq!(sub["type"], "directory");
    assert!(sub.get("size").is_none(), "directories omit size");
    let deep = res["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "sub/deep.txt")
        .unwrap();
    assert!(deep.get("size").is_some(), "files carry size");
    assert_eq!(res["truncated"], false);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_name_filters() {
    let dir = get_temp_path("ls_name");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("main.rs"), "r").unwrap();
    fs::write(dir.join("lib.rs"), "r").unwrap();
    fs::write(dir.join("notes.md"), "m").unwrap();
    fs::write(dir.join("sub").join("deep.rs"), "d").unwrap();
    fs::write(dir.join("sub").join("test_helper.rs"), "t").unwrap();

    // ends_with: full recursive set narrowed to Rust sources.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "file_name_ends_with": ".rs" }),
        0,
    )
    .unwrap();
    assert_eq!(
        list_names(&res),
        vec!["lib.rs", "main.rs", "sub/deep.rs", "sub/test_helper.rs"]
    );

    // contains: a filtered-out directory is still descended into.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "file_name_contains": "test" }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["sub/test_helper.rs"]);

    // starts_with + ends_with combine with AND.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "file_name_starts_with": "test_", "file_name_ends_with": ".rs" }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["sub/test_helper.rs"]);

    // Non-recursive: names only, no descent.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "file_name_ends_with": ".rs" }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["lib.rs", "main.rs"]);

    // Empty string means no filtering.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "file_name_ends_with": "" }),
        0,
    )
    .unwrap();
    assert_eq!(
        list_names(&res),
        vec!["lib.rs", "main.rs", "notes.md", "sub"]
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_exclude_dirs() {
    let dir = get_temp_path("ls_excl");
    fs::create_dir_all(dir.join("target").join("build")).unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("target").join("build").join("out.rs"), "x").unwrap();
    fs::write(dir.join("target").join("cached.txt"), "x").unwrap();
    fs::write(dir.join("src").join("main.rs"), "x").unwrap();
    fs::write(dir.join("top.rs"), "x").unwrap();

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "exclude_dirs": ["target"] }),
        0,
    )
    .unwrap();
    // The excluded directory itself is not listed either.
    assert_eq!(list_names(&res), vec!["src", "src/main.rs", "top.rs"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_entry_type() {
    let dir = get_temp_path("ls_type");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("a.txt"), "a").unwrap();

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "entry_type": "file" }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["a.txt"]);

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "entry_type": "directory" }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["sub"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_offset_counts_filtered_entries() {
    let dir = get_temp_path("ls_off");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..5 {
        fs::write(dir.join(format!("f{i}.txt")), "x").unwrap();
        fs::write(dir.join(format!("g{i}.md")), "x").unwrap();
    }

    // The filtered set is f0..f4; offset applies to it, not to the raw walk.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "file_name_ends_with": ".txt", "offset": 2, "limit": 2 }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["f2.txt", "f3.txt"]);
    assert_eq!(res["next_offset"], json!(4));

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_rejects_bad_filters() {
    let dir = get_temp_path("ls_bad");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), "a").unwrap();

    // A slash belongs in `path`, never in the name-only filters.
    for bad in [
        json!({ "path": dir.to_str().unwrap(), "file_name_ends_with": "src/main.rs" }),
        json!({ "path": dir.to_str().unwrap(), "file_name_contains": 42 }),
        json!({ "path": dir.to_str().unwrap(), "entry_type": "symlink" }),
        json!({ "path": dir.to_str().unwrap(), "entry_type": 1 }),
        json!({ "path": dir.to_str().unwrap(), "exclude_dirs": ["a/b"] }),
        json!({ "path": dir.to_str().unwrap(), "exclude_dirs": [".."] }),
        json!({ "path": dir.to_str().unwrap(), "exclude_dirs": "target" }),
    ] {
        let err = execute_list_directory(&bad, 0).unwrap_err();
        assert!(
            err.to_string().contains("INVALID_ARGUMENTS"),
            "{bad} must be rejected: {err}"
        );
    }

    // Too many exclusions are rejected instead of silently truncated.
    let many: Vec<String> = (0..21).map(|i| format!("d{i}")).collect();
    let err = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "exclude_dirs": many }),
        0,
    )
    .unwrap_err();
    assert!(err.to_string().contains("INVALID_ARGUMENTS"), "{err}");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_exclude_dirs_nested() {
    let dir = get_temp_path("ls_excl_nest");
    fs::create_dir_all(dir.join("a").join("target")).unwrap();
    fs::create_dir_all(dir.join("b")).unwrap();
    fs::write(dir.join("a").join("target").join("out.rs"), "x").unwrap();
    fs::write(dir.join("a").join("keep.rs"), "x").unwrap();
    fs::write(dir.join("b").join("main.rs"), "x").unwrap();

    // Exclusion applies at any depth: no listing, no descent.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "exclude_dirs": ["target"] }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["a", "a/keep.rs", "b", "b/main.rs"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_exclude_dirs_allows_double_dots_in_name() {
    let dir = get_temp_path("ls_dots");
    fs::create_dir_all(dir.join("foo..bar")).unwrap();
    fs::write(dir.join("foo..bar").join("x.txt"), "x").unwrap();
    fs::write(dir.join("keep.txt"), "x").unwrap();

    // ".." is only rejected as a whole name; "foo..bar" is a legal name.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "exclude_dirs": ["foo..bar"] }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["keep.txt"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_file_type_still_descends() {
    let dir = get_temp_path("ls_file_desc");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub").join("deep.rs"), "x").unwrap();
    fs::write(dir.join("top.txt"), "x").unwrap();

    // Directories are descended into even though only files are listed.
    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true, "entry_type": "file" }),
        0,
    )
    .unwrap();
    assert_eq!(list_names(&res), vec!["sub/deep.rs", "top.txt"]);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_exact_limit_is_not_truncated() {
    let dir = get_temp_path("ls_exact");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..3 {
        fs::write(dir.join(format!("f{i}.txt")), "x").unwrap();
    }

    let res =
        execute_list_directory(&json!({ "path": dir.to_str().unwrap(), "limit": 3 }), 0).unwrap();
    assert_eq!(list_names(&res), vec!["f0.txt", "f1.txt", "f2.txt"]);
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_no_match_has_no_hint() {
    let dir = get_temp_path("ls_nomatch");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), "a").unwrap();

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "file_name_ends_with": ".zzz" }),
        0,
    )
    .unwrap();
    assert!(list_names(&res).is_empty());
    assert_eq!(res["truncated"], false);
    assert!(res.get("next_offset").is_none());
    assert!(res.get("hint").is_none());

    fs::remove_dir_all(dir).ok();
}

#[cfg(unix)]
#[test]
fn test_list_directory_does_not_follow_symlinked_dirs() {
    let dir = get_temp_path("ls_link");
    fs::create_dir_all(dir.join("real")).unwrap();
    fs::write(dir.join("real").join("inner.txt"), "x").unwrap();
    std::os::unix::fs::symlink("real", dir.join("link")).unwrap();

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true }),
        0,
    )
    .unwrap();
    let names = list_names(&res);
    let link = res["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "link")
        .unwrap();
    assert_eq!(link["type"], "file", "symlinked dir must not be followed");
    assert!(!names.contains(&"link/inner.txt".to_string()));
    assert_eq!(names.iter().filter(|n| *n == "real/inner.txt").count(), 1);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_respects_max_result_bytes() {
    let dir = get_temp_path("ls_bytes");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..30 {
        fs::write(dir.join(format!("entry_{i:02}.txt")), "x").unwrap();
    }

    let full = execute_list_directory(&json!({ "path": dir.to_str().unwrap() }), 0).unwrap();
    assert_eq!(full["entries"].as_array().unwrap().len(), 30);
    assert_eq!(full["truncated"], false);

    let capped = execute_list_directory(&json!({ "path": dir.to_str().unwrap() }), 400).unwrap();
    let kept = capped["entries"].as_array().unwrap().len();
    assert!(kept > 0 && kept < 30, "should trim entries: {kept}");
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["next_offset"], json!(kept));
    assert!(capped.get("hint").is_some());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn test_list_directory_missing_path_is_generic() {
    let missing = format!("./tmp/agt_missing_ls_{}", std::process::id());
    let err = execute_list_directory(&json!({ "path": missing }), 0)
        .unwrap_err()
        .to_string();
    assert!(err.contains("[DIRECTORY_READ_FAILED]"), "{err}");
    assert!(!err.contains(&missing), "must not leak the path: {err}");
}

#[cfg(unix)]
#[test]
fn test_list_directory_recursive_skips_unreadable_subdir() {
    use std::os::unix::fs::PermissionsExt;

    let dir = get_temp_path("ls_perm");
    fs::create_dir_all(dir.join("ok")).unwrap();
    fs::create_dir_all(dir.join("locked")).unwrap();
    fs::write(dir.join("ok").join("a.txt"), "a").unwrap();
    fs::write(dir.join("locked").join("secret.txt"), "s").unwrap();

    let locked = dir.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Running as root can still read it; skip the behavioral assertion there.
    if fs::read_dir(&locked).is_ok() {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).ok();
        fs::remove_dir_all(dir).ok();
        return;
    }

    let res = execute_list_directory(
        &json!({ "path": dir.to_str().unwrap(), "recursive": true }),
        0,
    )
    .unwrap();
    let names = list_names(&res);
    assert!(names.contains(&"ok/a.txt".to_string()));
    assert!(!names.iter().any(|n| n.contains("secret.txt")));
    assert!(names.contains(&"locked".to_string()));

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).ok();
    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn test_grep_search() {
    // Search for a function definition within the project source
    let res =
        execute_grep_search(&json!({ "query": "pub fn get_tool_definitions", "path": "src" }))
            .await
            .unwrap();
    let matches: Vec<&str> = res["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(matches.iter().any(|p| p.contains("tools.rs")));
    assert!(res["total_matches"].as_u64().unwrap() > 0);
    assert_eq!(res["truncated"], false);
    assert!(
        res.get("output_bytes_omitted").is_none(),
        "normal results must not carry the omitted field"
    );
    assert!(
        res.get("hint").is_none(),
        "normal results must not carry a truncation hint"
    );
}

#[tokio::test]
async fn test_grep_search_accepts_leading_dash_query() {
    let dir = get_temp_path("grep_dash");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("flags.txt");
    fs::write(&file, "--verbose\nother\n").unwrap();

    let res = execute_grep_search(&json!({
        "query": "--verbose",
        "path": dir.to_str().unwrap()
    }))
    .await
    .unwrap();
    let matches = res["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["text"], "--verbose");

    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn test_grep_search_files_with_matches() {
    let dir = get_temp_path("grep_files");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("b.txt"), "needle\n").unwrap();
    fs::write(dir.join("a.txt"), "needle\n").unwrap();
    fs::write(dir.join("c.txt"), "other\n").unwrap();

    let res = execute_grep_search(&json!({
        "query": "needle",
        "path": dir.to_str().unwrap(),
        "files_with_matches": true
    }))
    .await
    .unwrap();
    let files = res["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(files[0].as_str().unwrap().ends_with("a.txt"));
    assert!(files[1].as_str().unwrap().ends_with("b.txt"));
    assert_eq!(res["total_files"], 2);
    assert!(res.get("matches").is_none());
    assert!(res.get("total_matches").is_none());
    assert_eq!(res["truncated"], false);

    // No matches -> empty files list, not an error.
    let res = execute_grep_search(&json!({
        "query": "absent_token",
        "path": dir.to_str().unwrap(),
        "files_with_matches": true
    }))
    .await
    .unwrap();
    assert_eq!(res["files"].as_array().unwrap().len(), 0);
    assert_eq!(res["total_files"], 0);

    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn test_grep_search_errors_are_generic() {
    let err = execute_grep_search(&json!({ "query": "(?=foo)", "path": "." }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_QUERY]"), "{err}");
    assert!(!err.contains("(?=foo)"), "must not echo the query: {err}");

    let err = execute_grep_search(&json!({ "query": "", "path": "." }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_QUERY]"), "{err}");

    let missing = format!("./tmp/agt_missing_grep_{}", std::process::id());
    let err = execute_grep_search(&json!({ "query": "foo", "path": missing }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[GREP_FAILED]"), "{err}");
    assert!(!err.contains(&missing), "must not leak the path: {err}");
}

#[test]
fn test_is_strict_grep_pattern_allow_list() {
    for ok in [
        "foo",
        "foo.*bar",
        "^fn main\\(",
        "a|b",
        "[a-z]+",
        "日本語",
        "--verbose",
        "a{2,3}",
        "foo\\.bar",
        "a\\[b\\]",
        "a\\*b",
    ] {
        assert!(super::is_strict_grep_pattern(ok), "should allow: {ok}");
    }

    for bad in [
        "",
        "(?=foo)",
        "(?:foo)",
        "(?i)foo",
        "\\1",
        "\\d+",
        "\\w",
        "\\bfoo",
        "[[:alpha:]]",
        "foo\nbar",
        "foo\tbar",
        "[abc",
        "(abc",
        "abc)",
        "\\",
        "a\\",
        "a\\nb",
    ] {
        assert!(
            !super::is_strict_grep_pattern(bad),
            "should reject: {bad:?}"
        );
    }
    assert!(!super::is_strict_grep_pattern(
        &"a".repeat(crate::reflex_literal::MAX_GREP_PATTERN_BYTES + 1)
    ));
}

#[test]
fn test_safe_grep_query_implies_strict_pattern() {
    for q in [
        "abc",
        "--verbose",
        "^abc$",
        "some query",
        "日本語",
        "a-b_c",
        "   ",
    ] {
        assert!(
            crate::reflex_literal::is_safe_grep_query(q),
            "reflex-safe: {q:?}"
        );
        assert!(super::is_strict_grep_pattern(q), "strict: {q:?}");
    }
    let long = "a".repeat(crate::reflex_literal::MAX_GREP_PATTERN_BYTES + 1);
    assert!(!crate::reflex_literal::is_safe_grep_query(&long));
    assert!(!super::is_strict_grep_pattern(&long));
}

#[tokio::test]
async fn test_grep_search_large_output_reports_truncated() {
    // Backed by more than the default output cap (128 KiB; the test binary
    // never overrides ToolLimits) so the tail is kept and the result must
    // say truncated = true instead of silently dropping the head.
    let path = get_temp_path("grep_trunc");
    fs::create_dir_all(&path).unwrap();
    let data_file = path.join("data.txt");
    let mut big = String::with_capacity(1_300_000);
    for i in 0..30_000 {
        big.push_str(&format!("match_line_{:06}\n", i));
    }
    fs::write(&data_file, &big).unwrap();

    // Search a directory so grep emits `path:linenum:text` lines that the
    // tool parses deterministically.
    let res =
        execute_grep_search(&json!({ "query": "match_line_", "path": path.to_str().unwrap() }))
            .await
            .unwrap();
    assert_eq!(res["truncated"], true);
    let omitted = res["output_bytes_omitted"].as_u64().unwrap();
    assert!(omitted > 0, "omitted byte count must be reported");
    assert!(
        res["hint"]
            .as_str()
            .unwrap()
            .contains("--max-tool-result-bytes"),
        "truncation must tell the model how to narrow or raise the cap: {}",
        res["hint"]
    );
    let matches = res["matches"].as_array().unwrap();
    assert!(
        !matches.is_empty(),
        "tail must still yield complete match lines"
    );

    fs::remove_dir_all(path).ok();
}

#[tokio::test]
async fn test_execute_bash_security() {
    // Test an allowed command from the whitelist (no quotes: they are rejected).
    let res = execute_bash(&json!({ "command": "echo test execution" }))
        .await
        .unwrap();
    assert_eq!(res["exit_code"], 0);
    assert!(res["stdout"].as_str().unwrap().contains("test execution"));

    // Test a command blocked by the security whitelist
    let res = execute_bash(&json!({ "command": "rm -rf /tmp/some_non_existent_file" })).await;
    assert!(res.is_err());
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("BASH_NOT_WHITELISTED")
    );
}

#[test]
fn test_is_denied_command() {
    for denied in [
        "rg --pre rm foo",
        "rg --pre=rm foo",
        "sort --compress-program=bash",
        "sort --compress-prog=bash",
        "sort --co=bash",
        "cargo clippy --fix",
    ] {
        assert!(super::is_denied_command(denied), "should deny: {denied}");
    }

    // Legitimate flags that merely share a prefix must not be rejected.
    for allowed in [
        "grep --text src/tools.rs",
        "rg --pretty",
        "sort -n",
        "cargo clippy --fixable",
    ] {
        assert!(
            !super::is_denied_command(allowed),
            "should allow: {allowed}"
        );
    }
}

/// Run the jq env guard the same way `execute_bash` does, without spawning.
fn jq_env_guard(command: &str) -> anyhow::Result<()> {
    let stages: Vec<&str> = command.trim().split('|').map(str::trim).collect();
    super::check_jq_env_guard(&stages)
}

#[test]
fn cargo_fmt_forms_are_allowed() {
    // Bare `cargo fmt` rewrites files; allowed here by policy (exact-form
    // auto-confirm under --unsafe-reflex, prompt otherwise).
    for cmd in [
        "cargo fmt",
        "cargo fmt --check",
        "cargo fmt -- --check",
        "cargo fmt --all",
    ] {
        assert!(super::is_allowed_command(cmd), "must accept {cmd}");
    }
}

#[tokio::test]
async fn cargo_fmt_check_forms_pass_the_gate() {
    // Read-only forms are safe to run end-to-end. Bare `cargo fmt` is
    // intentionally not executed here (it would rewrite the repo).
    for cmd in ["cargo fmt --check", "cargo fmt -- --check"] {
        let res = execute_bash(&json!({ "command": cmd })).await;
        assert!(res.is_ok(), "{cmd} must pass the gate");
    }
}

#[test]
fn metadata_and_rev_parse_are_rejected() {
    // Removed from the allow-list for simplicity; lock the removal in place.
    for cmd in [
        "cargo metadata --no-deps",
        "cargo metadata --no-deps --format-version 1",
        "cargo metadata --format-version 1 --no-deps",
        "git rev-parse --show-toplevel",
        "git rev-parse --verify HEAD",
        "git rev-parse HEAD",
    ] {
        assert!(!super::is_allowed_command(cmd), "must not allow {cmd}");
    }
}

#[tokio::test]
async fn removed_commands_are_rejected_by_execute_bash() {
    for cmd in ["cargo metadata --no-deps", "git rev-parse --show-toplevel"] {
        let err = execute_bash(&json!({ "command": cmd })).await.unwrap_err();
        assert!(
            err.to_string().contains("BASH_NOT_WHITELISTED"),
            "{cmd} must be rejected by the gate: {err}"
        );
    }
}

/// Run the program-specific option guard the same way `execute_bash` does.
fn program_args_guard(command: &str) -> anyhow::Result<()> {
    let stages: Vec<&str> = command.trim().split('|').map(str::trim).collect();
    super::check_program_args(&stages)
}

#[test]
fn options_outside_the_program_allow_list_are_rejected() {
    // Options are default-deny: an option that reads a list file, spawns a
    // program, or writes a file must not slip through, including abbreviations
    // and bundled short flags.
    for denied in [
        "wc --files0-from=tmp/list",
        "wc --files0-from tmp/list",
        "wc --f=tmp/list",
        "wc --files0 tmp/list",
        "wc -x tmp/list",
        "wc --byte tmp/list",
        "echo x | wc --files0-from=-",
        "file -f tmp/list",
        "file --files-from tmp/list",
        "file --fi tmp/list",
        "file -m magic",
        "md5sum -c sums.txt",
        "md5sum -bc sums.txt",
        "md5sum --check sums.txt",
        "md5sum --c sums.txt",
        "sha256sum -c sums.txt",
        "sha256sum --check sums.txt",
        // sort: file list, output file, temp dir.
        "sort --files0-from=tmp/list",
        "echo x | sort --files0-from=tmp/list",
        "echo x | sort -o out.txt",
        "echo x | sort -T tmp",
        // jq: filter/raw/slurp file readers.
        "jq -f tmp/filter . src/x.json",
        "jq --from-file tmp/filter . src/x.json",
        "jq --rawfile x tmp/list .",
        "jq --slurpfile x tmp/list .",
        // diff: paginator and exclude-list reader.
        "diff -l a b",
        "diff --paginate a b",
        "diff -X tmp/list a b",
        // grep/rg pattern-file readers.
        "grep -f tmp/patterns .",
        "rg -f tmp/patterns .",
        "rg --files",
        "ls --color=always",
    ] {
        assert!(program_args_guard(denied).is_err(), "must reject: {denied}");
    }

    // Allowed flags, plain paths, and `--` (end of options) still pass.
    for allowed in [
        "wc -l src/tools.rs",
        "wc -lc src/tools.rs",
        "wc -m src/tools.rs",
        "wc -L src/tools.rs",
        "wc -",
        "wc --",
        "wc -- src/tools.rs",
        "wc --bytes src/tools.rs",
        "wc --total=always src/tools.rs",
        "echo x | wc -l",
        "file src/tools.rs",
        "file -b src/tools.rs",
        "file -L src/tools.rs",
        "file --mime src/tools.rs",
        "file --mime-type src/tools.rs",
        "md5sum src/tools.rs",
        "md5sum -b src/tools.rs",
        "md5sum --binary src/tools.rs",
        "md5sum --tag src/tools.rs",
        "sha256sum src/tools.rs",
        "sha256sum --status src/tools.rs",
        "ls -la",
        "ls -lhR src",
        "cat -n src/tools.rs",
        "cat -A src/tools.rs",
        "echo -n hi",
        "head -n 5 src/tools.rs",
        "head -5 src/tools.rs",
        "tail -n 3 src/tools.rs",
        "grep -rn E src",
        "grep -c E src/tools.rs",
        "rg -n E src",
        "diff -u a b",
        "diff -U3 a b",
        "sort -n",
        "sort -k2,2",
        "sort -t,",
        "sort -u -r",
        "uniq -c",
        "cut -d, -f1-3",
        "tr -d x",
        "nl -ba src/tools.rs",
        "nl -w3 -s: src/tools.rs",
        "stat -c %s src/tools.rs",
        "which -a rustc",
        "jq -r . src/x.json",
        "jq -c -S . src/x.json",
        "touch -a src/tools.rs",
    ] {
        assert!(program_args_guard(allowed).is_ok(), "must allow: {allowed}");
    }
}

#[tokio::test]
async fn file_list_options_are_rejected_by_execute_bash() {
    for cmd in [
        "wc --files0-from=tmp/list",
        "file -f tmp/list",
        "md5sum -c tmp/list",
        "sha256sum --check tmp/list",
        "echo x | sort --files0-from=tmp/list",
        "jq --rawfile x tmp/list .",
        "diff -l a b",
        "rg --files",
    ] {
        let err = execute_bash(&json!({ "command": cmd })).await.unwrap_err();
        assert!(
            err.to_string().contains("BASH_NOT_WHITELISTED"),
            "{cmd} must be rejected by the gate: {err}"
        );
    }
}

#[tokio::test]
async fn clippy_fix_is_rejected_by_execute_bash() {
    let err = execute_bash(&json!({ "command": "cargo clippy --fix" }))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("BASH_NOT_WHITELISTED"),
        "clippy --fix must be rejected by the gate: {err}"
    );
}

#[test]
fn clippy_fix_is_denied_by_arg_list() {
    // clippy: `--fix` is blocked by the shared arg deny-list.
    for cmd in [
        "cargo clippy --fix",
        "cargo clippy --fix --allow-dirty",
        "cargo clippy --fix=all",
        "cargo clippy -- --fix",
    ] {
        assert!(super::is_denied_command(cmd), "must deny {cmd}");
    }
    for cmd in [
        "cargo clippy",
        "cargo clippy -- -D warnings",
        "cargo clippy --all-targets",
    ] {
        assert!(!super::is_denied_command(cmd), "must allow {cmd}");
    }
}

#[test]
fn jq_env_access_is_rejected() {
    // Common env-reading forms are blocked; secrets are scrubbed regardless.
    assert!(jq_env_guard("jq . file.json").is_ok());
    for cmd in ["jq -n .", "jq --null-input .", "jq env", "echo x | jq env"] {
        assert!(jq_env_guard(cmd).is_err(), "must reject {cmd}");
    }
}

#[tokio::test]
async fn test_execute_bash_rejects_shell_syntax() {
    for command in [
        "ls; rm -rf x",
        "ls && echo hi",
        "ls || echo hi",
        "ls | sh",
        "ls $(rm -rf x)",
        "ls `id`",
        "ls > out.txt",
        "ls 2>&1",
        "ls &",
        "echo 'quoted'",
        "PATH=. ls",
        "find . -delete",
        "rg --pre rm foo",
        "rg --pre-glob=*.rs rm foo",
        "echo x | sort --co=bash",
        "echo x | sort --compress-program=bash",
        "echo x | sort --compress-prog=bash",
        "cargo clippy --fix",
        "lsof -i",
    ] {
        let res = execute_bash(&json!({ "command": command })).await;
        assert!(
            res.is_err(),
            "must reject shell syntax / non-whitelisted: {command:?}"
        );
    }

    // Interactive programs are rejected explicitly.
    let err = execute_bash(&json!({ "command": "vim foo" }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("BASH_INTERACTIVE"), "{err}");

    // Safe pipelines still run.
    let res = execute_bash(&json!({ "command": "echo hi | wc -l" }))
        .await
        .unwrap();
    assert_eq!(res["exit_code"], 0);
    assert_eq!(res["stdout"].as_str().unwrap().trim(), "1");

    // Globbing is disabled: `*` is passed literally, so a crafted filename
    // cannot be expanded into an option.
    let res = execute_bash(&json!({ "command": "echo *" })).await.unwrap();
    assert_eq!(res["stdout"].as_str().unwrap().trim(), "*");
}

#[tokio::test]
async fn test_fetch_web_validation() {
    // Test invalid URL scheme
    let res = execute_fetch_web(&json!({ "url": "ftp://example.com" })).await;
    assert!(res.is_err());

    // Test private network access rejection
    let res = execute_fetch_web(&json!({ "url": "http://127.0.0.1/admin" })).await;
    assert!(res.is_err());
    assert!(res.unwrap_err().to_string().contains("forbidden"));

    // Stage 1 SSRF: bracketed IPv6 (previously bypassed the naive host parse)
    let res = execute_fetch_web(&json!({ "url": "http://[::1]:8080/admin" })).await;
    let err = res.unwrap_err().to_string();
    assert!(err.contains("forbidden"), "got: {}", err);

    // Stage 1 SSRF: userinfo trick (previously bypassed the naive host parse)
    let res = execute_fetch_web(&json!({ "url": "http://evil@127.0.0.1/admin" })).await;
    assert!(res.is_err());

    // Stage 1 SSRF: decimal / hex / short IP notations (previously unparseable)
    let res = execute_fetch_web(&json!({ "url": "http://2130706433/admin" })).await;
    assert!(res.is_err());
    let res = execute_fetch_web(&json!({ "url": "http://0x7f.0.0.1/admin" })).await;
    assert!(res.is_err());
    let res = execute_fetch_web(&json!({ "url": "http://127.1/admin" })).await;
    assert!(res.is_err());

    // Stage 1 SSRF: IPv4-mapped IPv6 (::ffff:127.0.0.1 == 127.0.0.1) must
    // be rejected as IPv4, not slip through the IPv6 checks.
    let res = execute_fetch_web(&json!({ "url": "http://[::ffff:127.0.0.1]/admin" })).await;
    let err = res.unwrap_err().to_string();
    assert!(err.contains("forbidden"), "got: {}", err);
    let res = execute_fetch_web(&json!({ "url": "http://[::ffff:0a00:0001]/admin" })).await;
    let err = res.unwrap_err().to_string();
    assert!(err.contains("forbidden"), "got: {}", err);
}

#[tokio::test]
async fn test_execute_bash_env_scrubbed() {
    // A secret set in the agent's own environment must NOT reach the child.
    unsafe {
        std::env::set_var("AGT_TEST_SECRET_KEY", "hunter2");
    }

    // `$` is rejected by the execute_bash gate, so verify scrubbing at the
    // capture layer directly (bypassing the gate).
    let output =
        crate::tools_process::run_captured("bash", &["-c", "echo $AGT_TEST_SECRET_KEY"], "TEST")
            .await
            .unwrap();
    assert!(
        !output.stdout.contains("hunter2"),
        "secret leaked into bash env: {}",
        output.stdout
    );

    // Control: PATH is still passed through, so ordinary commands work.
    let res = execute_bash(&json!({ "command": "echo ok" }))
        .await
        .unwrap();
    assert_eq!(res["exit_code"], 0);
    assert!(res["stdout"].as_str().unwrap().contains("ok"));
    assert_eq!(res["signal"], serde_json::Value::Null);
}

#[tokio::test]
async fn test_execute_bash_output_capped() {
    // Generate a large output file in the workspace (tmp/), then cat it:
    // the tool result must be bounded and keep the tail.
    let path = get_temp_path("big_output");
    let big = "x".repeat(200_000);
    fs::write(&path, &big).unwrap();

    let res = execute_bash(&json!({ "command": format!("cat {}", path.display()) }))
        .await
        .unwrap();
    let stdout = res["stdout"].as_str().unwrap();
    assert!(
        stdout.contains("[... Output truncated ...]"),
        "expected truncation marker, got {} bytes",
        stdout.len()
    );
    assert!(stdout.ends_with("xxx"), "tail must be kept");
    assert!(
        stdout.len() <= 4096,
        "visible output must stay within the bash display cap ({} bytes)",
        stdout.len()
    );
    assert_eq!(res["truncated"], true);
    assert!(
        res["hint"]
            .as_str()
            .unwrap()
            .contains("--max-bash-output-bytes"),
        "truncation must mention the bash display cap"
    );

    fs::remove_file(path).ok();
}

#[tokio::test]
async fn test_execute_bash_output_capped_multibyte_tail() {
    // Regression: truncating tagged output used to slice stdout at a raw
    // byte offset, which panicked when that offset split a multi-byte UTF-8
    // char (box-drawing '─', 3 bytes). The tail must keep whole chars only.
    // 100_000 ASCII bytes followed by 100_000 '─' (300_000 bytes); the cap
    // boundary lands inside the '─' run, i.e. mid-char.
    let path = get_temp_path("big_output_multibyte");
    let mut content = String::new();
    content.push_str(&"x".repeat(100_000));
    content.push_str(&"─".repeat(100_000));
    fs::write(&path, &content).unwrap();

    let res = execute_bash(&json!({ "command": format!("cat {}", path.display()) }))
        .await
        .unwrap();
    let stdout = res["stdout"].as_str().unwrap();
    assert!(
        stdout.contains("[... Output truncated ...]"),
        "expected truncation marker, got {} bytes",
        stdout.len()
    );
    assert!(
        stdout.len() <= 4096,
        "visible output must stay within the bash display cap ({} bytes)",
        stdout.len()
    );
    assert!(stdout.ends_with('─'), "tail must end at a char boundary");
    assert!(
        !stdout.contains('\u{FFFD}'),
        "truncation must not split a UTF-8 char"
    );

    fs::remove_file(path).ok();
}

#[test]
fn test_cap_bash_stream_keeps_tail_within_budget() {
    let marker = "[... Output truncated ...]";
    let (text, omitted, marked) = super::cap_bash_stream("x".repeat(5000), 100, marker, false);
    assert!(marked);
    assert!(text.starts_with(marker));
    assert!(text.ends_with("xxxx"));
    assert!(text.len() <= 100, "got {} bytes", text.len());
    assert_eq!(omitted, 5000 - (text.len() - marker.len() - 1));

    // A capture-side truncation still gets a marker when the display fits.
    let (text, omitted, marked) = super::cap_bash_stream("abc".to_string(), 100, "M", true);
    assert!(marked);
    assert_eq!(text, "M\nabc");
    assert_eq!(omitted, 0);

    // 0 = unlimited.
    let (text, omitted, marked) = super::cap_bash_stream("abc".to_string(), 0, "M", false);
    assert!(!marked);
    assert_eq!(text, "abc");
    assert_eq!(omitted, 0);
}

#[cfg(unix)]
#[test]
fn test_validate_path_symlink_escape() {
    use std::os::unix::fs::symlink;

    // Scratch dir under ./tmp; the workspace root is the package root (see
    // get_temp_path), so the outside-pointing symlink must be rejected while
    // inside-pointing ones stay allowed.
    let ws = get_temp_path("ws");
    fs::create_dir_all(&ws).unwrap();

    // A symlink inside the workspace pointing outside must be rejected.
    let link = ws.join("evil_link");
    symlink("/etc/passwd", &link).unwrap();
    let link_str = link.to_str().unwrap();
    assert!(validate_path(link_str).is_err());

    // A symlink pointing inside the workspace is allowed.
    let target = ws.join("real.txt");
    fs::write(&target, "data").unwrap();
    let inner_link = ws.join("inner_link");
    symlink(&target, &inner_link).unwrap();
    assert!(validate_path(inner_link.to_str().unwrap()).is_ok());

    // Regular paths: existing file and a not-yet-existing subpath both pass.
    assert!(validate_path(target.to_str().unwrap()).is_ok());
    assert!(validate_path(ws.join("new_dir/file.txt").to_str().unwrap()).is_ok());

    // The same escape through the dispatch path (execute_tool).
    let context = tool_context(|_| true);
    let blocked = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(execute_tool(
            "read_file",
            &json!({ "path": link_str }),
            &context,
            None,
        ));
    assert!(blocked.is_err());
    assert!(
        blocked
            .unwrap_err()
            .to_string()
            .contains("SECURITY_VIOLATION")
    );

    fs::remove_file(&link).ok();
    fs::remove_file(&target).ok();
    fs::remove_file(&inner_link).ok();
    fs::remove_dir_all(&ws).ok();
}

#[test]
fn test_strip_html_tags() {
    let html =
        "<html><body><h1>Title</h1><p>Paragraph with <a href='#'>link</a>.</p></body></html>";
    let plain = strip_html_tags(html).replace("\n", ""); // remove newlines for testing
    // Verify links are converted to markdown
    assert!(plain.contains("[link](#)"));

    let complex = "<script>alert(1)</script>  <style>body{}</style>Text";
    assert_eq!(strip_html_tags(complex).trim(), "Text");
}

// -------------------------------------------------------------------------
// Stage 3.5 / 4.5: skip_blank integration tests
// -------------------------------------------------------------------------

#[test]
fn test_tab_skip_blank_replace_old_has_extra_blank() {
    // bug01.md scenario: old_string has an extra blank line that file doesn't have
    let path = get_temp_path("tab_skip_blank_extra");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "fn hello() {\n    foo();\n}\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn hello() {\n    foo();\n\n}",  // extra blank line
        "new_string": "fn hello() {\n    bar();\n}"
    }));
    assert!(
        res.is_ok(),
        "Stage 3.5 should match despite extra blank: {:?}",
        res.err()
    );
    let res = res.unwrap();
    assert_eq!(res["match_type"], "tab_skip_blank_match");
    assert!(
        res["match_message"]
            .as_str()
            .unwrap()
            .contains("blank-line tolerant"),
        "match_message should indicate blank-line tolerance: {}",
        res["match_message"]
    );
    let content = fs::read_to_string(path_str).unwrap();
    assert!(
        content.contains("bar();"),
        "Replacement should have occurred"
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_tab_skip_blank_replace_file_has_extra_blank() {
    // Reverse: file has blank line, old_string doesn't
    let path = get_temp_path("tab_skip_blank_file_extra");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "fn hello() {\n    foo();\n\n}\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn hello() {\n    foo();\n}",  // no blank line
        "new_string": "fn hello() {\n    bar();\n}"
    }));
    assert!(
        res.is_ok(),
        "Stage 3.5 should match despite file having extra blank: {:?}",
        res.err()
    );
    let res = res.unwrap();
    assert_eq!(res["match_type"], "tab_skip_blank_match");
    assert!(
        res["match_message"]
            .as_str()
            .unwrap()
            .contains("blank-line tolerant"),
        "match_message should indicate blank-line tolerance: {}",
        res["match_message"]
    );
    let content = fs::read_to_string(path_str).unwrap();
    assert!(
        content.contains("bar();"),
        "Replacement should have occurred"
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_tab_skip_blank_with_mixed_whitespace_indent() {
    // Tab-indented file, spaces in old_string, plus extra blank line
    let path = get_temp_path("tab_skip_blank_mixed");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "fn hello() {\n\tfoo();\n}\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn hello() {\n    foo();\n\n}",  // space indent + extra blank
        "new_string": "fn hello() {\n\tbar();\n}"
    }));
    assert!(
        res.is_ok(),
        "Stage 3.5 should match with tab/space + blank: {:?}",
        res.err()
    );
    let res = res.unwrap();
    assert_eq!(res["match_type"], "tab_skip_blank_match");
    assert!(
        res["match_message"]
            .as_str()
            .unwrap()
            .contains("blank-line tolerant"),
        "match_message should indicate blank-line tolerance: {}",
        res["match_message"]
    );
    let content = fs::read_to_string(path_str).unwrap();
    assert!(
        content.contains("bar();"),
        "Replacement should have occurred"
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_get_tool_definitions_filters_disabled() {
    let defs = get_tool_definitions(None, None, MiniPythonAutoConfirm::Ask, |n| {
        n != "execute_bash" && n != "fetch_web"
    });
    let names: Vec<&str> = defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"write_file"));
    assert!(!names.contains(&"execute_bash"));
    assert!(!names.contains(&"fetch_web"));
}

#[test]
fn test_get_tool_definitions_only_data_tools_with_db_type() {
    let defs = get_tool_definitions(Some("greptimedb"), None, MiniPythonAutoConfirm::Ask, |n| {
        n == "data_search" || n == "data_schema"
    });
    let names: Vec<&str> = defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["data_search", "data_schema"]);
}

/// KB tools are registered only when a KB directory is resolved (at startup
/// the app defaults it to the app-data dir when --kb-dir / KB_DIR is unset).
#[cfg(feature = "kb")]
#[test]
fn test_get_tool_definitions_kb_tools_with_kb_dir() {
    let defs = get_tool_definitions(
        None,
        Some("my-doc-library"),
        MiniPythonAutoConfirm::Ask,
        |_| true,
    );
    let names: Vec<&str> = defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    for n in [
        "kb_search",
        "kb_schema",
        "kb_read",
        "kb_insert",
        "kb_update",
    ] {
        assert!(names.contains(&n), "{} must be registered with a KB dir", n);
    }
    let defs = get_tool_definitions(None, None, MiniPythonAutoConfirm::Ask, |_| true);
    let names: Vec<&str> = defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with("kb_")),
        "KB tools must not be registered without a KB dir"
    );
}

#[tokio::test]
async fn test_execute_tool_rejects_disabled() {
    let context = tool_context(|_| false);
    let res = execute_tool("execute_bash", &json!({ "command": "ls" }), &context, None).await;
    let err = res.unwrap_err().to_string();
    assert!(
        err.contains("[TOOL_DISABLED]"),
        "expected [TOOL_DISABLED] error, got: {}",
        err
    );
}

#[tokio::test]
async fn test_confirm_execute_tool_rejects_disabled_without_prompt() {
    // Disabled tool: must be rejected as a system error
    // before any stdin interaction or auto-confirm logic runs.
    let decision = confirm_execute_tool(
        "execute_bash",
        &json!({ "command": "ls" }),
        true, // unsafe_reflex would normally auto-confirm -- must NOT apply
        false,
        KbAutoConfirm::Ask,         // KB gate off (non-KB tool)
        MiniPythonAutoConfirm::Ask, // mini gate off (non-mini tool)
        crate::startup::GitAutoConfirm::Ro,
        |_| false,
    )
    .await;
    assert!(!decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::SystemError);
    let reason = decision.reason.unwrap();
    assert!(
        reason.contains("[TOOL_DISABLED]"),
        "expected [TOOL_DISABLED] reason, got: {}",
        reason
    );
}

#[tokio::test]
async fn test_confirm_execute_tool_git_ro_auto_approves_reads() {
    let decision = confirm_execute_tool(
        "repo_status",
        &json!({}),
        false,
        false,
        KbAutoConfirm::Ask,
        MiniPythonAutoConfirm::Ask,
        GitAutoConfirm::Ro,
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
}

#[tokio::test]
async fn test_confirm_execute_tool_calc_follows_reflex_gate() {
    // Under --unsafe-reflex calc auto-confirms (side-effect-free policy).
    let decision = confirm_execute_tool(
        "calc",
        &json!({ "expressions": ["1 + 1"] }),
        true,
        false,
        KbAutoConfirm::Ask, // KB gate off
        MiniPythonAutoConfirm::Ask,
        crate::startup::GitAutoConfirm::Ro,
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
}

#[tokio::test]
async fn test_confirm_execute_tool_list_directory_tolerates_trailing_slash() {
    // `list_directory` accepts the idiomatic trailing-slash spelling
    // (`artifacts/`).
    let decision = confirm_execute_tool(
        "list_directory",
        &json!({ "path": "artifacts/" }),
        true, // unsafe_reflex
        false,
        KbAutoConfirm::Ask, // KB gate off (list_directory is not a KB tool)
        MiniPythonAutoConfirm::Ask, // mini gate off
        crate::startup::GitAutoConfirm::Ro,
        |_| true,
    )
    .await;
    assert!(
        decision.proceed,
        "list_directory 'artifacts/' must auto-confirm"
    );
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
}

/// KB approval gate: controlled only by --kb-auto-confirm (ro / rw), never
/// by the global --unsafe-reflex.
#[cfg(feature = "kb")]
#[tokio::test]
async fn kb_approval_gate_is_independent_of_global_reflex() {
    // ro: read tools auto-approve.
    let read_ro = confirm_execute_tool(
        "kb_search",
        &json!({ "query": "SELECT 1" }),
        false,
        false,
        KbAutoConfirm::Ro,
        MiniPythonAutoConfirm::Ask,
        crate::startup::GitAutoConfirm::Ro,
        |_| true,
    )
    .await;
    assert!(read_ro.proceed, "ro must approve KB reads");
    assert_eq!(read_ro.kind, ToolRunDecisionKind::AutoConfirm);

    // rw: writes auto-approve too.
    let write_rw = confirm_execute_tool(
        "kb_update",
        &json!({ "target_type": "documents", "target_id": "x" }),
        false,
        false,
        KbAutoConfirm::Rw,
        MiniPythonAutoConfirm::Ask,
        crate::startup::GitAutoConfirm::Ro,
        |_| true,
    )
    .await;
    assert!(write_rw.proceed, "rw must approve KB writes");
    assert_eq!(write_rw.kind, ToolRunDecisionKind::AutoConfirm);
}

#[test]
fn test_full_skip_blank_replace() {
    // Scenario where blank line tolerance rescues a match that
    // full_fuzzy (Stage 4) would fail on due to extra blank line.
    let path = get_temp_path("full_skip_blank_replace");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "fn hello() {\n    foo();\n}\n").unwrap();
    // old has extra blank line (file doesn't) - Stage 4 (full_fuzzy) fails
    // because `\n\n` are literal in its pattern; Stage 3.5 or 4.5 should catch it.
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn hello() {\n    foo();\n\n}",
        "new_string": "fn hello() {\n    bar();\n}"
    }));
    assert!(res.is_ok(), "Skip-blank should match: {:?}", res.err());
    let res = res.as_ref().unwrap();
    assert!(
        matches!(
            res["match_type"].as_str().unwrap(),
            "tab_skip_blank_match" | "full_skip_blank_match"
        ),
        "expected a blank-line tolerant stage: {}",
        res["match_type"]
    );
    assert!(
        res["match_message"]
            .as_str()
            .unwrap()
            .contains("blank-line tolerant"),
        "match_message should indicate blank-line tolerance: {}",
        res["match_message"]
    );
    let content = fs::read_to_string(path_str).unwrap();
    assert!(
        content.contains("bar();"),
        "Replacement should have occurred"
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_skip_blank_ambiguous_match() {
    // Multiple matches with blank-line tolerance should still error
    let path = get_temp_path("skip_blank_ambiguous");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "fn foo() {}\n\nfn foo() {}\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn foo() {}\n",
        "new_string": "fixed();"
    }));
    assert!(res.is_err(), "Expected error for ambiguous match");
    assert!(
        res.unwrap_err().to_string().contains("AMBIGUOUS_MATCH"),
        "Should report AMBIGUOUS_MATCH"
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_skip_blank_no_match_on_different_content() {
    // Safety: differing non-blank content must NOT match
    let path = get_temp_path("skip_blank_no_match");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "fn hello() {\n    foo();\n}\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "fn goodbye() {\n    foo();\n}",
        "new_string": "fn replaced() {}"
    }));
    assert!(res.is_err(), "Expected NO_MATCH for different content");
    assert!(
        res.unwrap_err().to_string().contains("NO_MATCH"),
        "Should report NO_MATCH"
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_skip_blank_stage_order() {
    // Verify that skip_blank stages fire before/after parents correctly.
    // Stage 3.5 should be attempted BEFORE Stage 4 (full_fuzzy).
    // If Stage 3.5 is skipped (empty pattern), it should fall through.
    //
    // Case: no blank lines -> tab_skip_blank pattern is non-empty
    //       (just joins lines with the connector which tolerates blanks),
    //       but Stage 3 (tab) should match first for simpler content.
    let path = get_temp_path("skip_blank_order");
    let path_str = path.to_str().unwrap();
    // Simple content that Stage 3 (tab) should match perfectly
    fs::write(&path, "let x = 1;\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "let x = 1;",
        "new_string": "let y = 2;"
    }));
    assert!(res.is_ok());
    // Should be exact match, not skip_blank
    let res = res.unwrap();
    assert_eq!(
        res["match_type"], "exact_match",
        "Simple content should be exact match: {}",
        res["match_type"]
    );
    fs::remove_file(path).ok();
}

#[test]
fn test_skip_blank_empty_old_string() {
    // old_string with only blank lines -> pattern is empty -> not compiled
    // Should fall through to NO_MATCH
    let path = get_temp_path("skip_blank_empty");
    let path_str = path.to_str().unwrap();
    fs::write(&path, "some content\n").unwrap();
    let res = execute_str_replace(&json!({
        "path": path_str,
        "old_string": "\n  \n\t\n",
        "new_string": "replacement"
    }));
    assert!(res.is_err(), "Expected NO_MATCH for blank-only old_string");
    assert!(
        res.unwrap_err().to_string().contains("NO_MATCH"),
        "Should report NO_MATCH"
    );
    fs::remove_file(path).ok();
}

// ------------------------------------------------------------------
// read_file --max-tool-result-bytes cap
// ------------------------------------------------------------------

#[tokio::test]
async fn test_read_file_caps_output_at_max_result_bytes() {
    let dir = get_temp_path("read_cap");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("big.txt");
    let body = (0..20)
        .map(|i| format!("line_{:02}_abcdefghij\n", i))
        .collect::<String>();
    fs::write(&file, &body).unwrap();
    let rel = file.to_string_lossy().to_string();

    let context = ToolExecutionContext::new(None, None, None, |_| true).with_max_result_bytes(40);
    let res = execute_tool(
        "read_file",
        &serde_json::json!({ "path": rel }),
        &context,
        None,
    )
    .await
    .unwrap();
    let content = res["content"].as_str().unwrap();
    assert!(content.len() <= 40, "content len {} > cap", content.len());
    assert_eq!(res["truncated"], true);
    assert!(res["end"].as_u64().unwrap() < res["total"].as_u64().unwrap());
    assert!(
        res["hint"].is_string(),
        "capped reads must explain how to continue"
    );

    // 0 = unlimited: unchanged legacy behaviour.
    let context = ToolExecutionContext::new(None, None, None, |_| true).with_max_result_bytes(0);
    let res = execute_tool(
        "read_file",
        &serde_json::json!({ "path": rel }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["truncated"], false);
    assert_eq!(res["content"], body.trim_end_matches('\n'));
}

#[test]
fn test_slice_lines_capped_keeps_whole_lines_and_utf8_boundaries() {
    let lines = ["ああああ", "bbbb"];

    // 5 bytes cuts inside the multi-byte first line -> a 3-byte prefix.
    let (content, end, capped, partial) = super::slice_lines_capped(&lines, 1, 2, 5);
    assert!(capped && partial);
    assert_eq!(end, 1);
    assert_eq!(content, "あ");

    // 13 bytes fit the first line but not the second -> whole first line only.
    let (content, end, capped, partial) = super::slice_lines_capped(&lines, 1, 2, 13);
    assert!(capped && !partial);
    assert_eq!(end, 1);
    assert_eq!(content, "ああああ");
}
