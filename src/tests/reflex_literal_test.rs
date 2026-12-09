//! Tests for `src/reflex_literal.rs`: the literal-matching safety filters used
//! by `--unsafe-reflex` auto-confirmation.
//!
//! Focus: `is_safe_grep_query` now shares the in-process `grep_search`
//! validator. Any syntactically valid Rust regex (including `\d`, `(?i)`, and
//! Japanese literals) is accepted; shell metacharacters are ordinary regex
//! characters, so they are safe because no shell or child process is used.
//! Control characters, `\n`/`\r` escapes, and inline `s` flags stay rejected.
//! Also locks the safety invariants of `is_safe_subpath`.

use super::*;

// ---------------------------------------------------------------------------
// is_safe_grep_query: allowed
// ---------------------------------------------------------------------------

#[test]
fn ascii_and_regex_queries_are_allowed() {
    for q in [
        "abc",
        "ABC_123 -",
        "some query",
        "a|b",
        "[a-z]+",
        "a.b",
        "foo.*bar",
        "^fn main\\(",
        "\\d+",
        "\\w",
        "\\bfoo",
        "(?i)foo",
        "[[:alpha:]]",
        "^foo$",
        "日本語",
    ] {
        assert!(is_safe_grep_query(q), "should allow {q:?}");
    }
}

#[test]
fn japanese_queries_are_allowed() {
    for q in ["よ", "ひらがな", "モニタリング", "必須", "株式会社"] {
        assert!(is_safe_grep_query(q), "should allow {q:?}");
    }
}

#[test]
fn mixed_ascii_and_japanese_are_allowed() {
    for q in [
        "クラウドService",
        "Service受領",
        "モodel",
        "股 式",
        "must-例",
    ] {
        assert!(is_safe_grep_query(q), "should allow {q:?}");
    }
}

#[test]
fn shell_and_regex_punctuation_are_allowed() {
    // These are ordinary regex characters now that matching is in-process.
    for q in [
        "a; rm -rf",
        "a|b",
        "a&b",
        "a>b",
        "a<b",
        "$HOME",
        "(a|b)",
        "a*b",
        "a+b",
        "a?b",
        "\"",
        "'",
        "a\"b",
        "a'b",
        "§",
        "##",
        ":",
        ";",
        "@",
        "%",
        "!",
        "..",
        "../etc",
        "./x",
    ] {
        assert!(is_safe_grep_query(q), "should allow {q:?}");
    }
}

// ---------------------------------------------------------------------------
// is_safe_grep_query: rejected
// ---------------------------------------------------------------------------

#[test]
fn empty_query_is_rejected() {
    assert!(!is_safe_grep_query(""));
}

#[test]
fn control_characters_are_rejected() {
    for q in ["a\nb", "a\tb", "a\rb"] {
        assert!(!is_safe_grep_query(q), "should reject {q:?}");
    }
}

#[test]
fn newline_escapes_are_rejected() {
    for q in ["a\\nb", "a\\rb"] {
        assert!(!is_safe_grep_query(q), "should reject {q:?}");
    }
}

#[test]
fn dot_matches_newline_flag_is_rejected() {
    for q in ["(?s)", "(?-s)", "(?is)foo", "(?s:.)"] {
        assert!(!is_safe_grep_query(q), "should reject {q:?}");
    }
}

#[test]
fn unsupported_or_invalid_regex_is_rejected() {
    for q in [
        "(?=foo)", // lookahead
        "(?!foo)", // negative lookahead
        "\\1",     // backreference
        "[abc",    // unclosed class
        "(abc",    // unclosed group
        "abc)",    // unmatched close
        "\\",      // trailing escape
        "a\\",     // trailing escape
    ] {
        assert!(!is_safe_grep_query(q), "should reject {q:?}");
    }
}

#[test]
fn query_length_is_capped() {
    assert!(is_safe_grep_query(&"a".repeat(MAX_GREP_PATTERN_BYTES)));
    assert!(!is_safe_grep_query(&"a".repeat(MAX_GREP_PATTERN_BYTES + 1)));
    assert!(!is_safe_grep_query(
        &"あ".repeat(MAX_GREP_PATTERN_BYTES / 3 + 1)
    ));
}

// ---------------------------------------------------------------------------
// is_safe_subpath: safety invariants
// ---------------------------------------------------------------------------

#[test]
fn exact_commands_match_literally() {
    // Bare `cargo fmt` (rewrites files) auto-confirms under --unsafe-reflex;
    // check-only forms fall through to the interactive prompt.
    assert!(is_exact_matched_command("cargo check"));
    assert!(is_exact_matched_command("cargo fmt"));
    assert!(is_exact_matched_command("cargo fmt --check"));
    assert!(is_exact_matched_command("cargo fmt -- --check"));
    assert!(is_exact_matched_command("cargo clippy"));
    assert!(!is_exact_matched_command("cargo fmt --all"));
}

#[test]
fn subpath_accepts_workspace_relative_paths() {
    assert!(is_safe_subpath("artifacts"));
    assert!(is_safe_subpath("artifacts/checklist.md"));
    assert!(is_safe_subpath("./artifacts"));
    assert!(is_safe_subpath("src/main.rs"));
    assert!(is_safe_subpath("."));
    assert!(is_safe_subpath("./"));
}

#[test]
fn subpath_rejects_traversal_absolute_and_home() {
    for p in [
        "/etc/passwd",   // absolute
        "../etc/passwd", // parent traversal
        "a/../../b",     // nested traversal
        "a//b",          // double slash
        "~",             // home expansion
    ] {
        assert!(!is_safe_subpath(p), "should reject {p:?}");
    }
}

#[test]
fn subpath_rejects_trailing_slash() {
    // `list_directory artifacts/` is rejected by the subpath rule.
    assert!(!is_safe_subpath("artifacts/"));
}
