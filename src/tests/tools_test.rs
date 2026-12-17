use super::*;
use std::fs;

use regex::Regex;
use serde_json::json;

use crate::grant::Mask;
use crate::tools_bash::{cap_bash_stream, execute_bash};
use crate::tools_fetch::{execute_fetch_web, strip_html_tags};
use crate::tools_file::{
    build_fuzzy_mismatch_report, execute_list_directory, execute_read_file, execute_str_replace,
    execute_write_file, slice_lines_capped,
};

async fn execute_search_text(args: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    crate::tools_search::execute_search_text(args).await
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

    let path = get_temp_path("read_pdf").with_extension("pdf");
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

    fs::remove_file(&path).ok();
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
fn write_file_creates_missing_parent_dirs() {
    let base = get_temp_path("write_nested");
    fs::create_dir_all(&base).unwrap();
    let path = base.join("new").join("deep").join("file.txt");
    let path_str = path.to_str().unwrap();
    assert!(!path.parent().unwrap().exists());

    let val = execute_write_file(&json!({ "path": path_str, "content": "hi" })).unwrap();
    assert_eq!(val["bytes_written"], 2);
    assert!(path.parent().unwrap().exists());
    assert_eq!(fs::read_to_string(path_str).unwrap(), "hi");

    fs::remove_dir_all(base).ok();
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
async fn test_search_text() {
    // Search for a function definition within the project source
    let res =
        execute_search_text(&json!({ "pattern": "pub fn get_tool_definitions", "path": "src" }))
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
async fn test_search_text_accepts_leading_dash_pattern() {
    let dir = get_temp_path("grep_dash");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("flags.txt");
    fs::write(&file, "--verbose\nother\n").unwrap();

    let res = execute_search_text(&json!({
        "pattern": "--verbose",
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
async fn test_search_text_files_with_matches() {
    let dir = get_temp_path("grep_files");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("b.txt"), "needle\n").unwrap();
    fs::write(dir.join("a.txt"), "needle\n").unwrap();
    fs::write(dir.join("c.txt"), "other\n").unwrap();

    let res = execute_search_text(&json!({
        "pattern": "needle",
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
    let res = execute_search_text(&json!({
        "pattern": "absent_token",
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
async fn test_search_text_errors_are_generic() {
    let err = execute_search_text(&json!({ "pattern": "(?=foo)", "path": "." }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_PATTERN]"), "{err}");
    assert!(!err.contains("(?=foo)"), "must not echo the query: {err}");

    let err = execute_search_text(&json!({ "pattern": "", "path": "." }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_PATTERN]"), "{err}");

    let missing = format!("./tmp/agt_missing_grep_{}", std::process::id());
    let err = execute_search_text(&json!({ "pattern": "foo", "path": missing }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[SEARCH_FAILED]"), "{err}");
    assert!(!err.contains(&missing), "must not leak the path: {err}");
}

#[tokio::test]
async fn test_search_text_paginates_large_results() {
    let path = get_temp_path("grep_page");
    fs::create_dir_all(&path).unwrap();
    let data_file = path.join("data.txt");
    let mut big = String::with_capacity(20_000);
    for i in 0..1000 {
        big.push_str(&format!("match_line_{:06}\n", i));
    }
    fs::write(&data_file, &big).unwrap();

    let page = execute_search_text(&json!({
        "pattern": "match_line_",
        "path": path.to_str().unwrap(),
        "limit": 10
    }))
    .await
    .unwrap();
    assert_eq!(page["truncated"], true);
    assert_eq!(page["total_matches"], 10);
    assert_eq!(page["next_offset"], 10);
    assert_eq!(page["matches"].as_array().unwrap().len(), 10);
    assert!(
        page["truncated_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "match_limit")
    );

    // The continuation cursor resumes after the previous page.
    let next = execute_search_text(&json!({
        "pattern": "match_line_",
        "path": path.to_str().unwrap(),
        "limit": 10,
        "offset": 10
    }))
    .await
    .unwrap();
    assert_eq!(next["matches"].as_array().unwrap().len(), 10);
    assert_eq!(next["matches"][0]["line"], 11);

    fs::remove_dir_all(path).ok();
}

#[tokio::test]
async fn execute_bash_rejects_all_former_builtins() {
    // The built-in allowlist is empty: `file`/`stat`/`diff` moved to
    // `stat_file`/`diff_files`, so every command is rejected.
    for cmd in ["file Cargo.toml", "stat Cargo.toml", "diff a b"] {
        let err = execute_bash(&json!({ "command": cmd })).await.unwrap_err();
        assert!(
            err.to_string().contains("BASH_NOT_WHITELISTED"),
            "{cmd} must be rejected: {err}"
        );
    }

    let err = execute_bash(&json!({ "command": "rm -rf /tmp/some_non_existent_file" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("BASH_NOT_WHITELISTED"));
}

#[test]
fn cargo_is_not_whitelisted_for_bash() {
    // Cargo and the Rust toolchain moved to execute_dev_command (fixed argv),
    // so bash must no longer run them.
    for cmd in [
        "cargo build",
        "cargo fmt",
        "cargo test",
        "cargo clippy",
        "cargo --version",
        "rustdoc src/lib.rs",
        "rustc --version",
    ] {
        assert!(
            !crate::literal_check::is_allowed_command(cmd, super::ALLOW_COMMAND_LIST),
            "must not allow {cmd}"
        );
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
        assert!(
            !crate::literal_check::is_allowed_command(cmd, super::ALLOW_COMMAND_LIST),
            "must not allow {cmd}"
        );
    }
}

#[tokio::test]
async fn removed_commands_are_rejected_by_execute_bash() {
    for cmd in [
        "cargo metadata --no-deps",
        "git rev-parse --show-toplevel",
        "grep -rn token src",
        "rg token src",
        "rg --files",
        "echo x | grep x",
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
fn replaced_commands_do_not_reappear() {
    // The tools that replaced these programs own them now.
    for cmd in [
        "cargo metadata --no-deps",
        "git rev-parse --show-toplevel",
        "grep -rn token src",
        "rg token src",
    ] {
        assert!(
            !crate::literal_check::is_allowed_command(cmd, super::ALLOW_COMMAND_LIST),
            "must not allow {cmd}"
        );
    }
}

#[test]
fn jq_is_not_whitelisted() {
    // jq is replaced by the `json_query` tool; bash no longer runs it.
    for cmd in ["jq . src/x.json", "jq -r . src/x.json"] {
        assert!(
            !crate::literal_check::is_allowed_command(cmd, super::ALLOW_COMMAND_LIST),
            "must not allow: {cmd}"
        );
    }
}

#[test]
fn which_and_touch_are_not_whitelisted() {
    // `which` adds nothing to a fixed allowlist, and `touch` is covered by
    // write_file (including empty files and missing parent directories).
    for cmd in ["which cargo", "touch src/new.rs", "touch -a src/tools.rs"] {
        assert!(
            !crate::literal_check::is_allowed_command(cmd, super::ALLOW_COMMAND_LIST),
            "must not allow: {cmd}"
        );
    }
}

#[test]
fn replaced_commands_are_not_whitelisted() {
    // ls/cat/echo/head/tail/wc/nl/md5sum/sha256sum are replaced by
    // list_directory, read_file, text_inspect, and mini_python; bash no
    // longer runs them.
    for cmd in [
        "ls -la",
        "cat src/tools.rs",
        "echo hi",
        "head -n 5 src/tools.rs",
        "tail -n 5 src/tools.rs",
        "wc -l src/tools.rs",
        "nl src/tools.rs",
        "md5sum src/tools.rs",
        "sha256sum src/tools.rs",
    ] {
        assert!(
            !crate::literal_check::is_allowed_command(cmd, super::ALLOW_COMMAND_LIST),
            "must not allow: {cmd}"
        );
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
        "echo x | grep x",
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

    // Pipelines are rejected entirely: any later stage fails the gate.
    for cmd in [
        "file src/tools.rs | sort",
        "cargo build | uniq",
        "stat src/tools.rs | cut -d: -f1",
        "file src/tools.rs | tr a b",
    ] {
        let err = execute_bash(&json!({ "command": cmd })).await.unwrap_err();
        assert!(
            err.to_string().contains("BASH_NOT_WHITELISTED"),
            "{cmd} must be rejected: {err}"
        );
    }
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

    // Local/reserved ranges beyond loopback/private: IPv6 link-local and
    // multicast, and IPv4 shared address space.
    let res = execute_fetch_web(&json!({ "url": "http://[fe80::1]/admin" })).await;
    let err = res.unwrap_err().to_string();
    assert!(err.contains("forbidden"), "got: {}", err);
    let res = execute_fetch_web(&json!({ "url": "http://[ff02::1]/admin" })).await;
    assert!(res.is_err());
    let res = execute_fetch_web(&json!({ "url": "http://100.64.0.1/admin" })).await;
    let err = res.unwrap_err().to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "got: {}", err);

    // Domain resolution is validated by the custom DNS resolver.
    let res = execute_fetch_web(&json!({ "url": "http://localhost/admin" })).await;
    let err = res.unwrap_err().to_string();
    assert!(err.contains("private/local"), "got: {}", err);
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
}

#[test]
fn test_cap_bash_stream_keeps_multibyte_tail() {
    // Regression: slicing the tail at a raw byte offset used to split a
    // multi-byte UTF-8 char. The tail must keep whole chars only.
    let mut content = "x".repeat(100_000);
    content.push_str(&"─".repeat(100_000));
    let (text, omitted, marked) =
        cap_bash_stream(content, 4096, "[... Output truncated ...]", false);
    assert!(marked);
    assert!(omitted > 0);
    assert!(text.len() <= 4096, "got {} bytes", text.len());
    assert!(
        text.trim_end().ends_with('─'),
        "tail must end at a char boundary"
    );
    assert!(
        !text.contains('\u{FFFD}'),
        "truncation must not split a UTF-8 char"
    );
}

#[test]
fn test_cap_bash_stream_keeps_tail_within_budget() {
    let marker = "[... Output truncated ...]";
    let (text, omitted, marked) = cap_bash_stream("x".repeat(5000), 100, marker, false);
    assert!(marked);
    assert!(text.starts_with(marker));
    assert!(text.ends_with("xxxx"));
    assert!(text.len() <= 100, "got {} bytes", text.len());
    assert_eq!(omitted, 5000 - (text.len() - marker.len() - 1));

    // A capture-side truncation still gets a marker when the display fits.
    let (text, omitted, marked) = cap_bash_stream("abc".to_string(), 100, "M", true);
    assert!(marked);
    assert_eq!(text, "M\nabc");
    assert_eq!(omitted, 0);

    // 0 = unlimited.
    let (text, omitted, marked) = cap_bash_stream("abc".to_string(), 0, "M", false);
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
    assert!(validate_path("").is_err());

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
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |n| {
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
    let defs = get_tool_definitions(
        Some("greptimedb"),
        false,
        &crate::runtime::Policy::default(),
        |n| n == "data_search" || n == "data_schema",
    );
    let names: Vec<&str> = defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["data_search", "data_schema"]);
}

/// KB tools are registered only when the `kb` feature resolved a library at
/// startup (the library always lives under the app data directory).
#[cfg(feature = "kb")]
#[test]
fn test_get_tool_definitions_kb_tools_with_kb_dir() {
    let defs = get_tool_definitions(None, true, &crate::runtime::Policy::default(), |_| true);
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
        assert!(
            names.contains(&n),
            "{} must be registered when the KB feature is on",
            n
        );
    }
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |_| true);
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

fn mask(text: &str) -> Mask {
    Mask::parse(text).unwrap()
}

fn policy(file: &str, kb: &str, python: &str, git: &str) -> crate::runtime::Policy {
    crate::runtime::Policy {
        file: mask(file),
        fs_delete: mask("----"),
        net: mask("n"),
        data: mask("r---"),
        kb: mask(kb),
        python: mask(python),
        git: mask(git),
        bash: mask("x"),
    }
}

fn policy_bash(bash: &str) -> crate::runtime::Policy {
    crate::runtime::Policy {
        bash: mask(bash),
        ..Default::default()
    }
}

/// File and net masks only; the other families keep their defaults.
fn policy_file_net(file: &str, net: &str) -> crate::runtime::Policy {
    crate::runtime::Policy {
        file: mask(file),
        net: mask(net),
        ..Default::default()
    }
}

#[test]
fn unknown_tools_are_denied() {
    let policy = crate::runtime::Policy::default();
    assert!(!crate::tools::tool_allowed(&policy, "future_tool"));
}

#[tokio::test]
async fn unknown_tool_call_is_rejected() {
    let decision = confirm_execute_tool(
        "future_tool",
        &json!({}),
        &crate::runtime::Policy::default(),
        |_| true,
    )
    .await;
    assert!(!decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::SystemError);
}

#[test]
fn tool_registration_follows_masks() {
    // file r--: reads exist, writes and exec do not.
    let p = policy("r---", "rw--", "-wx-", "r---");
    assert!(crate::tools::tool_allowed(&p, "read_file"));
    assert!(!crate::tools::tool_allowed(&p, "write_file"));
    assert!(!crate::tools::tool_allowed(&p, "calc"));

    // kb R--: reads exist, writes do not.
    let p = policy("rwx-", "R---", "-wx-", "r---");
    assert!(crate::tools::tool_allowed(&p, "kb_search"));
    assert!(!crate::tools::tool_allowed(&p, "kb_insert"));

    // bash is not registered while the built-in allowlist is empty, regardless
    // of the grant.
    assert!(!crate::tools::tool_allowed(
        &policy_bash("x"),
        "execute_bash"
    ));
    assert!(!crate::tools::bash_available());

    // python without x is hidden.
    let p = policy("rwx-", "rw--", "----", "r---");
    assert!(!crate::tools::tool_allowed(&p, "mini_python_interpreter"));
}

/// `search_text` / `replace_text` are split across the read and write classes.
#[test]
fn text_tools_follow_their_file_class() {
    // Read only: search exists, replace does not.
    let p = policy("r---", "rw--", "-wx-", "r---");
    assert!(crate::tools::tool_allowed(&p, "search_text"));
    assert!(!crate::tools::tool_allowed(&p, "replace_text"));

    // Write only: the reverse.
    let p = policy("-w--", "rw--", "-wx-", "r---");
    assert!(!crate::tools::tool_allowed(&p, "search_text"));
    assert!(crate::tools::tool_allowed(&p, "replace_text"));
}

#[tokio::test]
async fn replace_text_follows_the_file_write_level() {
    let args = json!({ "pattern": "a", "replacement": "b" });

    // Automatic write: no prompt, and the reason names the file grant.
    let decision = confirm_execute_tool(
        "replace_text",
        &args,
        &policy("rW--", "rw--", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
    assert!(decision.reason.unwrap().contains("file grant"));

    // Write denied: rejected before any prompt.
    let decision = confirm_execute_tool(
        "replace_text",
        &args,
        &policy("r---", "rw--", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(!decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::SystemError);
}

/// The new tool must be reachable through the shared dispatcher.
#[tokio::test]
async fn replace_text_dispatches_through_execute_tool() {
    let dir = get_temp_path("dispatch_replace");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    fs::write(&file, "needle\n").unwrap();

    let context = tool_context(|_| true);
    let res = execute_tool(
        "replace_text",
        &json!({
            "pattern": "needle",
            "replacement": "stone",
            "path": file.to_str().unwrap()
        }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["replacements"], 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), "stone\n");

    fs::remove_dir_all(dir).ok();
}

/// `fetch_web` must follow `net`, not `file`: the two masks are independent.
#[test]
fn fetch_web_follows_the_net_mask() {
    // File denied, net allowed: only the network tool survives.
    let p = policy_file_net("----", "n");
    assert!(!crate::tools::tool_allowed(&p, "read_file"));
    assert!(crate::tools::tool_allowed(&p, "fetch_web"));

    // Net denied, file allowed: the reverse.
    let p = policy_file_net("rwx-", "----");
    assert!(crate::tools::tool_allowed(&p, "read_file"));
    assert!(!crate::tools::tool_allowed(&p, "fetch_web"));
}

#[tokio::test]
async fn fetch_web_auto_confirm_reports_the_net_grant() {
    let decision = confirm_execute_tool(
        "fetch_web",
        &json!({ "url": "https://example.com" }),
        &policy_file_net("rwx-", "N"),
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
    assert!(
        decision.reason.unwrap().contains("net grant"),
        "decision should name the net family"
    );
}

#[test]
fn execute_bash_is_hidden_with_empty_allowlist() {
    assert!(!crate::tools::bash_available());
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |_| true);
    let names: Vec<&str> = defs
        .iter()
        .map(|d| d["function"]["name"].as_str().unwrap())
        .collect();
    assert!(
        !names.contains(&"execute_bash"),
        "execute_bash must not be registered while the allowlist is empty"
    );
}

#[test]
fn file_utility_tools_follow_file_read_mask() {
    let p = policy("r---", "rw--", "----", "----");
    assert!(crate::tools::tool_allowed(&p, "stat_file"));
    assert!(crate::tools::tool_allowed(&p, "diff_files"));

    let p = policy("----", "rw--", "----", "----");
    assert!(!crate::tools::tool_allowed(&p, "stat_file"));
    assert!(!crate::tools::tool_allowed(&p, "diff_files"));
}

#[tokio::test]
async fn file_utility_tools_dispatch_through_execute_tool() {
    let a = get_temp_path("dispatch_file_a");
    let b = get_temp_path("dispatch_file_b");
    fs::write(&a, "x\n").unwrap();
    fs::write(&b, "y\n").unwrap();
    let a_rel = a.to_string_lossy().into_owned();
    let b_rel = b.to_string_lossy().into_owned();
    let context = tool_context(|_| true);

    let stat = execute_tool("stat_file", &json!({ "paths": [a_rel] }), &context, None)
        .await
        .unwrap();
    assert_eq!(stat["entries"][0]["kind"], "file");

    let diff = execute_tool(
        "diff_files",
        &json!({ "old_path": a_rel, "new_path": b_rel }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert_eq!(diff["identical"], false);

    fs::remove_file(a).ok();
    fs::remove_file(b).ok();
}

fn infer_name(defs: &[serde_json::Value], arguments: serde_json::Value) -> String {
    use crate::model::{FunctionCall, ToolCall};
    let mut calls = vec![ToolCall {
        id: String::new(),
        tool_type: "function".to_string(),
        function: FunctionCall {
            name: String::new(),
            arguments,
        },
        thought_signature: None,
    }];
    crate::compat_resilience::post_process_tool_calls(&mut calls, defs);
    calls[0].function.name.clone()
}

#[test]
fn name_inference_keeps_repo_status_for_paths() {
    // `stat_file` shares the sole key `paths` with the repo tools, so a nameless
    // `{paths}` call must keep the historical repo_status inference.
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |_| true);
    assert_eq!(infer_name(&defs, json!({ "paths": ["a"] })), "repo_status");
}

#[test]
fn name_inference_uses_stat_file_without_repo_collision() {
    // Outside a git workspace no other tool accepts `paths`, so stat_file is
    // inferable again.
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |n| {
        !n.starts_with("repo_")
    });
    assert_eq!(infer_name(&defs, json!({ "paths": ["a"] })), "stat_file");
}

#[test]
fn name_inference_prefers_the_read_tool_for_pattern() {
    // `pattern` is required by both text tools, but a nameless call carries no
    // write intent, so `replace_text` never wins the inference.
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |_| true);
    assert_eq!(infer_name(&defs, json!({ "pattern": "x" })), "search_text");
}

#[test]
fn dropped_tool_calls_are_removed_not_added() {
    // `call_llm` derives the dropped count as `before - after`; the filter must
    // only remove (an unrecoverable call has no name and invalid JSON).
    use crate::model::{FunctionCall, ToolCall};
    let call = |name: &str, arguments: &str| ToolCall {
        id: String::new(),
        tool_type: "function".to_string(),
        function: FunctionCall {
            name: name.to_string(),
            arguments: serde_json::Value::String(arguments.to_string()),
        },
        thought_signature: None,
    };
    let mut calls = vec![call("read_file", r#"{"path":"a"}"#), call("", "{not json")];
    let before = calls.len();
    crate::compat_resilience::post_process_tool_calls(&mut calls, &[]);
    assert_eq!(before.saturating_sub(calls.len()), 1);
    assert_eq!(calls[0].function.name, "read_file");
}

#[test]
fn extract_msg_base_falls_back_to_message() {
    // A gateway that ignores `stream` answers in `choices[0].message`.
    let full = json!({
        "choices": [{
            "message": {
                "content": "hi",
                "tool_calls": [{"id": "c1", "function": {"name": "read_file", "arguments": "{}"}}]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let base = crate::compat_resilience::extract_msg_base(&full);
    assert_eq!(base["content"], "hi");
    assert!(base["tool_calls"].is_array());

    // `delta` wins whenever it is present (all normal streaming).
    let streamed = json!({"choices": [{"delta": {"content": "hi"}, "message": {"content": "no"}}]});
    let base = crate::compat_resilience::extract_msg_base(&streamed);
    assert_eq!(base["content"], "hi");

    // An explicit `delta: null` counts as absent.
    let null_delta = json!({"choices": [{"delta": null, "message": {"content": "hi"}}]});
    assert_eq!(
        crate::compat_resilience::extract_msg_base(&null_delta)["content"],
        "hi"
    );

    // Finish-only chunks and Ollama keep their behavior.
    let finish = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]});
    assert!(
        crate::compat_resilience::extract_msg_base(&finish)
            .get("content")
            .is_none()
    );
    let ollama = json!({"message": {"content": "hi"}, "done": false});
    assert_eq!(
        crate::compat_resilience::extract_msg_base(&ollama)["content"],
        "hi"
    );
}

#[test]
fn indexless_tool_calls_take_separate_slots() {
    // OpenAI's non-streaming shape has no `index`; a batch must not collapse.
    let mut calls: Vec<crate::model::ToolCall> = Vec::new();
    let batch = vec![
        json!({"function": {"name": "read_file", "arguments": "{}"}}),
        json!({"function": {"name": "search_text", "arguments": "{}"}}),
    ];
    crate::compat_resilience::merge_tool_call_delta(&mut calls, &batch, 0, true);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].function.name, "search_text");
}

#[test]
fn name_inference_detects_diff_files() {
    let defs = get_tool_definitions(None, false, &crate::runtime::Policy::default(), |_| true);
    assert_eq!(
        infer_name(&defs, json!({ "old_path": "a", "new_path": "b" })),
        "diff_files"
    );
}

#[tokio::test]
async fn bash_commands_follow_the_bash_x_grant() {
    // `x` automatic: a command runs without a prompt.
    let p = policy_bash("X");
    let decision = confirm_execute_tool(
        "execute_bash",
        &json!({ "command": "rm -rf x" }),
        &p,
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);

    // `x` denied: rejected before any prompt.
    let p = policy_bash("----");
    let decision =
        confirm_execute_tool("execute_bash", &json!({ "command": "ls -la" }), &p, |_| {
            true
        })
        .await;
    assert!(!decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::SystemError);
}

#[tokio::test]
async fn test_confirm_execute_tool_rejects_disabled_without_prompt() {
    // Disabled tools are rejected before any prompt or mask rule.
    let decision = confirm_execute_tool(
        "execute_bash",
        &json!({ "command": "ls" }),
        &policy("RWX-", "RW--", "-WX-", "R---"),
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
async fn test_confirm_execute_tool_git_auto_approves_reads() {
    let decision = confirm_execute_tool(
        "repo_status",
        &json!({}),
        &policy("rwx-", "rw--", "-wx-", "R---"),
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
}

#[tokio::test]
async fn test_confirm_execute_tool_calc_auto_when_exec_is_automatic() {
    let decision = confirm_execute_tool(
        "calc",
        &json!({ "expressions": ["1 + 1"] }),
        &policy("RWX-", "rw--", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
}

#[tokio::test]
async fn test_confirm_execute_tool_list_directory_tolerates_trailing_slash() {
    let decision = confirm_execute_tool(
        "list_directory",
        &json!({ "path": "artifacts/" }),
        &policy("R---", "rw--", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(
        decision.proceed,
        "list_directory 'artifacts/' must auto-confirm"
    );
    assert_eq!(decision.kind, ToolRunDecisionKind::AutoConfirm);
}

/// KB approval follows its own mask: `Rw-` approves reads only, `R--` denies
/// writes outright, `RW-` approves both.
#[cfg(feature = "kb")]
#[tokio::test]
async fn kb_approval_gate_follows_its_mask() {
    let read = confirm_execute_tool(
        "kb_search",
        &json!({ "query": "SELECT 1" }),
        &policy("rwx-", "Rw--", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(read.proceed, "R must approve KB reads");
    assert_eq!(read.kind, ToolRunDecisionKind::AutoConfirm);

    let denied_write = confirm_execute_tool(
        "kb_update",
        &json!({ "target_type": "documents", "target_id": "x" }),
        &policy("rwx-", "R---", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(!denied_write.proceed, "denied write must be rejected");
    assert_eq!(denied_write.kind, ToolRunDecisionKind::SystemError);

    let write = confirm_execute_tool(
        "kb_update",
        &json!({ "target_type": "documents", "target_id": "x" }),
        &policy("rwx-", "RW--", "-wx-", "r---"),
        |_| true,
    )
    .await;
    assert!(write.proceed, "W must approve KB writes");
    assert_eq!(write.kind, ToolRunDecisionKind::AutoConfirm);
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
    let (content, end, capped, partial) = slice_lines_capped(&lines, 1, 2, 5);
    assert!(capped && partial);
    assert_eq!(end, 1);
    assert_eq!(content, "あ");

    // 13 bytes fit the first line but not the second -> whole first line only.
    let (content, end, capped, partial) = slice_lines_capped(&lines, 1, 2, 13);
    assert!(capped && !partial);
    assert_eq!(end, 1);
    assert_eq!(content, "ああああ");
}

#[test]
fn repo_write_tools_require_the_write_grant() {
    let mut policy = policy("rwx-", "rw--", "-wx-", "r---");
    assert!(!crate::tools::tool_allowed(&policy, "repo_commit"));
    assert!(!crate::tools::tool_allowed(&policy, "repo_add"));
    assert!(crate::tools::tool_allowed(&policy, "repo_status"));

    policy.git = mask("rw--");
    assert!(crate::tools::tool_allowed(&policy, "repo_commit"));
    assert!(crate::tools::tool_allowed(&policy, "repo_add"));

    policy.git = mask("rW--");
    assert!(crate::tools::tool_allowed(&policy, "repo_commit"));
}

#[test]
fn name_inference_ignores_repo_write_tools() {
    let policy = policy("rwx-", "rw--", "-wx-", "rw--");
    let defs = get_tool_definitions(None, false, &policy, |_| true);
    let has = |name: &str| {
        defs.iter().any(|def| {
            def.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                == Some(name)
        })
    };
    assert!(has("repo_add"), "write tools must be defined when allowed");
    assert_eq!(infer_name(&defs, json!({ "paths": ["a"] })), "repo_status");
}

fn named_call(name: &str, arguments: serde_json::Value) -> crate::model::ToolCall {
    use crate::model::FunctionCall;
    crate::model::ToolCall {
        id: String::new(),
        tool_type: "function".to_string(),
        function: FunctionCall {
            name: name.to_string(),
            arguments,
        },
        thought_signature: None,
    }
}

#[test]
fn nameless_calls_never_inherit_write_tools() {
    let defs = get_tool_definitions(None, false, &policy("rwx-", "rw--", "-wx-", "rw--"), |_| {
        true
    });

    // Even directly after a write call, a nameless call must not become one;
    // its arguments (`content`) do not fit any read tool, so it is dropped.
    let mut calls = vec![
        named_call("write_file", json!({"path": "a.txt", "content": "x"})),
        named_call("", json!({"path": "a.txt", "content": "x"})),
    ];
    crate::compat_resilience::post_process_tool_calls(&mut calls, &defs);
    assert_eq!(calls.len(), 1, "the nameless write must be dropped");
    assert_eq!(calls[0].function.name, "write_file");

    // Reads keep the historical inheritance from the previous call.
    let mut calls = vec![
        named_call("read_file", json!({"path": "a.txt"})),
        named_call("", json!({"path": "b.txt"})),
    ];
    crate::compat_resilience::post_process_tool_calls(&mut calls, &defs);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].function.name, "read_file");
}

#[test]
fn private_roots_cover_config_data_and_state() {
    let base = get_temp_path("private_roots");
    fs::create_dir_all(&base).unwrap();
    let base = fs::canonicalize(&base).unwrap();
    let paths = crate::paths::Paths {
        config_dir: base.join("config"),
        data_dir: base.join("data"),
        state_dir: base.join("state"),
    };
    fs::create_dir_all(&paths.state_dir).unwrap();
    let roots = private_roots_from(&paths);

    assert!(is_path_under_roots(
        &paths.state_dir.join("logs").join("agent.jsonl"),
        &roots
    ));
    assert!(!is_path_under_roots(&base.join("src"), &roots));
    assert!(workspace_contains_roots(&base, &roots));
    assert!(!workspace_contains_roots(&base.join("project"), &roots));

    fs::remove_dir_all(&base).ok();
}

#[cfg(unix)]
#[test]
fn write_file_rejects_symlinked_ancestor_escape() {
    use std::os::unix::fs::symlink;

    let ws = get_temp_path("escape_ws");
    fs::create_dir_all(&ws).unwrap();
    let outside = std::env::temp_dir().join(format!(
        "agt_escape_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&outside).unwrap();
    let link = ws.join("link");
    symlink(&outside, &link).unwrap();

    // Missing intermediate directories below a symlinked ancestor must not be
    // auto-created outside the workspace.
    let target = link.join("new").join("sub").join("pwn.txt");
    let target_str = target.to_str().unwrap();
    let err = execute_write_file(&json!({ "path": target_str, "content": "pwn" }))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
    assert!(!outside.join("new").exists());
    assert!(crate::tools::validate_path(target_str).is_err());

    fs::remove_dir_all(&ws).ok();
    fs::remove_dir_all(&outside).ok();
}

#[test]
fn write_and_replace_reject_git_paths() {
    let ws = get_temp_path("gitwrite");
    let gitdir = ws.join(".git");
    fs::create_dir_all(&gitdir).unwrap();
    let config = gitdir.join("config");
    fs::write(&config, "[core]\n").unwrap();
    let config_str = config.to_str().unwrap();

    let err = execute_write_file(&json!({ "path": config_str, "content": "x" }))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
    let err = execute_str_replace(&json!({
        "path": config_str,
        "old_string": "[core]",
        "new_string": "[x]"
    }))
    .unwrap_err()
    .to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");

    fs::remove_dir_all(&ws).ok();
}

#[test]
fn decode_http_body_honors_charset() {
    let shift_jis = [0x83, 0x65, 0x83, 0x58, 0x83, 0x67];
    assert_eq!(
        crate::tools::decode_http_body(&shift_jis, "text/html; charset=Shift_JIS"),
        "テスト"
    );
    assert_eq!(
        crate::tools::decode_http_body(b"plain", "text/plain"),
        "plain"
    );
}
