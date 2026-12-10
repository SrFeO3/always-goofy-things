use std::path::PathBuf;

use super::*;

/// The layout is a pure function of the roots: every accessor appends a
/// fixed, documented component.
#[test]
fn layout_is_composed_from_the_roots() {
    let paths = Paths {
        config_dir: PathBuf::from("/cfg"),
        data_dir: PathBuf::from("/data"),
        state_dir: PathBuf::from("/state"),
    };

    assert_eq!(paths.config_file(), PathBuf::from("/cfg/config.toml"));
    assert_eq!(paths.sessions_dir(), PathBuf::from("/state/sessions"));
    assert_eq!(paths.stats_dir(), PathBuf::from("/state/stats"));
    assert_eq!(paths.archives_dir(), PathBuf::from("/state/archives"));
    assert_eq!(paths.logs_dir(), PathBuf::from("/state/logs"));
    assert_eq!(paths.kb_root(), PathBuf::from("/data/kb"));
}

/// `--no-config` is described as disabled; a real path is shown verbatim.
#[test]
fn config_file_description() {
    assert_eq!(describe_config_file(None), "(disabled)");
    assert_eq!(
        describe_config_file(Some(std::path::Path::new("/cfg/config.toml"))),
        "/cfg/config.toml"
    );
}

/// Every root resolves to an absolute path.
#[test]
fn resolved_roots_are_absolute() {
    let paths = get().expect("paths resolve");
    for root in [&paths.config_dir, &paths.data_dir, &paths.state_dir] {
        assert!(root.is_absolute(), "{} must be absolute", root.display());
    }
}
