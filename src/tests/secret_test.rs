use super::*;

/// Registration requires 32 bytes for the whole value (prefixes included).
#[test]
fn registration_requires_32_bytes() {
    assert!(!is_maskable(&"x".repeat(31)));
    assert!(is_maskable(&"x".repeat(32)));
    let short_prefixed = format!("sk-{}", "x".repeat(28));
    let long_prefixed = format!("sk-{}", "x".repeat(29));
    assert!(!is_maskable(&short_prefixed));
    assert!(is_maskable(&long_prefixed));
}

/// Long enough to be masked by exact value.
#[test]
fn masks_registered_secret_values() {
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    register(secret);
    assert_eq!(
        mask_registered_with_url(&format!("key={secret}")),
        "key=***"
    );
    assert_eq!(
        mask_registered_with_url(&format!("twice {secret} and {secret}")),
        "twice *** and ***"
    );
}

/// Short values are not masked verbatim (they would hit ordinary prose).
#[test]
fn short_values_are_not_masked_verbatim() {
    register("abc");
    assert_eq!(mask_registered_with_url("abc def"), "abc def");
}

/// A shorter registered secret that is a prefix of a longer one must not leave
/// the longer value's suffix exposed; placeholders stay fixed-width.
#[test]
fn longer_secret_wins_over_prefix_secret() {
    let shorter = "overlap-secret-abcdefghijklmnopqrstuvwxyz";
    let longer = format!("{shorter}-extra");
    register(shorter);
    register(&longer);
    assert_eq!(mask_registered_with_url(&longer), "***");
}

/// URL userinfo is masked regardless of its length.
#[test]
fn url_userinfo_is_always_masked() {
    assert_eq!(
        mask_registered_with_url("https://u:p@example.com/x"),
        "https://***@example.com/x"
    );
    assert_eq!(
        mask_registered_with_url("https://a@example.com/x"),
        "https://***@example.com/x"
    );
    assert_eq!(
        mask_registered_with_url("https://example.com/x"),
        "https://example.com/x"
    );
}

/// Suspicious query parameters are masked regardless of value length.
#[test]
fn suspicious_query_parameters_are_masked() {
    assert_eq!(
        mask_registered_with_url("https://example.com/x?api_key=abc&y=1"),
        "https://example.com/x?api_key=***&y=1"
    );
    assert_eq!(
        mask_registered_with_url("https://example.com/x?a=1&access_token=zzz"),
        "https://example.com/x?a=1&access_token=***"
    );
    assert_eq!(
        mask_registered_with_url("https://example.com/x?q=hello"),
        "https://example.com/x?q=hello"
    );
}

/// Registered-only masking leaves ordinary URL credentials/query parameters alone.
#[test]
fn registered_mask_skips_url_credentials() {
    let secret = "sk-registered-only-abcdefghijklmnopqrstuvwxyz";
    register(secret);
    assert_eq!(mask_registered(&format!("key={secret}")), "key=***");
    assert_eq!(
        mask_registered("https://u:p@example.com/x?token=abc&q=1"),
        "https://u:p@example.com/x?token=abc&q=1"
    );
    assert_eq!(
        mask_registered(&format!("https://example.com/x?token={secret}")),
        "https://example.com/x?token=***"
    );
}

/// Registered-only JSON masking preserves ordinary URL credentials in values and keys.
#[test]
fn registered_json_mask_preserves_url_credentials() {
    let secret = "sk-json-registered-only-abcdefghijklmnopqrstuvwxyz";
    register(secret);
    let mut value = serde_json::json!({
        "url": "https://u:p@example.com/x?token=t",
        "note": secret,
    });
    let mut object = serde_json::Map::new();
    object.insert(secret.to_string(), serde_json::json!(secret));
    let map = value.as_object_mut().unwrap();
    map.extend(object);
    mask_registered_json(&mut value);
    let text = value.to_string();
    assert!(!text.contains(secret), "{text}");
    assert!(text.contains("u:p@"), "{text}");
    assert!(text.contains("token=t"), "{text}");
}

/// Masking walks nested JSON so app-log fields are covered too.
#[test]
fn masks_nested_json_values() {
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    register(secret);
    let mut value = serde_json::json!({
        "url": "https://u:p@example.com/x?token=t",
        "items": [secret, 3],
        "nested": { "note": secret },
    });
    mask_registered_with_url_json(&mut value);
    let text = value.to_string();
    assert!(!text.contains(secret), "{text}");
    assert!(!text.contains("u:p@"), "{text}");
    assert!(!text.contains("token=t"), "{text}");

    let mut object = serde_json::Map::new();
    object.insert(secret.to_string(), serde_json::json!(secret));
    let mut keyed = serde_json::Value::Object(object);
    mask_registered_with_url_json(&mut keyed);
    let keyed_text = keyed.to_string();
    assert!(!keyed_text.contains(secret), "{keyed_text}");
}

#[test]
fn detects_url_userinfo() {
    assert!(url_has_userinfo("https://user:pass@example.com"));
    assert!(url_has_userinfo("https://user@example.com"));
    assert!(!url_has_userinfo("https://example.com/v1?x=1"));
    assert!(!url_has_userinfo("not a url"));
}
