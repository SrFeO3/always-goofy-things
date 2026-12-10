use super::classify_command;
use crate::grant::Class;

#[test]
fn read_commands() {
    assert_eq!(classify_command("ls -la"), Class::Read);
    assert_eq!(classify_command("cat README.md"), Class::Read);
    assert_eq!(classify_command("git status"), Class::Read);
    assert_eq!(classify_command("git log --oneline"), Class::Read);
    assert_eq!(classify_command("sed 's/a/b/' file"), Class::Read);
}

#[test]
fn write_commands() {
    assert_eq!(classify_command("rm -rf target"), Class::Write);
    assert_eq!(classify_command("echo x > out.txt"), Class::Write);
    assert_eq!(classify_command("sed -i 's/a/b/' file"), Class::Write);
    assert_eq!(classify_command("git checkout main"), Class::Write);
}

#[test]
fn exec_commands() {
    assert_eq!(classify_command("cargo build"), Class::Exec);
    assert_eq!(classify_command("./run.sh"), Class::Exec);
    assert_eq!(classify_command("python3 tool.py"), Class::Exec);
}

#[test]
fn dev_null_redirect_is_not_a_write() {
    assert_eq!(classify_command("cargo test > /dev/null"), Class::Exec);
    assert_eq!(classify_command("ls 2>&1"), Class::Read);
}

#[test]
fn leading_assignments_are_skipped() {
    assert_eq!(classify_command("RUST_LOG=debug ls"), Class::Read);
}

#[test]
fn absolute_paths_use_the_binary_name() {
    assert_eq!(classify_command("/bin/ls"), Class::Read);
}
