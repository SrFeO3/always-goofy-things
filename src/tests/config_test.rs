use std::path::PathBuf;

use clap::CommandFactory;

use super::*;
use crate::startup::Config;

fn temp_dir() -> PathBuf {
    std::env::temp_dir().join(format!("agt-config-test-{}", uuid::Uuid::new_v4()))
}

fn write_config(text: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("config.toml");
    std::fs::write(&path, text).expect("write config");
    (dir, path)
}

#[test]
fn file_values_fill_built_in_defaults() {
    let (dir, path) = write_config(
        "schema_version = 1\n[llm]\nmodel = \"from-config\"\n[ui]\nverbose-level = 3\n",
    );
    let store = Store::open(Some(path), true).expect("open");
    let mut config = defaults().expect("defaults");
    let applied = apply_all(&mut config, &store).expect("apply");

    assert_eq!(config.llm_model, "from-config");
    assert_eq!(config.verbose_level, 3);
    assert!(applied.contains(&"llm_model"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_values_are_not_overridden_by_the_file() {
    let matches = Config::command()
        .try_get_matches_from(["agt", "-m", "cli-model"])
        .expect("parse");
    assert!(!should_apply(&matches, "llm_model"));
}

#[test]
fn unknown_schema_version_is_rejected() {
    let (dir, path) = write_config("schema_version = 2\n");
    let err = Store::open(Some(path), true).expect_err("must fail");
    assert!(err.to_string().contains("schema_version"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secrets_and_dangerous_options_are_rejected() {
    for text in [
        "[llm]\napi-key = \"x\"\n",
        "[db]\nauth-key = \"x\"\n",
        "unsafe-reflex = true\n",
        "[kb]\nauto-confirm = \"rw\"\n",
        "grant-kb = \"RW-\"\n",
        "grant-file = \"RWX\"\n",
        "grant-fs-delete = \"W--\"\n",
        "grant-net = \"R--\"\n",
        "[autonomy]\nfile = \"RWX\"\n",
    ] {
        let (dir, path) = write_config(text);
        let err = Store::open(Some(path), true).expect_err("must fail");
        assert!(err.to_string().contains("[CONFIG_ERROR]"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn url_credentials_are_rejected() {
    let (dir, path) = write_config("[llm]\nurl = \"https://user:pass@example.com/v1\"\n");
    let err = Store::open(Some(path), true).expect_err("must fail");
    assert!(err.to_string().contains("credentials"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_and_unset_round_trip() {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("config.toml");
    let mut store = Store::open(Some(path.clone()), false).expect("open missing");

    store.save("ui.verbose-level", "3").expect("save int");
    store.save("llm.model", "m1").expect("save string");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("[ui]"), "{text}");
    assert!(text.contains("verbose-level = 3"), "{text}");
    assert!(text.contains("model = \"m1\""), "{text}");

    store.unset("ui.verbose-level").expect("unset");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(!text.contains("verbose-level"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_values_are_rejected_before_writing() {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("config.toml");
    let mut store = Store::open(Some(path.clone()), false).expect("open");

    assert!(store.save("ui.pretty-level", "9").is_err());
    assert!(store.save("llm.provider", "not-a-provider").is_err());
    assert!(store.save("llm.api-key", "secret").is_err());
    assert!(!path.exists(), "no file may be created by a failed save");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disabled_store_refuses_writes() {
    let mut store = Store::open(None, false).expect("disabled");
    assert!(store.path.is_none());
    assert!(store.save("ui.verbose-level", "2").is_err());
}

#[test]
fn dev_profiles_are_validated_when_selected() {
    let (dir, path) = write_config("[dev_commands.ci]\nbuild = [\"cargo\", \"build\"]\n");
    let store = Store::open(Some(path), true).expect("open");
    assert!(validate_dev_profile(&store, "ci").is_ok());
    assert!(validate_dev_profile(&store, "rust").is_ok());
    let err = validate_dev_profile(&store, "nope").expect_err("unknown profile");
    assert!(err.to_string().contains("[DEV_CONFIG_ERROR]"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);

    // `{target}` must be a whole argv element and appear at most once.
    let (dir, path) = write_config("[dev_commands.ci]\nbuild = [\"echo\", \"x{target}\"]\n");
    let store = Store::open(Some(path), true).expect("open");
    assert!(validate_dev_profile(&store, "ci").is_err());
    let _ = std::fs::remove_dir_all(&dir);

    let (dir, path) = write_config("[dev_commands.ci]\nbuild = [\"{target}\", \"{target}\"]\n");
    let store = Store::open(Some(path), true).expect("open");
    assert!(validate_dev_profile(&store, "ci").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn aliases_map_to_toml_paths() {
    assert_eq!(canonical_key("v"), "ui.verbose-level");
    assert_eq!(canonical_key("pretty_level"), "ui.pretty-level");
    assert_eq!(canonical_key("LIMITS.LLM-RPM"), "limits.llm-rpm");
    assert!(is_configurable("llm.model"));
    assert!(!is_configurable("unsafe-reflex"));
}
