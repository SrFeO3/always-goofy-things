use super::*;

#[test]
fn parses_levels() {
    let mask = Mask::parse("rwxn").unwrap();
    assert_eq!(mask.state(Class::Read), Level::Ask);
    assert_eq!(mask.state(Class::Write), Level::Ask);
    assert_eq!(mask.state(Class::Exec), Level::Ask);
    assert_eq!(mask.state(Class::Network), Level::Ask);

    let mask = Mask::parse("Rw-n").unwrap();
    assert_eq!(mask.state(Class::Read), Level::Auto);
    assert_eq!(mask.state(Class::Write), Level::Ask);
    assert_eq!(mask.state(Class::Exec), Level::Deny);
    assert_eq!(mask.state(Class::Network), Level::Ask);
}

#[test]
fn letters_are_order_free_and_dashes_are_optional() {
    let canonical = Mask::parse("rwx-").unwrap();
    assert_eq!(Mask::parse("rwx").unwrap(), canonical);
    assert_eq!(Mask::parse("xwr").unwrap(), canonical);
    assert_eq!(Mask::parse("r-w-x-").unwrap(), canonical);
    assert_eq!(Mask::parse("n").unwrap(), Mask::parse("---n").unwrap());
    assert_eq!(Mask::parse("-").unwrap(), Mask::parse("----").unwrap());
}

#[test]
fn rejects_bad_masks() {
    assert!(Mask::parse("").is_err());
    assert!(Mask::parse("rws").is_err());
    assert!(Mask::parse("rr").is_err());
    assert!(Mask::parse("rR-").is_err());
    assert!(Mask::parse("nN").is_err());
}

#[test]
fn display_round_trips() {
    for text in [
        "----", "rwx-", "Rw--", "RWX-", "r-x-", "-W--", "---n", "---N",
    ] {
        assert_eq!(Mask::parse(text).unwrap().to_string(), text);
    }
}

#[test]
fn grant_text_renders_none_when_nothing_is_allowed() {
    assert_eq!(Mask::parse("----").unwrap().grant_text(), "(none)");
    assert_eq!(Mask::parse("--x-").unwrap().grant_text(), "--x-");
    assert_eq!(Mask::parse("rwx-").unwrap().grant_text(), "rwx-");
}

#[test]
fn decide_rules() {
    let mask = Mask::parse("Rw--").unwrap();
    assert_eq!(decide(mask, &[Class::Read]), Level::Auto);
    assert_eq!(decide(mask, &[Class::Write]), Level::Ask);
    assert_eq!(decide(mask, &[Class::Read, Class::Write]), Level::Ask);
    assert_eq!(decide(mask, &[Class::Exec]), Level::Deny);
    assert_eq!(decide(mask, &[Class::Read, Class::Exec]), Level::Deny);
    assert_eq!(decide(mask, &[Class::Network]), Level::Deny);
}

#[test]
fn auto_classes_lists_automatic_bits() {
    let mask = Mask::parse("RW--").unwrap();
    assert_eq!(mask.auto_classes(), vec![Class::Read, Class::Write]);
    assert_eq!(
        Mask::parse("--N-").unwrap().auto_classes(),
        vec![Class::Network]
    );
    assert!(Mask::parse("rwx-").unwrap().auto_classes().is_empty());
}

#[test]
fn validate_grant_rejects_letters_a_family_does_not_use() {
    assert!(validate_grant("file", Mask::parse("rwx-").unwrap()).is_ok());
    assert!(validate_grant("net", Mask::parse("n").unwrap()).is_ok());
    assert!(validate_grant("data", Mask::parse("r").unwrap()).is_ok());
    assert!(validate_grant("kb", Mask::parse("rw").unwrap()).is_ok());
    assert!(validate_grant("python", Mask::parse("rwx").unwrap()).is_ok());
    assert!(validate_grant("git", Mask::parse("rw").unwrap()).is_ok());
    assert!(validate_grant("bash", Mask::parse("x").unwrap()).is_ok());
    assert!(validate_grant("dev", Mask::parse("x").unwrap()).is_ok());
    assert!(validate_grant("fs_delete", Mask::parse("w").unwrap()).is_ok());

    assert_eq!(
        validate_grant("bash", Mask::parse("r").unwrap()).unwrap_err(),
        "the 'bash' grant uses only 'x'; 'r' is not allowed"
    );
    assert_eq!(
        validate_grant("file", Mask::parse("n").unwrap()).unwrap_err(),
        "the 'file' grant uses only 'r', 'w', 'x'; 'n' is not allowed"
    );
    assert!(validate_grant("net", Mask::parse("r").unwrap()).is_err());
    assert!(validate_grant("python", Mask::parse("rwxn").unwrap()).is_err());
    assert!(validate_grant("dev", Mask::parse("w").unwrap()).is_err());
    assert_eq!(
        validate_grant("fs_delete", Mask::parse("r").unwrap()).unwrap_err(),
        "the 'fs_delete' grant uses only 'w'; 'r' is not allowed"
    );
}
