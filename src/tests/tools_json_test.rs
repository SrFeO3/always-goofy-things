use serde_json::{Value, json};

use super::*;

/// Build a parent request and frame it the same way the tool does, so these
/// tests cover both argument validation and the child logic.
fn envelope(
    query: &str,
    input: Option<&str>,
    slurp: bool,
    null_input: bool,
    limit: usize,
    offset: usize,
) -> Vec<u8> {
    let mut args = json!({ "query": query, "limit": limit, "offset": offset });
    let map = args.as_object_mut().unwrap();
    if let Some(input) = input {
        map.insert("input".to_string(), json!(input));
    }
    if slurp {
        map.insert("slurp".to_string(), json!(true));
    }
    if null_input {
        map.insert("null_input".to_string(), json!(true));
    }
    let request = Request::parse(&args).expect("valid request");
    request.envelope(131_072).expect("envelope")
}

fn run(
    query: &str,
    input: Option<&str>,
    slurp: bool,
    null_input: bool,
    limit: usize,
    offset: usize,
) -> Value {
    let bytes = process_envelope(&envelope(query, input, slurp, null_input, limit, offset));
    serde_json::from_slice(&bytes).expect("valid response")
}

fn ok(
    query: &str,
    input: Option<&str>,
    slurp: bool,
    null_input: bool,
    limit: usize,
    offset: usize,
) -> Value {
    let response = run(query, input, slurp, null_input, limit, offset);
    assert_eq!(response["ok"], json!(true), "expected ok: {response}");
    response
}

fn code(response: &Value) -> &str {
    assert_eq!(response["ok"], json!(false), "expected err: {response}");
    response["code"].as_str().unwrap()
}

#[test]
fn filters_stream_values() {
    let response = ok(
        ".[] | .name",
        Some(r#"[{"name":"a"},{"name":"b"}]"#),
        false,
        false,
        200,
        0,
    );
    assert_eq!(response["values"], json!(["a", "b"]));
    assert_eq!(response["input_values"], json!(1));
    assert_eq!(response["truncated"], json!(false));
}

#[test]
fn streams_ndjson_inputs() {
    let response = ok(".a", Some("{\"a\":1}\n{\"a\":2}\n"), false, false, 200, 0);
    assert_eq!(response["values"], json!([1, 2]));
    assert_eq!(response["input_values"], json!(2));
}

#[test]
fn slurp_wraps_inputs() {
    let response = ok("add", Some("1 2 3"), true, false, 200, 0);
    assert_eq!(response["values"], json!([6]));
    // input_values counts values before slurp.
    assert_eq!(response["input_values"], json!(3));
}

#[test]
fn null_input_runs_once() {
    let response = ok("1 + 1", None, false, true, 200, 0);
    assert_eq!(response["values"], json!([2]));
    assert_eq!(response["input_values"], json!(0));
}

#[test]
fn paginates_by_output_value() {
    let response = ok("range(0; 10)", Some("null"), false, false, 3, 2);
    assert_eq!(response["values"], json!([2, 3, 4]));
    assert_eq!(response["total_values"], json!(3));
    assert_eq!(response["truncated"], json!(true));
    assert_eq!(response["truncated_reasons"], json!(["value_limit"]));
    assert_eq!(response["next_offset"], json!(5));
}

#[test]
fn exact_limit_is_not_truncated() {
    let response = ok("range(0; 3)", Some("null"), false, false, 3, 0);
    assert_eq!(response["values"], json!([0, 1, 2]));
    assert_eq!(response["truncated"], json!(false));
    assert!(response.get("next_offset").is_none());
}

#[test]
fn empty_input_is_valid() {
    let response = ok(".", Some(""), false, false, 200, 0);
    assert_eq!(response["values"], json!([]));
    assert_eq!(response["input_values"], json!(0));
}

#[test]
fn empty_slurp_is_empty_array() {
    let response = ok("length", Some(""), true, false, 200, 0);
    assert_eq!(response["values"], json!([0]));
    assert_eq!(response["input_values"], json!(0));
}

#[test]
fn def_reduce_and_range_are_allowed() {
    let response = ok(
        "def inc: . + 1; reduce range(0; 3) as $x (0; . + $x) | inc",
        Some("null"),
        false,
        false,
        200,
        0,
    );
    assert_eq!(response["values"], json!([4]));
}

#[test]
fn field_named_env_is_allowed() {
    let response = ok(".env", Some(r#"{"env":42}"#), false, false, 200, 0);
    assert_eq!(response["values"], json!([42]));
}

#[test]
fn getpath_is_allowed() {
    let response = ok(
        "getpath([\"a\", \"b\" ])",
        Some(r#"{"a":{"b":7}}"#),
        false,
        false,
        200,
        0,
    );
    assert_eq!(response["values"], json!([7]));
}

#[test]
fn denies_ambient_io() {
    for query in [
        "env",
        "input",
        "inputs",
        "debug",
        "stderr",
        "now",
        "localtime",
        "halt",
    ] {
        assert_eq!(
            code(&run(query, Some("null"), false, false, 200, 0)),
            "INVALID_QUERY",
            "query {query} should be denied"
        );
    }
    assert_eq!(
        code(&run("$ENV", None, false, true, 200, 0)),
        "INVALID_QUERY"
    );
    assert_eq!(
        code(&run("map(select(env))", Some("[1]"), false, false, 200, 0)),
        "INVALID_QUERY"
    );
}

#[test]
fn invalid_json_is_reported() {
    assert_eq!(
        code(&run(".", Some("{bad"), false, false, 200, 0)),
        "INVALID_JSON"
    );
}

#[test]
fn deep_input_is_rejected() {
    let depth = 200;
    let input = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    assert_eq!(
        code(&run(".", Some(&input), false, false, 200, 0)),
        "INVALID_JSON"
    );
}

#[test]
fn string_containing_brackets_is_not_deep() {
    let response = ok(".", Some(r#""[[[[[[""#), false, false, 200, 0);
    assert_eq!(response["values"], json!(["[[[[[["]));
}

#[test]
fn invalid_syntax_is_reported() {
    assert_eq!(
        code(&run(".[", Some("null"), false, false, 200, 0)),
        "INVALID_QUERY"
    );
}

#[test]
fn rejects_bad_arguments() {
    let cases = [
        json!({ "query": ".", "input": "{}", "path": "x.json" }),
        json!({ "query": ".", "null_input": true, "slurp": true }),
        json!({ "query": "." }),
        json!({ "query": ".", "input": "{}", "limit": 0 }),
        json!({ "query": ".", "input": "{}", "limit": 1001 }),
        json!({ "query": ".", "input": "{}", "offset": 10001 }),
        json!({ "query": ".", "input": "{}", "limit": "x" }),
    ];
    for args in cases {
        let err = Request::parse(&args).err().expect("expected an error");
        assert!(
            err.to_string().starts_with("[INVALID_ARGUMENTS]"),
            "unexpected error for {args}: {err}"
        );
    }
}

#[test]
fn rejects_oversized_query() {
    let query = ".".repeat(MAX_FILTER_BYTES + 1);
    let args = json!({ "query": query, "input": "{}" });
    let err = Request::parse(&args).err().expect("expected an error");
    assert!(err.to_string().starts_with("[INVALID_QUERY]"));
}

#[test]
fn byte_limit_truncates_and_pages() {
    let args = json!({ "query": "range(0; 100)", "input": "null" });
    let request = Request::parse(&args).unwrap();
    let bytes = process_envelope(&request.envelope(400).unwrap());
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["ok"], json!(true));
    assert_eq!(response["truncated"], json!(true));
    let reasons = response["truncated_reasons"].as_array().unwrap();
    assert!(reasons.contains(&json!("byte_limit")));
    assert!(response.get("next_offset").is_some());
    assert!(response.get("output_bytes_omitted").is_some());
    assert!(!response["values"].as_array().unwrap().is_empty());
}

#[test]
fn module_spawns_only_the_self_exec_child() {
    // The child is the same binary; this module must never name jq/jaq/bash.
    let src = include_str!("../tools_json.rs");
    for needle in ["\"jq\"", "\"jaq\"", "\"bash\""] {
        assert!(!src.contains(needle), "must not spawn {needle}");
    }
    assert!(src.contains("current_exe"));
}

#[test]
fn reads_workspace_file() {
    let root = std::env::current_dir().unwrap();
    crate::tools::set_workspace_root(root.clone());
    let dir = root.join("tmp");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tools_json_sample.json");
    std::fs::write(&path, r#"[1, 2, 3]"#).unwrap();
    let rel = "tmp/tools_json_sample.json";

    let args = json!({ "query": "length", "path": rel });
    let request = Request::parse(&args).expect("valid request");
    let response = process_envelope(&request.envelope(131_072).unwrap());
    let response: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(response["ok"], json!(true));
    assert_eq!(response["values"], json!([3]));

    std::fs::remove_file(&path).ok();
}
