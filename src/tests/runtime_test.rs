use clap::Parser;

use super::*;
use crate::grant::Mask;

#[test]
fn from_config_copies_masks() {
    let config = Config::try_parse_from([
        "agt",
        "--unsafe-grant-file",
        "Rw--",
        "--unsafe-grant-fs-delete",
        "W",
        "--unsafe-grant-net",
        "N",
        "--unsafe-grant-kb",
        "RW--",
        "--unsafe-grant-bash",
        "X",
    ])
    .expect("parse");

    let policy = Policy::from_config(&config);
    assert_eq!(policy.file, Mask::parse("Rw--").unwrap());
    assert_eq!(policy.fs_delete, Mask::parse("W").unwrap());
    assert_eq!(policy.net, Mask::parse("N").unwrap());
    assert_eq!(policy.kb, Mask::parse("RW--").unwrap());
    assert_eq!(policy.bash, Mask::parse("X").unwrap());
    assert_eq!(policy.git, Mask::parse("r---").unwrap());
}

#[test]
fn leading_hyphen_masks_are_accepted() {
    let config = Config::try_parse_from([
        "agt",
        "--unsafe-grant-net",
        "---N",
        "--unsafe-grant-bash",
        "--X-",
    ])
    .expect("parse");
    let policy = Policy::from_config(&config);
    assert_eq!(policy.net, Mask::parse("N").unwrap());
    assert_eq!(policy.bash, Mask::parse("X").unwrap());
}

#[test]
fn defaults_are_confirm_first() {
    let policy = Policy::default();
    assert_eq!(policy.file.to_string(), "rwx-");
    assert_eq!(policy.fs_delete.to_string(), "----");
    assert_eq!(policy.net.to_string(), "---n");
    assert_eq!(policy.data.to_string(), "r---");
    assert_eq!(policy.kb.to_string(), "rw--");
    assert_eq!(policy.python.to_string(), "rwx-");
    assert_eq!(policy.git.to_string(), "r---");
    assert_eq!(policy.bash.to_string(), "----");
}
