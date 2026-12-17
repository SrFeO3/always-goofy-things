use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::*;

fn temp_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "agt_path_policy_{}_{}_{}",
        name,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&base).unwrap();
    fs::canonicalize(&base).unwrap()
}

#[test]
fn private_roots_cover_config_data_and_state() {
    let base = temp_dir("private_roots");
    let paths = crate::app_dirs::Paths {
        config_dir: base.join("config"),
        data_dir: base.join("data"),
        state_dir: base.join("state"),
    };
    fs::create_dir_all(&paths.state_dir).unwrap();
    let roots = private_roots_from(&paths);

    assert!(is_path_under_roots(
        &paths.state_dir.join("logs").join("agent.jsonl"),
        &roots
    ));
    assert!(!is_path_under_roots(&base.join("src"), &roots));
    assert!(workspace_contains_roots(&base, &roots));
    assert!(!workspace_contains_roots(&base.join("project"), &roots));

    fs::remove_dir_all(&base).ok();
}

#[test]
fn policy_rejects_private_paths_and_accepts_siblings() {
    let root = temp_dir("policy");
    let data = root.join("data");
    fs::create_dir_all(data.join("kb")).unwrap();
    let policy = PathPolicy::with_private_roots(&root, vec![fs::canonicalize(&data).unwrap()]);

    let err = policy
        .resolve_user("data/kb/db.sqlite")
        .unwrap_err()
        .to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
    assert!(policy.resolve_user("data").is_err());
    assert!(policy.resolve_read("data").is_err());
    assert!(policy.resolve_user("public.txt").is_ok());

    assert!(policy.excludes_abs(&data.join("kb").join("db.sqlite")));
    assert!(!policy.excludes_abs(&root.join("data2").join("file")));
    assert!(policy.excludes_user_relative(Path::new("data/kb")));
    assert!(policy.excludes_user_relative(Path::new("data")));
    assert!(!policy.excludes_user_relative(Path::new("data2")));
    assert!(policy.excludes_user_relative(Path::new(".git/config")));
    assert!(policy.excludes_user_relative(Path::new("../data/kb")));
    assert!(policy.excludes_user_relative(Path::new("/data/kb")));

    fs::remove_dir_all(&root).ok();
}

#[test]
fn user_paths_reject_git_but_reads_allow_it() {
    let root = temp_dir("git");
    fs::create_dir_all(root.join(".git")).unwrap();
    let policy = PathPolicy::with_private_roots(&root, Vec::new());

    let err = policy.resolve_user(".git/config").unwrap_err().to_string();
    assert!(err.contains("Path must not be under .git"), "{err}");
    assert!(policy.resolve_user_no_follow(".git/config").is_err());
    assert!(policy.resolve_read(".git/config").is_ok());

    fs::remove_dir_all(&root).ok();
}

#[cfg(unix)]
#[test]
fn user_paths_reject_git_through_symlinks() {
    use std::os::unix::fs::symlink;

    let root = temp_dir("git-symlink");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git/secret"), "x").unwrap();
    let link = root.join("link");
    symlink(root.join(".git/secret"), &link).unwrap();
    let dir_link = root.join("linkdir");
    symlink(root.join(".git"), &dir_link).unwrap();
    let policy = PathPolicy::with_private_roots(&root, Vec::new());

    assert!(policy.resolve_user("link").is_err());
    // The final link itself can be staged with no-follow, but an intermediate
    // link into `.git` is still rejected.
    assert!(policy.resolve_user_no_follow("link").is_ok());
    assert!(policy.resolve_user_no_follow("linkdir/secret").is_err());

    fs::remove_dir_all(&root).ok();
}
