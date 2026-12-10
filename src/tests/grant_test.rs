use super::*;

#[test]
fn parses_levels() {
    let mask = Mask::parse("rwx").unwrap();
    assert_eq!(mask.state(Class::Read), Level::Ask);
    assert_eq!(mask.state(Class::Write), Level::Ask);
    assert_eq!(mask.state(Class::Exec), Level::Ask);

    let mask = Mask::parse("Rw-").unwrap();
    assert_eq!(mask.state(Class::Read), Level::Auto);
    assert_eq!(mask.state(Class::Write), Level::Ask);
    assert_eq!(mask.state(Class::Exec), Level::Deny);
}

#[test]
fn rejects_bad_masks() {
    assert!(Mask::parse("").is_err());
    assert!(Mask::parse("rw").is_err());
    assert!(Mask::parse("rwxx").is_err());
    assert!(Mask::parse("rws").is_err());
    assert!(Mask::parse("wrx").is_err());
    assert!(Mask::parse("rR-").is_err());
}

#[test]
fn display_round_trips() {
    for text in ["---", "rwx", "Rw-", "RWX", "r-x", "-W-"] {
        assert_eq!(Mask::parse(text).unwrap().to_string(), text);
    }
}

#[test]
fn decide_rules() {
    let mask = Mask::parse("Rw-").unwrap();
    assert_eq!(decide(mask, &[Class::Read]), Level::Auto);
    assert_eq!(decide(mask, &[Class::Write]), Level::Ask);
    assert_eq!(decide(mask, &[Class::Read, Class::Write]), Level::Ask);
    assert_eq!(decide(mask, &[Class::Exec]), Level::Deny);
    assert_eq!(decide(mask, &[Class::Read, Class::Exec]), Level::Deny);
}

#[test]
fn auto_classes_lists_automatic_bits() {
    let mask = Mask::parse("RW-").unwrap();
    assert_eq!(mask.auto_classes(), vec![Class::Read, Class::Write]);
    assert!(Mask::parse("rwx").unwrap().auto_classes().is_empty());
}
