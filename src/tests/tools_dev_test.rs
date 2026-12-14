use serde_json::{Value, json};

use super::*;

fn action(name: &str, argv: &[&str]) -> DevAction {
    DevAction::new(name.to_string(), strs(argv))
}

/// Write a config file with `body` and open it as a `Store`.
fn store_with(name: &str, body: &str) -> (std::path::PathBuf, crate::config::Store) {
    let mut dir = std::path::PathBuf::from("./tmp");
    std::fs::create_dir_all(&dir).ok();
    dir.push(format!(
        "agt_dev_{}_{}",
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, body).unwrap();
    let store = crate::config::Store::open(Some(path.clone()), true).expect("open");
    (dir, store)
}

fn grant(profile: &str, mask: &str) -> crate::startup::DevGrant {
    crate::startup::DevGrant {
        profile: profile.to_string(),
        mask: Mask::parse(mask).unwrap(),
    }
}

#[test]
fn tool_definition_lists_granted_actions() {
    // This is the only test that registers the global profiles; later calls are
    // ignored by design, so nothing else may rely on the empty state.
    set_profiles(vec![DevProfile {
        name: "rust".to_string(),
        mask: Mask::parse("r-X").unwrap(),
        actions: preset("rust").unwrap(),
    }]);

    let def = tool_definition().expect("definition");
    assert_eq!(def["function"]["name"], "execute_dev_command");
    let names = def["function"]["parameters"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap();
    assert!(names.iter().any(|name| name == "test_target"));
    let description = def["function"]["description"].as_str().unwrap();
    assert!(description.contains("test_target(target)"));

    assert!(enabled());
    assert_eq!(
        decision("test"),
        Some((Mask::parse("r-X").unwrap(), Level::Auto))
    );
    assert_eq!(decision("missing"), None);
}

#[test]
fn presets_define_wellformed_actions() {
    for name in BUILTIN_PROFILES {
        let actions = preset(name).expect("preset");
        assert!(!actions.is_empty(), "{name}");
        for action in &actions {
            assert!(!action.argv.is_empty(), "{name}.{}", action.name);
            assert!(action.argv.len() <= 64);
            assert!(
                action
                    .argv
                    .iter()
                    .all(|arg| !arg.is_empty() && arg.len() <= 256)
            );
            assert_eq!(
                action.argv.iter().filter(|arg| *arg == "{target}").count(),
                usize::from(action.has_target)
            );
        }
    }
    assert!(preset("nope").is_none());
}

#[test]
fn preset_target_is_a_whole_element() {
    let rust = preset("rust").unwrap();
    let plain = rust.iter().find(|action| action.name == "test").unwrap();
    assert!(!plain.has_target);
    assert_eq!(plain.resolved(None), strs(&["cargo", "test"]));

    let targeted = rust
        .iter()
        .find(|action| action.name == "test_target")
        .unwrap();
    assert!(targeted.has_target);
    assert_eq!(
        targeted.resolved(Some("tests::foo")),
        strs(&["cargo", "test", "tests::foo"])
    );
}

#[test]
fn selected_profiles_must_have_distinct_actions() {
    let (dir, store) = store_with(
        "collision",
        "[dev_commands.alpha]\nbuild = [\"true\"]\n\n[dev_commands.beta]\nbuild = [\"false\"]\n",
    );
    let err = resolve(&store, &[grant("alpha", "rwx"), grant("beta", "rwx")])
        .expect_err("colliding actions");
    assert!(err.to_string().contains("[DEV_CONFIG_ERROR]"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn selected_profile_must_exist() {
    let (dir, store) = store_with("missing", "");
    let err = resolve(&store, &[grant("gamma", "rwx")]).expect_err("undefined profile");
    assert!(err.to_string().contains("[DEV_CONFIG_ERROR]"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn runs_fixed_argv_and_reports_exit() {
    let actions = vec![action("ok", &["true"]), action("fail", &["false"])];
    let out = execute_with(&actions, &json!({"action": "ok"}))
        .await
        .unwrap();
    assert_eq!(out["action"], "ok");
    assert_eq!(out["argv"], json!(["true"]));
    assert_eq!(out["exit_code"], 0);
    assert!(out["signal"].is_null());

    let out = execute_with(&actions, &json!({"action": "fail"}))
        .await
        .unwrap();
    assert_eq!(out["exit_code"], 1);
}

#[tokio::test]
async fn rejects_unknown_or_missing_action() {
    let actions = vec![action("ok", &["true"])];
    for args in [json!({"action": "nope"}), json!({}), json!({"action": 1})] {
        let err = execute_with(&actions, &args).await.unwrap_err();
        assert!(err.to_string().contains("[INVALID_ARGUMENTS]"), "{err}");
    }
}

#[tokio::test]
async fn target_is_required_and_injected_as_one_element() {
    let actions = vec![
        action("with_target", &["echo", "{target}"]),
        action("plain", &["true"]),
    ];
    let err = execute_with(&actions, &json!({"action": "with_target"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("requires 'target'"), "{err}");

    let err = execute_with(&actions, &json!({"action": "plain", "target": "x"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("takes no 'target'"), "{err}");

    let out = execute_with(
        &actions,
        &json!({"action": "with_target", "target": "hello"}),
    )
    .await
    .unwrap();
    assert_eq!(out["argv"], json!(["echo", "hello"]));
    assert_eq!(out["stdout"].as_str().unwrap().trim(), "hello");
}

#[tokio::test]
async fn target_rejects_options_escapes_and_charset() {
    let actions = vec![action("t", &["echo", "{target}"])];
    for target in ["", "-n", "/etc/passwd", "../x", "a/../b", "a b", "a;b"] {
        let err = execute_with(&actions, &json!({"action": "t", "target": target}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("[INVALID_ARGUMENTS]"),
            "{target}: {err}"
        );
    }
    // The rejected value is never echoed back.
    let err = execute_with(&actions, &json!({"action": "t", "target": "-n"}))
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("-n"), "{err}");
}

#[tokio::test]
async fn post_process_filters_one_stream() {
    let actions = vec![action(
        "both",
        &["sh", "-c", "printf 'a\\nb\\nc\\n'; printf 'oops\\n' >&2"],
    )];
    let out = execute_with(
        &actions,
        &json!({
            "action": "both",
            "post_process": {"tool": "text_inspect", "args": {"mode": "tail", "limit": 1}}
        }),
    )
    .await
    .unwrap();
    assert!(out.get("stdout").is_none());
    assert!(out["stdout_bytes"].is_u64());
    assert_eq!(out["post_process"]["tool"], "text_inspect");
    assert_eq!(out["post_process"]["stream"], "stdout");
    assert!(out["post_process"]["result"]["lines"].is_array());
    assert_eq!(out["stderr"], "oops\n");
}

#[tokio::test]
async fn post_process_grep_input_mode() {
    let actions = vec![action("lines", &["printf", "alpha\nbeta\nalphabet\n"])];
    let out = execute_with(
        &actions,
        &json!({
            "action": "lines",
            "post_process": {"tool": "search_text", "args": {"pattern": "^alpha"}}
        }),
    )
    .await
    .unwrap();
    let result: &Value = &out["post_process"]["result"];
    assert_eq!(result["total_matches"], 2);
    assert_eq!(result["matches"][0]["path"], "input");
    assert_eq!(result["matches"][0]["line"], 1);
}

#[tokio::test]
async fn post_process_errors_keep_the_command_result() {
    let actions = vec![action("lines", &["printf", "alpha\n"])];
    // A broken regex survives as post_process.error instead of failing the call.
    let out = execute_with(
        &actions,
        &json!({
            "action": "lines",
            "post_process": {"tool": "search_text", "args": {"pattern": "("}}
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["exit_code"], 0);
    assert!(out["post_process"]["error"].is_string());
}

#[tokio::test]
async fn post_process_structure_is_validated_before_running() {
    let actions = vec![action("ok", &["true"])];
    let invalid = [
        json!({"action": "ok", "post_process": {"tool": "nope"}}),
        json!({"action": "ok", "post_process": {"tool": "text_inspect"}}),
        json!({"action": "ok", "post_process": {"tool": "text_inspect", "args": {"mode": null}}}),
        json!({"action": "ok", "post_process": {"tool": "search_text", "args": {"pattern": null}}}),
        json!({"action": "ok", "post_process": {"tool": "text_inspect", "stream": "x", "args": {"mode": "tail"}}}),
        json!({"action": "ok", "post_process": {"tool": "text_inspect", "args": "tail"}}),
        json!({"action": "ok", "post_process": {"tool": "text_inspect", "args": {"mode": "tail", "path": "x"}}}),
        json!({"action": "ok", "post_process": {"tool": "search_text", "args": {"pattern": "x", "include": ["*.rs"]}}}),
        json!({"action": "ok", "post_process": {"tool": "json_query", "args": {"query": ".a", "input": "{}"}}}),
    ];
    for args in invalid {
        let err = execute_with(&actions, &args).await.unwrap_err();
        assert!(
            err.to_string().contains("[INVALID_ARGUMENTS]"),
            "{args}: {err}"
        );
    }
}
