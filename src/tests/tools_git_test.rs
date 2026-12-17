use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::{PathFilter, checked_worktree_path, execute, open};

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

fn run(name: &str, args: Value, repo: &Path) -> Value {
    execute(name, &args, repo, 0).unwrap()
}

fn run_err(name: &str, args: Value, repo: &Path) -> String {
    execute(name, &args, repo, 0).unwrap_err().to_string()
}

#[test]
fn path_filter_excludes_private_directories() {
    let repo = init_repo("private-filter");
    let handle = open(repo.path()).unwrap();
    let secret = repo.path().join("secret-dir");
    fs::create_dir_all(&secret).unwrap();
    let filter =
        PathFilter::with_private_roots(&handle, &[], vec![fs::canonicalize(&secret).unwrap()])
            .unwrap();

    let matches = |path: &str| filter.matches(gix::bstr::BStr::new(path.as_bytes()));
    assert!(matches("public.txt"));
    assert!(!matches("secret-dir"));
    assert!(!matches("secret-dir/file.txt"));
    assert!(matches("secret-dir2/file.txt"));
    assert!(!matches("../secret-dir/file.txt"));
    assert!(!matches("/secret-dir/file.txt"));
    assert!(!matches(".git"));
    assert!(!matches(".git/config"));
    assert!(!matches(".ssh"));
    assert!(!matches(".ssh/config"));
    assert!(!matches(".env"));
    assert!(!matches(".env.local"));
    assert!(!matches(".envrc"));
    assert!(matches("environment.txt"));

    let worktree = fs::canonicalize(repo.path()).unwrap();
    let all_private = PathFilter::with_private_roots(&handle, &[], vec![worktree]).unwrap();
    assert!(!all_private.matches(gix::bstr::BStr::new(&b"public.txt"[..])));
}

#[test]
fn git_tools_reject_and_hide_secret_paths() {
    let repo = init_repo("secret-paths");
    write(repo.path(), ".env", "TOKEN=secret\n");
    write(repo.path(), ".env.local", "TOKEN=secret\n");
    write(repo.path(), ".ssh/config", "Host *\n");
    write(repo.path(), "public.txt", "public\n");

    let initial_status = status(repo.path());
    let untracked = array(&initial_status, "untracked");
    assert!(has_path(untracked, "public.txt", Some("?")));
    for secret in [".env", ".env.local", ".ssh/config"] {
        assert!(
            !has_path(untracked, secret, Some("?")),
            "{secret}: {untracked:?}"
        );
    }
    for path in [".env", ".env.local", ".ssh/config"] {
        let err = run_err("repo_add", json!({ "paths": [path] }), repo.path());
        assert!(err.contains("[GIT_PATH_OUTSIDE]"), "{path}: {err}");
        let err = run_err("repo_diff", json!({ "paths": [path] }), repo.path());
        assert!(err.contains("[GIT_PATH_OUTSIDE]"), "{path}: {err}");
    }

    // Even if the index was staged externally, git tools hide it and refuse to
    // commit it.
    git_ok(repo.path(), &["add", ".env", ".env.local", ".ssh/config"]);
    let status_after = status(repo.path());
    let staged = array(&status_after, "staged");
    for secret in [".env", ".env.local", ".ssh/config"] {
        assert!(!has_path(staged, secret, None), "{secret}: {staged:?}");
    }
    let diff = execute("repo_diff", &json!({ "staged": true }), repo.path(), 0).unwrap();
    for secret in [".env", ".env.local", ".ssh/config"] {
        assert!(
            !has_path(array(&diff, "files"), secret, None),
            "{secret}: {diff:?}"
        );
    }
    let err = run_err(
        "repo_commit",
        json!({ "type": "feat", "message": "leak" }),
        repo.path(),
    );
    assert!(err.contains("[GIT_PATH_OUTSIDE]"), "{err}");
}

#[test]
fn restore_skips_secret_paths() {
    let repo = init_repo("restore-secret");
    write(repo.path(), "sub/a.txt", "one\n");
    write(repo.path(), "sub/.env", "TOKEN=secret\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);
    write(repo.path(), "sub/a.txt", "two\n");
    run("repo_add", json!({"paths": ["sub/a.txt"]}), repo.path());

    let result = run(
        "repo_restore",
        json!({"paths": ["sub"], "staged": true}),
        repo.path(),
    );
    assert_eq!(result["restored"], json!(["sub/a.txt"]));
}

#[test]
fn checked_worktree_path_rejects_git_paths() {
    let repo = init_repo("checked-worktree");
    let handle = open(repo.path()).unwrap();
    let err = checked_worktree_path(&handle, ".git/config")
        .unwrap_err()
        .to_string();
    assert!(err.contains("[GIT_PATH_OUTSIDE]"), "{err}");
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = git(repo, args);
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn add_stages_new_modified_and_deleted_paths() {
    let repo = init_repo("add-basic");
    write(repo.path(), "a.txt", "one\n");
    write(repo.path(), "gone.txt", "bye\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    write(repo.path(), "a.txt", "two\n");
    write(repo.path(), "b.txt", "new\n");
    fs::remove_file(repo.path().join("gone.txt")).unwrap();

    let result = run(
        "repo_add",
        json!({"paths": ["a.txt", "b.txt", "gone.txt"]}),
        repo.path(),
    );
    assert_eq!(result["staged"], json!(["a.txt", "b.txt"]));
    assert_eq!(result["removed"], json!(["gone.txt"]));
    assert_eq!(result["truncated"], json!(false));

    let staged = git_stdout(repo.path(), &["diff", "--cached", "--name-status"]);
    assert!(staged.contains("M\ta.txt"), "{staged}");
    assert!(staged.contains("A\tb.txt"), "{staged}");
    assert!(staged.contains("D\tgone.txt"), "{staged}");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "two\n"
    );
}

#[test]
fn add_rejects_invalid_requests() {
    let repo = init_repo("add-invalid");
    fs::create_dir_all(repo.path().join("dir")).unwrap();
    write(repo.path(), "a.txt", "one\n");

    let err = run_err("repo_add", json!({}), repo.path());
    assert!(err.contains("[MISSING_PARAMETER]"), "{err}");
    let err = run_err("repo_add", json!({"paths": []}), repo.path());
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
    let err = run_err("repo_add", json!({"paths": ["missing.txt"]}), repo.path());
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
    let err = run_err("repo_add", json!({"paths": ["dir"]}), repo.path());
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
    let err = run_err(
        "repo_add",
        json!({"paths": ["../outside.txt"]}),
        repo.path(),
    );
    assert!(err.contains("[GIT_PATH_OUTSIDE]"), "{err}");
}

#[test]
fn add_ignore_applies_to_untracked_paths_only() {
    let repo = init_repo("add-ignore");
    write(repo.path(), ".gitignore", "dist/\n");
    git_ok(repo.path(), &["add", ".gitignore"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    write(repo.path(), "dist/bundle.js", "one\n");
    let err = run_err(
        "repo_add",
        json!({"paths": ["dist/bundle.js"]}),
        repo.path(),
    );
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");

    git_ok(repo.path(), &["add", "-f", "dist/bundle.js"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "track"]);
    write(repo.path(), "dist/bundle.js", "two\n");
    let result = run(
        "repo_add",
        json!({"paths": ["dist/bundle.js"]}),
        repo.path(),
    );
    assert_eq!(result["staged"], json!(["dist/bundle.js"]));
}

#[cfg(unix)]
#[test]
fn add_stages_symlinks_and_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_repo("add-modes");
    write(repo.path(), "run.sh", "#!/bin/sh\necho hi\n");
    let script = repo.path().join("run.sh");
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", repo.path().join("link")).unwrap();

    let result = run(
        "repo_add",
        json!({"paths": ["run.sh", "link"]}),
        repo.path(),
    );
    assert_eq!(result["staged"], json!(["link", "run.sh"]));

    let listing = git_stdout(repo.path(), &["ls-files", "-s"]);
    assert!(
        listing.contains("100755") && listing.contains("run.sh"),
        "{listing}"
    );
    assert!(
        listing.contains("120000") && listing.contains("link"),
        "{listing}"
    );
}

#[test]
fn commit_creates_commit_with_local_identity() {
    let repo = init_repo("commit-basic");
    write(repo.path(), "a.txt", "one\n");
    run("repo_add", json!({"paths": ["a.txt"]}), repo.path());

    let result = run(
        "repo_commit",
        json!({"type": "feat", "message": "  add a  "}),
        repo.path(),
    );
    assert_eq!(result["type"], "feat");
    assert_eq!(result["subject"], "[AI] feat: add a");
    assert_eq!(result["branch"], "main");
    assert_eq!(result["files"].as_array().unwrap().len(), 1);

    let log = git_stdout(repo.path(), &["log", "-1", "--pretty=%s|%an|%ae"]);
    assert_eq!(log.trim(), "[AI] feat: add a|Test User|test@example.com");

    let err = run_err(
        "repo_commit",
        json!({"type": "feat", "message": "again"}),
        repo.path(),
    );
    assert!(err.contains("[GIT_NOTHING_TO_COMMIT]"), "{err}");
}

#[test]
fn commit_requires_local_identity() {
    let repo = init_repo("commit-identity");
    write(repo.path(), "a.txt", "one\n");
    run("repo_add", json!({"paths": ["a.txt"]}), repo.path());
    git_ok(repo.path(), &["config", "--unset", "user.name"]);
    git_ok(repo.path(), &["config", "--unset", "user.email"]);

    let err = run_err(
        "repo_commit",
        json!({"type": "feat", "message": "x"}),
        repo.path(),
    );
    assert!(err.contains("[GIT_IDENTITY]"), "{err}");
}

#[test]
fn commit_without_an_index_file_has_nothing_to_commit() {
    let repo = init_repo("commit-missing-index");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);
    let head = git_stdout(repo.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    fs::remove_file(repo.path().join(".git/index")).unwrap();

    // `index_or_load_from_head_or_empty` keeps the commit safe; the staged
    // detection must use the same index, or an empty commit is created.
    let err = run_err(
        "repo_commit",
        json!({"type": "fix", "message": "x"}),
        repo.path(),
    );
    assert!(err.contains("[GIT_NOTHING_TO_COMMIT]"), "{err}");
    assert_eq!(git_stdout(repo.path(), &["rev-parse", "HEAD"]).trim(), head);
}

#[test]
fn commit_without_identity_leaves_the_index_alone() {
    let repo = init_repo("commit-identity-stage-all");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);
    write(repo.path(), "a.txt", "two\n");
    git_ok(repo.path(), &["config", "--unset", "user.name"]);
    git_ok(repo.path(), &["config", "--unset", "user.email"]);

    let err = run_err(
        "repo_commit",
        json!({"type": "fix", "message": "x", "stage_all": true}),
        repo.path(),
    );
    assert!(err.contains("[GIT_IDENTITY]"), "{err}");
    assert!(
        git_stdout(repo.path(), &["diff", "--cached", "--name-only"])
            .trim()
            .is_empty(),
        "stage_all must not stage before the identity check"
    );
}

#[test]
fn commit_stage_all_stages_tracked_changes_only() {
    let repo = init_repo("commit-stage-all");
    write(repo.path(), "tracked.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    write(repo.path(), "tracked.txt", "two\n");
    write(repo.path(), "untracked.txt", "new\n");
    let result = run(
        "repo_commit",
        json!({"type": "fix", "message": "update", "stage_all": true}),
        repo.path(),
    );
    let files = result["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "tracked.txt");

    let committed = git_stdout(repo.path(), &["show", "--pretty=", "--name-only"]);
    assert!(!committed.contains("untracked.txt"), "{committed}");
    assert!(git_stdout(repo.path(), &["status", "--porcelain"]).contains("?? untracked.txt"));
}

#[test]
fn commit_rejects_unmerged_paths() {
    let repo = init_repo("commit-conflict");
    write(repo.path(), "a.txt", "base\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "base"]);
    git_ok(repo.path(), &["checkout", "-q", "-b", "other"]);
    write(repo.path(), "a.txt", "other\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "other"]);
    git_ok(repo.path(), &["checkout", "-q", "main"]);
    write(repo.path(), "a.txt", "main\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "main"]);
    assert!(!git(repo.path(), &["merge", "other"]).status.success());

    let err = run_err(
        "repo_commit",
        json!({"type": "fix", "message": "x"}),
        repo.path(),
    );
    assert!(err.contains("[GIT_UNSUPPORTED_OPERATION]"), "{err}");
    assert!(err.contains("a.txt"), "{err}");
}

#[test]
fn restore_unstages_paths() {
    let repo = init_repo("restore");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);
    write(repo.path(), "a.txt", "two\n");
    write(repo.path(), "b.txt", "new\n");
    run(
        "repo_add",
        json!({"paths": ["a.txt", "b.txt"]}),
        repo.path(),
    );

    let result = run(
        "repo_restore",
        json!({"paths": ["a.txt", "b.txt"], "staged": true}),
        repo.path(),
    );
    assert_eq!(result["restored"], json!(["a.txt", "b.txt"]));
    assert_eq!(result["staged"], json!(true));
    assert!(
        git_stdout(repo.path(), &["diff", "--cached", "--name-only"])
            .trim()
            .is_empty()
    );

    let err = run_err("repo_restore", json!({"paths": ["a.txt"]}), repo.path());
    assert!(err.contains("[GIT_UNSUPPORTED_OPERATION]"), "{err}");
    let err = run_err(
        "repo_restore",
        json!({"paths": ["zzz.txt"], "staged": true}),
        repo.path(),
    );
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
}

#[test]
fn reset_moves_branch_and_index() {
    let repo = init_repo("reset");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "c1"]);
    let first = git_stdout(repo.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    write(repo.path(), "a.txt", "two\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "c2"]);

    let result = run(
        "repo_reset",
        json!({"mode": "soft", "rev": first}),
        repo.path(),
    );
    assert_eq!(result["mode"], "soft");
    assert_eq!(result["head"], first);
    assert_eq!(result["previous_head"].as_str().unwrap().len(), 40);
    assert_eq!(
        git_stdout(repo.path(), &["rev-parse", "HEAD"]).trim(),
        first
    );
    assert!(git_stdout(repo.path(), &["diff", "--cached", "--name-only"]).contains("a.txt"));
    // Reflog records the move.
    assert_eq!(
        git_stdout(repo.path(), &["rev-parse", "HEAD@{1}"]).trim(),
        result["previous_head"].as_str().unwrap()
    );

    let result = run("repo_reset", json!({"mode": "mixed"}), repo.path());
    assert_eq!(result["mode"], "mixed");
    assert!(
        git_stdout(repo.path(), &["diff", "--cached", "--name-only"])
            .trim()
            .is_empty()
    );

    let err = run_err("repo_reset", json!({"mode": "hard"}), repo.path());
    assert!(err.contains("[GIT_UNSUPPORTED_OPERATION]"), "{err}");
    let err = run_err("repo_reset", json!({"paths": ["a.txt"]}), repo.path());
    assert!(err.contains("[GIT_UNSUPPORTED_OPERATION]"), "{err}");
}

#[test]
fn create_branch_and_switch() {
    let repo = init_repo("branch");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    let result = run("repo_create_branch", json!({"name": "topic"}), repo.path());
    assert_eq!(result["name"], "topic");
    assert_eq!(result["switched"], json!(false));
    assert!(git_stdout(repo.path(), &["branch", "--list", "topic"]).contains("topic"));

    let err = run_err("repo_create_branch", json!({"name": "topic"}), repo.path());
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");

    let result = run(
        "repo_create_branch",
        json!({"name": "work", "switch": true}),
        repo.path(),
    );
    assert_eq!(result["switched"], json!(true));
    assert_eq!(
        git_stdout(repo.path(), &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/work"
    );

    let err = run_err(
        "repo_create_branch",
        json!({"name": "bad name"}),
        repo.path(),
    );
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
    let err = run_err("repo_create_branch", json!({"name": "HEAD"}), repo.path());
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
}

#[test]
fn commit_rejects_staged_changes_outside_the_workspace() {
    let repo = init_repo("commit-scope");
    write(repo.path(), "root.txt", "root\n");
    write(repo.path(), "src/inner.txt", "inner\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    write(repo.path(), "root.txt", "changed\n");
    git_ok(repo.path(), &["add", "root.txt"]);
    write(repo.path(), "src/inner.txt", "changed\n");
    let workspace = repo.path().join("src");
    run("repo_add", json!({"paths": ["inner.txt"]}), &workspace);

    let err = run_err(
        "repo_commit",
        json!({"type": "fix", "message": "inner"}),
        &workspace,
    );
    assert!(err.contains("[GIT_OUT_OF_SCOPE_STAGED]"), "{err}");
}

#[test]
fn commit_validates_type_and_message() {
    let repo = init_repo("commit-validate");
    write(repo.path(), "a.txt", "one\n");
    run("repo_add", json!({"paths": ["a.txt"]}), repo.path());

    for (args, expected) in [
        (json!({"message": "x"}), "[MISSING_PARAMETER]"),
        (json!({"type": "wip", "message": "x"}), "[GIT_INVALID_ARGS]"),
        (json!({"type": "feat"}), "[MISSING_PARAMETER]"),
        (
            json!({"type": "feat", "message": "   "}),
            "[GIT_INVALID_ARGS]",
        ),
        (
            json!({"type": "feat", "message": "a\nb"}),
            "[GIT_INVALID_ARGS]",
        ),
        (
            json!({"type": "feat", "message": "tab\there"}),
            "[GIT_INVALID_ARGS]",
        ),
        (
            json!({"type": "feat", "message": "x".repeat(201)}),
            "[GIT_INVALID_ARGS]",
        ),
    ] {
        let err = run_err("repo_commit", args, repo.path());
        assert!(err.contains(expected), "expected {expected}: {err}");
    }

    // The index is untouched by failed validation.
    assert!(git_stdout(repo.path(), &["diff", "--cached", "--name-only"]).contains("a.txt"));

    let result = run(
        "repo_commit",
        json!({"type": "feat", "message": "ok"}),
        repo.path(),
    );
    assert_eq!(result["subject"], "[AI] feat: ok");
    // Git stores the message newline-terminated.
    let object = git_stdout(repo.path(), &["cat-file", "commit", "HEAD"]);
    assert!(object.ends_with("[AI] feat: ok\n"), "{object:?}");
    assert!(!object.ends_with("\n\n"), "{object:?}");
}

#[test]
fn commit_in_a_subdirectory_stays_scoped() {
    let repo = init_repo("commit-subdir");
    write(repo.path(), "root.txt", "root\n");
    write(repo.path(), "src/inner.txt", "inner\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    let workspace = repo.path().join("src");
    write(repo.path(), "src/inner.txt", "changed\n");
    run("repo_add", json!({"paths": ["inner.txt"]}), &workspace);
    let result = run(
        "repo_commit",
        json!({"type": "fix", "message": "inner"}),
        &workspace,
    );
    let files = result["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "inner.txt");

    let committed = git_stdout(repo.path(), &["show", "--pretty=", "--name-only"]);
    assert_eq!(committed.trim(), "src/inner.txt");
}

#[test]
fn add_rejects_more_than_64_paths() {
    let repo = init_repo("add-too-many");
    let paths: Vec<String> = (0..65).map(|index| format!("f{index}.txt")).collect();
    let err = run_err("repo_add", json!({ "paths": paths }), repo.path());
    assert!(err.contains("[GIT_INVALID_ARGS]"), "{err}");
}

#[test]
fn commit_ignores_hooks_and_signing() {
    let repo = init_repo("commit-hooks");
    write(repo.path(), "a.txt", "one\n");
    run("repo_add", json!({"paths": ["a.txt"]}), repo.path());

    let hook = repo.path().join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions).unwrap();
    }
    git_ok(repo.path(), &["config", "commit.gpgsign", "true"]);

    let result = run(
        "repo_commit",
        json!({"type": "feat", "message": "no hook"}),
        repo.path(),
    );
    assert_eq!(result["sha"].as_str().unwrap().len(), 40);
    assert!(!git_stdout(repo.path(), &["cat-file", "commit", "HEAD"]).contains("gpgsig"));
}

#[test]
fn commit_on_detached_head_reports_no_branch() {
    let repo = init_repo("commit-detached");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);
    git_ok(repo.path(), &["checkout", "-q", "--detach"]);

    write(repo.path(), "a.txt", "two\n");
    run("repo_add", json!({"paths": ["a.txt"]}), repo.path());
    let result = run(
        "repo_commit",
        json!({"type": "fix", "message": "detached"}),
        repo.path(),
    );
    assert_eq!(result["branch"], Value::Null);
    assert_eq!(
        git_stdout(repo.path(), &["rev-parse", "HEAD"]).trim(),
        result["sha"].as_str().unwrap()
    );
    assert!(!git(repo.path(), &["symbolic-ref", "HEAD"]).status.success());
}

#[test]
fn branch_and_reset_need_head_when_unborn() {
    let repo = init_repo("unborn");
    let err = run_err("repo_create_branch", json!({"name": "topic"}), repo.path());
    assert!(err.contains("[GIT_NO_HEAD]"), "{err}");
    let err = run_err("repo_reset", json!({"rev": "HEAD"}), repo.path());
    assert!(err.contains("[GIT_NO_HEAD]"), "{err}");
}

#[test]
fn create_branch_switch_requires_the_current_head() {
    let repo = init_repo("branch-switch");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "c1"]);
    let first = git_stdout(repo.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    write(repo.path(), "a.txt", "two\n");
    git_ok(repo.path(), &["commit", "-q", "-am", "c2"]);

    let err = run_err(
        "repo_create_branch",
        json!({"name": "old", "start_point": first, "switch": true}),
        repo.path(),
    );
    assert!(err.contains("[GIT_UNSUPPORTED_OPERATION]"), "{err}");
    assert!(
        !git_stdout(repo.path(), &["branch", "--list", "old"]).contains("old"),
        "a rejected switch must not create the branch"
    );
}

#[test]
fn commit_stage_all_keeps_submodule_entries() {
    let repo = init_repo("commit-submodule");
    write(repo.path(), "a.txt", "one\n");
    git_ok(repo.path(), &["add", "a.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);

    // A gitlink entry without a checked-out submodule (its path is a directory).
    let head = git_stdout(repo.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    git_ok(
        repo.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},vendor"),
        ],
    );
    git_ok(repo.path(), &["commit", "-q", "-m", "add gitlink"]);
    fs::create_dir_all(repo.path().join("vendor")).unwrap();

    write(repo.path(), "a.txt", "two\n");
    let result = run(
        "repo_commit",
        json!({"type": "fix", "message": "update", "stage_all": true}),
        repo.path(),
    );
    let files = result["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "a.txt");

    let listing = git_stdout(repo.path(), &["ls-tree", "-r", "HEAD"]);
    assert!(listing.contains("vendor"), "{listing}");
    assert!(listing.contains("a.txt"), "{listing}");
}

#[cfg(unix)]
#[test]
fn commit_stage_all_rejects_symlinked_directories_that_escape() {
    let repo = init_repo("stage-all-escape");
    write(repo.path(), "dir/f.txt", "inside\n");
    git_ok(repo.path(), &["add", "."]);
    git_ok(repo.path(), &["commit", "-q", "-m", "init"]);
    let head = git_stdout(repo.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    // Replace the tracked directory with a symlink pointing outside: following
    // it must not read outside content into the index.
    let outside = std::env::temp_dir().join(format!(
        "agt-git-outside-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("f.txt"), "SECRET\n").unwrap();
    fs::remove_dir_all(repo.path().join("dir")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.path().join("dir")).unwrap();

    let err = run_err(
        "repo_commit",
        json!({"type": "fix", "message": "escape", "stage_all": true}),
        repo.path(),
    );
    assert!(err.contains("[GIT_PATH_OUTSIDE]"), "{err}");

    // Nothing was committed and the outside content never entered the repo.
    assert_eq!(git_stdout(repo.path(), &["rev-parse", "HEAD"]).trim(), head);
    assert_eq!(
        git_stdout(repo.path(), &["cat-file", "-p", "HEAD:dir/f.txt"]),
        "inside\n"
    );
    let _ = fs::remove_dir_all(&outside);
}
