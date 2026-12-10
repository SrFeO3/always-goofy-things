use super::*;

/// Long enough to be masked by exact value.
#[test]
fn masks_registered_secret_values() {
    register("sk-abcdefghijklmnop");
    assert_eq!(mask("key=sk-abcdefghijklmnop"), "key=***");
    assert_eq!(
        mask("twice sk-abcdefghijklmnop and sk-abcdefghijklmnop"),
        "twice *** and ***"
    );
}

/// Short values are not masked verbatim (they would hit ordinary prose).
#[test]
fn short_values_are_not_masked_verbatim() {
    register("abc");
    assert_eq!(mask("abc def"), "abc def");
}

/// URL userinfo is masked regardless of its length.
#[test]
fn url_userinfo_is_always_masked() {
    assert_eq!(
        mask("https://u:p@example.com/x"),
        "https://***@example.com/x"
    );
    assert_eq!(mask("https://a@example.com/x"), "https://***@example.com/x");
    assert_eq!(mask("https://example.com/x"), "https://example.com/x");
}

/// Suspicious query parameters are masked regardless of value length.
#[test]
fn suspicious_query_parameters_are_masked() {
    assert_eq!(
        mask("https://example.com/x?api_key=abc&y=1"),
        "https://example.com/x?api_key=***&y=1"
    );
    assert_eq!(
        mask("https://example.com/x?a=1&access_token=zzz"),
        "https://example.com/x?a=1&access_token=***"
    );
    assert_eq!(
        mask("https://example.com/x?q=hello"),
        "https://example.com/x?q=hello"
    );
}

/// Masking walks nested JSON so app-log fields are covered too.
#[test]
fn masks_nested_json_values() {
    register("sk-abcdefghijklmnop");
    let mut value = serde_json::json!({
        "url": "https://u:p@example.com/x?token=t",
        "items": ["sk-abcdefghijklmnop", 3],
        "nested": { "note": "sk-abcdefghijklmnop" },
    });
    mask_json(&mut value);
    let text = value.to_string();
    assert!(!text.contains("sk-abcdefghijklmnop"), "{text}");
    assert!(!text.contains("u:p@"), "{text}");
    assert!(!text.contains("token=t"), "{text}");
}

#[test]
fn detects_url_userinfo() {
    assert!(url_has_userinfo("https://user:pass@example.com"));
    assert!(url_has_userinfo("https://user@example.com"));
    assert!(!url_has_userinfo("https://example.com/v1?x=1"));
    assert!(!url_has_userinfo("not a url"));
}
