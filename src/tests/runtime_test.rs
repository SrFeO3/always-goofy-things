use clap::Parser;

use super::*;
use crate::grant::Mask;

#[test]
fn from_config_copies_masks() {
    let config = Config::try_parse_from([
        "agt",
        "--unsafe-grant-file",
        "Rw-",
        "--unsafe-grant-net",
        "R--",
        "--unsafe-grant-kb",
        "RW-",
        "--unsafe-grant-bash",
        "r-X",
    ])
    .expect("parse");

    let policy = Policy::from_config(&config);
    assert_eq!(policy.file, Mask::parse("Rw-").unwrap());
    assert_eq!(policy.net, Mask::parse("R--").unwrap());
    assert_eq!(policy.kb, Mask::parse("RW-").unwrap());
    assert_eq!(policy.bash, Mask::parse("r-X").unwrap());
    assert_eq!(policy.git, Mask::parse("r--").unwrap());
}

#[test]
fn defaults_are_confirm_first() {
    let policy = Policy::default();
    assert_eq!(policy.file.to_string(), "rwx");
    assert_eq!(policy.net.to_string(), "r--");
    assert_eq!(policy.data.to_string(), "r--");
    assert_eq!(policy.kb.to_string(), "rw-");
    assert_eq!(policy.python.to_string(), "-wx");
    assert_eq!(policy.git.to_string(), "r--");
    assert_eq!(policy.bash.to_string(), "rwx");
}
