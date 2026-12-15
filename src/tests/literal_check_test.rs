use super::*;

#[test]
fn rejects_shell_metacharacters() {
    for command in [
        "ls; rm",
        "a | b",
        "a && b",
        "echo $HOME",
        "x > y",
        "`id`",
        "a\nb",
    ] {
        assert!(has_shell_metachar(command), "{command:?}");
    }
    assert!(!has_shell_metachar("ls -la src"));
    assert!(!has_shell_metachar("git status --short"));
}

#[test]
fn detects_env_assignments() {
    assert!(has_env_assignment("FOO=1 ls"));
    assert!(has_env_assignment("PATH=/tmp ls"));
    assert!(has_env_assignment("_A=1"));
    assert!(!has_env_assignment("ls -la"));
    assert!(!has_env_assignment("=1"));
    assert!(!has_env_assignment("2FOO=1"));
}

#[test]
fn detects_interactive_commands() {
    for command in ["vim foo", "less README.md", "top -d 1"] {
        assert!(is_interactive_command(command), "{command:?}");
    }
    assert!(!is_interactive_command("ls"));
    assert!(!is_interactive_command("vimdiff a b"));
    // The program is compared literally: a path does not match.
    assert!(!is_interactive_command("/usr/bin/vim foo"));
}

#[test]
fn command_matches_prefix_boundaries() {
    assert!(command_matches("ls", "ls"));
    assert!(command_matches("ls -la", "ls"));
    assert!(command_matches("ls\t-la", "ls"));
    assert!(command_matches("ls -la", "^ls"));
    assert!(!command_matches("lsof", "ls"));
    assert!(!command_matches(" echo ls", "ls"));
    assert!(!command_matches("ls-extra", "ls"));
}

#[test]
fn command_matches_dollar_end_anchor() {
    assert!(command_matches("cargo test", "cargo test$"));
    assert!(command_matches("cargo test   ", "cargo test$"));
    assert!(command_matches("cargo test", "^cargo test$"));
    assert!(!command_matches("cargo test --all", "cargo test$"));
    assert!(!command_matches("cargo testx", "cargo test$"));
}

#[test]
fn is_allowed_command_checks_every_pattern() {
    let allowlist: &[&str] = &["^git status$", "^git log", "^ls"];
    assert!(is_allowed_command("git status", allowlist));
    assert!(is_allowed_command("git log --oneline", allowlist));
    assert!(is_allowed_command("ls -la", allowlist));
    assert!(!is_allowed_command("git status --short", allowlist));
    assert!(!is_allowed_command("git push", allowlist));
    assert!(!is_allowed_command("lsof", allowlist));
    assert!(!is_allowed_command("ls", &[]));
}

#[test]
fn detects_absolute_path_tokens() {
    assert!(has_absolute_path_token("/etc/passwd"));
    assert!(has_absolute_path_token("cat /etc/passwd"));
    assert!(has_absolute_path_token("FOO=/tmp"));
    assert!(!has_absolute_path_token("cat src/main.rs"));
    assert!(!has_absolute_path_token("./run.sh"));
    assert!(!has_absolute_path_token("echo http://example.com/a"));
}

#[test]
fn detects_traversal_tokens() {
    assert!(has_traversal_token("cat .."));
    assert!(has_traversal_token("cat ../secret"));
    assert!(has_traversal_token("cat a/../b"));
    assert!(has_traversal_token("cat a/.."));
    assert!(has_traversal_token("FOO=.."));
    assert!(!has_traversal_token("cat a..b"));
    assert!(!has_traversal_token("cat ..."));
    assert!(!has_traversal_token("cat ./a"));
    assert!(!has_traversal_token("cat .hidden"));
}

#[test]
fn check_relative_path_accepts_contained_paths() {
    assert_eq!(check_relative_path("src/main.rs"), Ok(()));
    assert_eq!(check_relative_path("./src"), Ok(()));
    assert_eq!(check_relative_path("a/../b"), Ok(()));
    assert_eq!(check_relative_path("."), Ok(()));
}

#[test]
fn check_relative_path_rejects_absolute_and_escapes() {
    assert_eq!(
        check_relative_path("/etc/passwd"),
        Err(PathViolation::Absolute)
    );
    assert_eq!(check_relative_path(".."), Err(PathViolation::Traversal));
    assert_eq!(check_relative_path("../a"), Err(PathViolation::Traversal));
    assert_eq!(
        check_relative_path("a/../../b"),
        Err(PathViolation::Traversal)
    );
}
