use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::execute;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl TempRepo {
    fn path(&self) -> &Path {
        &self.path
    }
}

fn git(repo: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}

fn git_ok(repo: &Path, args: &[&str]) {
    let output = git(repo, args);
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(repo: &Path, path: &str, content: &str) {
    let full = repo.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

fn init_repo(name: &str) -> TempRepo {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "agt-git-test-{}-{}-{}",
        std::process::id(),
        id,
        name
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    let repo = TempRepo { path };
    git_ok(repo.path(), &["init", "-q"]);
    git_ok(repo.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git_ok(repo.path(), &["config", "user.email", "test@example.com"]);
    git_ok(repo.path(), &["config", "user.name", "Test User"]);
    repo
}

fn status(repo: &Path) -> Value {
    execute("repo_status", &json!({}), repo, 0).unwrap()
}

fn array<'a>(value: &'a Value, key: &str) -> &'a Vec<Value> {
    value.get(key).and_then(Value::as_array).unwrap()
}

fn has_path(list: &[Value], path: &str, status: Option<&str>) -> bool {
    list.iter().any(|entry| {
        entry.get("path").and_then(Value::as_str) == Some(path)
            && status
                .is_none_or(|status| entry.get("status").and_then(Value::as_str) == Some(status))
    })
}

#[test]
fn status_diff_log_show_and_branches() {
    let repo = init_repo("basic");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);

    write(repo.path(), "a.txt", "two\n");
    write(repo.path(), "b.txt", "new\n");
    write(repo.path(), "c.txt", "staged\n");
    git_ok(repo.path(), &["add", "c.txt"]);

    let status = status(repo.path());
    assert_eq!(status["detached"], false);
    assert_eq!(status["branch"], "main");
    assert!(has_path(array(&status, "unstaged"), "a.txt", Some("M")));
    assert!(has_path(array(&status, "untracked"), "b.txt", Some("?")));
    assert!(has_path(array(&status, "staged"), "c.txt", Some("A")));

    let diff = execute("repo_diff", &json!({}), repo.path(), 0).unwrap();
    let patch = diff["patch"].as_str().unwrap();
    assert!(patch.contains("-one"), "patch: {patch}");
    assert!(patch.contains("+two"), "patch: {patch}");
    assert!(has_path(array(&diff, "files"), "a.txt", Some("M")));

    let staged = execute("repo_diff", &json!({ "staged": true }), repo.path(), 0).unwrap();
    assert!(has_path(array(&staged, "files"), "c.txt", Some("A")));

    let log = execute("repo_log", &json!({ "limit": 5 }), repo.path(), 0).unwrap();
    let commits = array(&log, "commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["subject"], "initial");
    assert_eq!(commits[0]["sha"].as_str().unwrap().len(), 40);
    assert_eq!(commits[0]["short"].as_str().unwrap().len(), 7);

    let show = execute("repo_show", &json!({ "rev": "HEAD" }), repo.path(), 0).unwrap();
    assert_eq!(show["subject"], "initial");
    assert!(show["patch"].as_str().unwrap().contains("+one"));

    let branches = execute("repo_list_branches", &json!({}), repo.path(), 0).unwrap();
    assert_eq!(branches["current"], "main");
    let list = array(&branches, "branches");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "main");
    assert_eq!(list[0]["current"], true);
}

#[test]
fn empty_repository_is_a_normal_case() {
    let repo = init_repo("empty");
    let status = status(repo.path());
    assert_eq!(status["branch"], "main");
    assert!(status["head"].is_null());
    assert_eq!(status["detached"], false);
    assert!(array(&status, "staged").is_empty());

    let branches = execute("repo_list_branches", &json!({}), repo.path(), 0).unwrap();
    assert_eq!(branches["current"], "main");
    assert!(array(&branches, "branches").is_empty());

    let err = execute("repo_log", &json!({}), repo.path(), 0).unwrap_err();
    assert!(err.to_string().contains("[GIT_NO_HEAD]"), "{err}");

    let err = execute("repo_diff", &json!({ "rev": "HEAD" }), repo.path(), 0).unwrap_err();
    assert!(err.to_string().contains("[GIT_NO_HEAD]"), "{err}");

    write(repo.path(), "first.txt", "first\n");
    git_ok(repo.path(), &["add", "first.txt"]);
    let staged = execute("repo_diff", &json!({ "staged": true }), repo.path(), 0).unwrap();
    assert!(has_path(array(&staged, "files"), "first.txt", Some("A")));
}

#[test]
fn detached_head_is_reported() {
    let repo = init_repo("detached");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);
    git_ok(repo.path(), &["checkout", "-q", "--detach", "HEAD"]);

    let status = status(repo.path());
    assert_eq!(status["detached"], true);
    assert!(status["branch"].is_null());
    assert_eq!(status["head"].as_str().unwrap().len(), 40);

    let branches = execute("repo_list_branches", &json!({}), repo.path(), 0).unwrap();
    assert!(branches["current"].is_null());
    let list = array(&branches, "branches");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "main");
}

#[test]
fn conflict_is_separate_from_staged_and_unstaged() {
    let repo = init_repo("conflict");
    write(repo.path(), "a.txt", "base\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "base"]);

    git_ok(repo.path(), &["checkout", "-q", "-b", "side"]);
    write(repo.path(), "a.txt", "side\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "side"]);

    git_ok(repo.path(), &["checkout", "-q", "main"]);
    write(repo.path(), "a.txt", "main\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "main"]);
    let _ = git(repo.path(), &["merge", "side"]);

    let status = status(repo.path());
    assert!(has_path(array(&status, "conflicted"), "a.txt", Some("UU")));
    assert!(!has_path(array(&status, "staged"), "a.txt", None));
    assert!(!has_path(array(&status, "unstaged"), "a.txt", None));
}

#[test]
fn binary_changes_are_marked_binary() {
    let repo = init_repo("binary");
    fs::write(repo.path().join("bin.dat"), b"a\0b").unwrap();
    git_ok(repo.path(), &["add", "bin.dat"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "binary"]);
    fs::write(repo.path().join("bin.dat"), b"a\0c").unwrap();

    let diff = execute("repo_diff", &json!({}), repo.path(), 0).unwrap();
    let files = array(&diff, "files");
    let binary = files
        .iter()
        .find(|entry| entry.get("path").and_then(Value::as_str) == Some("bin.dat"))
        .unwrap();
    assert_eq!(binary["binary"], true);
    assert!(!diff["patch"].as_str().unwrap().contains("bin.dat"));
}

#[test]
fn git_paths_and_outside_paths_are_rejected() {
    let repo = init_repo("paths");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);

    let err = execute(
        "repo_log",
        &json!({ "path": ".git/config" }),
        repo.path(),
        0,
    )
    .unwrap_err();
    assert!(err.to_string().contains("[GIT_PATH_OUTSIDE]"), "{err}");

    let err = execute(
        "repo_diff",
        &json!({ "paths": ["../outside"] }),
        repo.path(),
        0,
    )
    .unwrap_err();
    assert!(err.to_string().contains("[GIT_PATH_OUTSIDE]"), "{err}");
}

#[test]
fn diff_modes_and_revision_ranges() {
    let repo = init_repo("ranges");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "one"]);
    write(repo.path(), "a.txt", "two\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "two"]);
    write(repo.path(), "a.txt", "three\n");

    let single = execute("repo_diff", &json!({ "rev": "HEAD~1" }), repo.path(), 0).unwrap();
    let patch = single["patch"].as_str().unwrap();
    assert!(patch.contains("-one"), "{patch}");
    assert!(patch.contains("+three"), "{patch}");

    let range = execute(
        "repo_diff",
        &json!({ "rev": "HEAD~1..HEAD" }),
        repo.path(),
        0,
    )
    .unwrap();
    let patch = range["patch"].as_str().unwrap();
    assert!(patch.contains("-one"), "{patch}");
    assert!(patch.contains("+two"), "{patch}");

    let stat = execute(
        "repo_diff",
        &json!({ "rev": "HEAD~1..HEAD", "mode": "stat" }),
        repo.path(),
        0,
    )
    .unwrap();
    let file = &array(&stat, "files")[0];
    assert_eq!(file["additions"], 1);
    assert_eq!(file["deletions"], 1);
    assert!(stat.get("patch").is_none());

    let name = execute(
        "repo_diff",
        &json!({ "rev": "HEAD~1..HEAD", "mode": "name" }),
        repo.path(),
        0,
    )
    .unwrap();
    assert!(name.get("patch").is_none());
    assert!(array(&name, "files")[0].get("additions").is_none());

    let log = execute(
        "repo_log",
        &json!({ "rev": "HEAD~1..HEAD" }),
        repo.path(),
        0,
    )
    .unwrap();
    assert_eq!(array(&log, "commits").len(), 1);
    assert_eq!(array(&log, "commits")[0]["subject"], "two");

    let truncated_log = execute("repo_log", &json!({ "limit": 1 }), repo.path(), 0).unwrap();
    assert_eq!(array(&truncated_log, "commits").len(), 1);
    assert_eq!(truncated_log["truncated"], true);

    let grep = execute("repo_log", &json!({ "grep": "one" }), repo.path(), 0).unwrap();
    assert_eq!(array(&grep, "commits").len(), 1);
    assert_eq!(array(&grep, "commits")[0]["subject"], "one");

    let path_log = execute("repo_log", &json!({ "path": "a.txt" }), repo.path(), 0).unwrap();
    assert_eq!(array(&path_log, "commits").len(), 2);

    // A single revision includes staged additions and unstaged edits.
    write(repo.path(), "new.txt", "new\n");
    git_ok(repo.path(), &["add", "new.txt"]);
    write(repo.path(), "a.txt", "four\n");
    let worktree = execute("repo_diff", &json!({ "rev": "HEAD" }), repo.path(), 0).unwrap();
    let files = array(&worktree, "files");
    assert!(has_path(files, "new.txt", Some("A")), "{files:?}");
    assert!(has_path(files, "a.txt", Some("M")), "{files:?}");
}

#[test]
fn log_all_searches_local_branches() {
    let repo = init_repo("all-branches");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "main-one"]);
    git_ok(repo.path(), &["checkout", "-q", "-b", "side"]);
    write(repo.path(), "side.txt", "side\n");
    git_ok(repo.path(), &["add", "side.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "side-one"]);

    let log = execute("repo_log", &json!({ "all": true }), repo.path(), 0).unwrap();
    let subjects: Vec<&str> = array(&log, "commits")
        .iter()
        .filter_map(|commit| commit["subject"].as_str())
        .collect();
    assert!(subjects.contains(&"main-one"), "{subjects:?}");
    assert!(subjects.contains(&"side-one"), "{subjects:?}");
}

#[test]
fn show_stat_path_and_merge() {
    let repo = init_repo("show");
    write(repo.path(), "a.txt", "one\n");
    write(repo.path(), "b.txt", "bee\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "base"]);

    git_ok(repo.path(), &["checkout", "-q", "-b", "side"]);
    write(repo.path(), "side.txt", "side\n");
    git_ok(repo.path(), &["add", "side.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "side"]);
    git_ok(repo.path(), &["checkout", "-q", "main"]);
    write(repo.path(), "main.txt", "main\n");
    git_ok(repo.path(), &["add", "main.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "main"]);
    git_ok(
        repo.path(),
        &["merge", "--no-ff", "-q", "-m", "merge", "side"],
    );

    let merge = execute("repo_show", &json!({ "rev": "HEAD" }), repo.path(), 0).unwrap();
    assert!(array(&merge, "files").is_empty());
    assert!(merge.get("patch").is_none());
    assert_eq!(merge["subject"], "merge");

    let stat = execute(
        "repo_show",
        &json!({ "rev": "HEAD~1", "mode": "stat" }),
        repo.path(),
        0,
    )
    .unwrap();
    assert!(stat.get("patch").is_none());
    assert!(
        array(&stat, "files")
            .iter()
            .any(|file| { file.get("path").and_then(Value::as_str) == Some("main.txt") })
    );

    let only_a = execute(
        "repo_show",
        &json!({ "rev": "HEAD~2", "path": "a.txt" }),
        repo.path(),
        0,
    )
    .unwrap();
    assert!(
        array(&only_a, "files")
            .iter()
            .all(|file| { file.get("path").and_then(Value::as_str) == Some("a.txt") })
    );
}

#[test]
fn upstream_and_ahead_behind_are_reported() {
    let repo = init_repo("upstream");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "one"]);
    git_ok(
        repo.path(),
        &[
            "config",
            "remote.origin.url",
            "https://example.com/repo.git",
        ],
    );
    git_ok(
        repo.path(),
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    git_ok(repo.path(), &["config", "branch.main.remote", "origin"]);
    git_ok(
        repo.path(),
        &["config", "branch.main.merge", "refs/heads/main"],
    );
    git_ok(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );

    let upstream_status = status(repo.path());
    assert_eq!(upstream_status["upstream"], "origin/main");
    assert_eq!(upstream_status["ahead"], 0);
    assert_eq!(upstream_status["behind"], 0);

    write(repo.path(), "a.txt", "two\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "two"]);
    let upstream_status = status(repo.path());
    assert_eq!(upstream_status["ahead"], 1);
    assert_eq!(upstream_status["behind"], 0);
}

#[test]
fn patch_truncation_keeps_a_line_prefix() {
    let repo = init_repo("truncate");
    let before = "x\n".repeat(20);
    let after = "y\n".repeat(20);
    write(repo.path(), "a.txt", &before);
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);
    write(repo.path(), "a.txt", &after);

    let diff = execute("repo_diff", &json!({}), repo.path(), 60).unwrap();
    let patch = diff["patch"].as_str().unwrap();
    assert_eq!(diff["truncated"], true);
    assert!(patch.len() <= 60, "patch len {}: {patch:?}", patch.len());
    assert!(patch.ends_with('\n'));
}

#[test]
fn oversized_blobs_are_not_diffed() {
    let repo = init_repo("oversized");
    let before = "a".repeat(200);
    let after = "b".repeat(200);
    write(repo.path(), "big.txt", &before);
    git_ok(repo.path(), &["add", "big.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "big"]);
    write(repo.path(), "big.txt", &after);

    let diff = execute("repo_diff", &json!({}), repo.path(), 32).unwrap();
    let file = &array(&diff, "files")[0];
    assert_eq!(file["binary"], true);
    assert!(diff["patch"].as_str().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn symlink_kind_is_reported() {
    use std::os::unix::fs::symlink;

    let repo = init_repo("symlink");
    write(repo.path(), "target.txt", "target\n");
    write(repo.path(), "other.txt", "other\n");
    symlink("target.txt", repo.path().join("link")).unwrap();
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);

    fs::remove_file(repo.path().join("link")).unwrap();
    symlink("other.txt", repo.path().join("link")).unwrap();

    let status = status(repo.path());
    let entry = array(&status, "unstaged")
        .iter()
        .find(|entry| entry["path"] == "link")
        .expect("link must be modified");
    assert_eq!(entry["kind"], "symlink");

    let diff = execute("repo_diff", &json!({}), repo.path(), 0).unwrap();
    let file = array(&diff, "files")
        .iter()
        .find(|entry| entry["path"] == "link")
        .expect("link must be in the diff");
    assert_eq!(file["kind"], "symlink");
    assert!(diff["patch"].as_str().unwrap().contains("other.txt"));
}

#[test]
fn external_filters_and_textconv_are_not_executed() {
    let repo = init_repo("filter");
    write(repo.path(), "a.txt", "AAAA\n");
    write(repo.path(), "b.txt", "BBBB\n");
    git_ok(repo.path(), &["add", "a.txt", "b.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);

    let sentinel = repo.path().join("filter-ran");
    let textconv_sentinel = repo.path().join("textconv-ran");
    let fsmonitor_sentinel = repo.path().join("fsmonitor-ran");
    let external_diff_sentinel = repo.path().join("diff-command-ran");
    let clean = format!("sh -c 'touch {}'", sentinel.display());
    let textconv = format!("sh -c 'touch {}; cat'", textconv_sentinel.display());
    let external_diff = format!("sh -c 'touch {}'", external_diff_sentinel.display());
    let fsmonitor = format!("sh -c 'touch {}'", fsmonitor_sentinel.display());
    git_ok(repo.path(), &["config", "filter.evil.clean", &clean]);
    git_ok(repo.path(), &["config", "diff.evil.textconv", &textconv]);
    git_ok(
        repo.path(),
        &["config", "diff.evil.command", &external_diff],
    );
    git_ok(repo.path(), &["config", "core.fsmonitor", &fsmonitor]);
    // Write attributes without staging/committing: fixture git commands could
    // themselves run the clean filter and create the sentinel.
    write(repo.path(), ".gitattributes", "* filter=evil diff=evil\n");
    assert!(!sentinel.exists());
    assert!(!textconv_sentinel.exists());
    assert!(!fsmonitor_sentinel.exists());
    assert!(!external_diff_sentinel.exists());

    // Same size, different content: FastEq must read/filter the file.
    write(repo.path(), "a.txt", "CCCC\n");
    write(repo.path(), "b.txt", "DDDD\n");

    let _ = status(repo.path());
    let _ = execute("repo_diff", &json!({}), repo.path(), 0).unwrap();
    let _ = execute("repo_diff", &json!({ "staged": true }), repo.path(), 0).unwrap();

    assert!(
        !sentinel.exists(),
        "clean filter was executed via repo_status/repo_diff"
    );
    assert!(
        !textconv_sentinel.exists(),
        "textconv was executed via repo_diff"
    );
    assert!(
        !external_diff_sentinel.exists(),
        "external diff command was executed via repo_diff"
    );
    assert!(
        !fsmonitor_sentinel.exists(),
        "fsmonitor was executed via repo_status"
    );
}

#[test]
fn path_prefix_limits_a_subdirectory_workspace() {
    let repo = init_repo("prefix");
    write(repo.path(), "outside.txt", "outside\n");
    write(repo.path(), "sub/inside.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);

    write(repo.path(), "outside.txt", "outside2\n");
    write(repo.path(), "sub/inside.txt", "two\n");

    let sub = repo.path().join("sub");
    let status = status(&sub);
    assert!(has_path(
        array(&status, "unstaged"),
        "inside.txt",
        Some("M")
    ));
    assert!(!has_path(array(&status, "unstaged"), "outside.txt", None));

    let diff = execute("repo_diff", &json!({}), &sub, 0).unwrap();
    let files = array(&diff, "files");
    assert!(
        files
            .iter()
            .any(|entry| { entry.get("path").and_then(Value::as_str) == Some("inside.txt") })
    );
    assert!(
        !files
            .iter()
            .any(|entry| { entry.get("path").and_then(Value::as_str) == Some("outside.txt") })
    );
}

#[test]
fn invalid_arguments_are_rejected() {
    let repo = init_repo("args");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "initial"]);

    for (tool, args) in [
        ("repo_diff", json!({ "staged": true, "rev": "HEAD" })),
        ("repo_log", json!({ "all": true, "rev": "HEAD" })),
        ("repo_log", json!({ "limit": 0 })),
        ("repo_log", json!({ "grep": "x".repeat(129) })),
        ("repo_show", json!({ "rev": "HEAD..HEAD" })),
        ("repo_diff", json!({ "rev": "HEAD...HEAD" })),
        ("repo_diff", json!({ "rev": "-HEAD" })),
    ] {
        let err = execute(tool, &args, repo.path(), 0).unwrap_err();
        assert!(
            err.to_string().contains("[GIT_INVALID_ARGS]")
                || err.to_string().contains("[GIT_INVALID_REV]"),
            "{tool} {args}: {err}"
        );
    }
}
