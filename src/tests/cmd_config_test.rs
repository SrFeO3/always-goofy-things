use clap::Parser;

use super::*;
use crate::grant::Mask;

/// The runtime policy is process-global; tests that reset it must not run
/// concurrently with tests that read it.
static POLICY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn save_applies_non_settings_keys_at_runtime() {
    let _guard = POLICY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = Config::try_parse_from(["agt"]).expect("parse");
    let mut settings = Settings::from_config(&config);
    crate::runtime::init(crate::runtime::Policy::from_config(&config));

    let dir = std::env::temp_dir().join(format!("agt-save-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("config.toml");
    let mut store = crate::config::Store::open(Some(path.clone()), false).expect("store");
    let origins = std::collections::BTreeMap::new();
    let mut ctx = ConfigCtx {
        store: &mut store,
        config: &mut config,
        origins: &origins,
        #[cfg(feature = "kb")]
        kb_ctx: None,
    };

    save_config("limits.max-reasoning-turns 40", &mut settings, &mut ctx).expect("save");
    assert_eq!(ctx.config.max_reasoning_turns, 40);
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("max-reasoning-turns = 40"), "{text}");

    unset_config("limits.max-reasoning-turns", &mut settings, &mut ctx).expect("unset");
    assert_eq!(ctx.config.max_reasoning_turns, 30);

    crate::runtime::init(crate::runtime::Policy::default());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/config <family> <mask>` changes the policy for the running process only.
#[test]
fn masks_change_at_runtime() {
    let _guard = POLICY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let config = Config::try_parse_from(["agt"]).expect("parse");
    let mut settings = Settings::from_config(&config);
    crate::runtime::init(crate::runtime::Policy::from_config(&config));

    apply_runtime("kb Rw--", &mut settings).expect("kb mask");
    assert_eq!(crate::runtime::get().kb, Mask::parse("Rw--").unwrap());

    apply_runtime("file Rw--", &mut settings).expect("file mask");
    assert_eq!(crate::runtime::get().file, Mask::parse("Rw--").unwrap());

    apply_runtime("fs-delete W--", &mut settings).expect("fs_delete mask");
    assert_eq!(crate::runtime::get().fs_delete, Mask::parse("W--").unwrap());
    apply_runtime("fs_delete w", &mut settings).expect("fs_delete alias");
    assert_eq!(crate::runtime::get().fs_delete, Mask::parse("w").unwrap());

    apply_runtime("net N", &mut settings).expect("net mask");
    assert_eq!(crate::runtime::get().net, Mask::parse("N").unwrap());

    apply_runtime("python -WX-", &mut settings).expect("python mask");
    assert_eq!(crate::runtime::get().python, Mask::parse("-WX-").unwrap());

    apply_runtime("net r", &mut settings).expect_err("letter net does not use");
    apply_runtime("fs-delete r", &mut settings).expect_err("letter fs_delete does not use");
    apply_runtime("file nope", &mut settings).expect_err("bad mask");
    apply_runtime("nonsense rwx", &mut settings).expect_err("unknown key");

    crate::runtime::init(crate::runtime::Policy::default());
}
