use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::*;

/// Fresh directory under `./tmp` (inside the registered workspace root).
fn temp_dir(name: &str) -> PathBuf {
    crate::tools::set_workspace_root(
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    );
    let mut dir = PathBuf::from("./tmp");
    fs::create_dir_all(&dir).ok();
    dir.push(format!(
        "agt_fileops_{}_{}",
        name,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn rel(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn delete(path: &str) -> anyhow::Result<Value> {
    execute_delete_file(&json!({ "path": path }))
}

fn mv(old: &str, new: &str) -> anyhow::Result<Value> {
    execute_move_file(&json!({ "old_path": old, "new_path": new }))
}

fn mask(text: &str) -> crate::grant::Mask {
    crate::grant::Mask::parse(text).unwrap()
}

#[test]
fn delete_file_removes_a_regular_file() {
    let dir = temp_dir("delete_ok");
    let file = dir.join("a.txt");
    fs::write(&file, "hello").unwrap();

    let res = delete(&rel(&file)).unwrap();
    assert_eq!(res["path"], json!(rel(&file)));
    assert_eq!(res["deleted"], json!(true));
    assert!(!file.exists());
    assert!(dir.exists());

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn delete_file_rejects_missing_and_non_regular_paths() {
    let dir = temp_dir("delete_bad");
    let missing = dir.join("missing.txt");
    let err = delete(&rel(&missing)).unwrap_err().to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");

    let err = delete(&rel(&dir)).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");

    let err = execute_delete_file(&json!({})).unwrap_err().to_string();
    assert!(err.contains("[MISSING_PARAMETER]"), "{err}");
    let err = execute_delete_file(&json!({ "path": 1 }))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");

    fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn delete_file_rejects_symlinks_and_sockets() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("delete_unix");
    let target = dir.join("target.txt");
    fs::write(&target, "keep").unwrap();
    let link = dir.join("link");
    symlink(&target, &link).unwrap();

    let err = delete(&rel(&link)).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(target.exists());

    let sock = dir.join("sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let err = delete(&rel(&sock)).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");
    assert!(sock.exists());

    fs::remove_file(&link).ok();
    fs::remove_file(&sock).ok();
    fs::remove_file(&target).ok();
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn delete_file_rejects_git_and_escape_paths() {
    let dir = temp_dir("delete_security");
    let gitdir = dir.join(".git");
    fs::create_dir_all(&gitdir).unwrap();
    let secret = gitdir.join("secret");
    fs::write(&secret, "x").unwrap();

    let before = fs::read_to_string(&secret).unwrap();
    let err = delete(&rel(&secret)).unwrap_err().to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
    assert_eq!(fs::read_to_string(&secret).unwrap(), before);

    for bad in ["/etc/passwd", "../escape.txt", "a/../../b.log"] {
        let err = delete(bad).unwrap_err().to_string();
        assert!(err.contains("[SECURITY_VIOLATION]"), "{bad}: {err}");
    }

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn move_file_moves_and_renames_a_regular_file() {
    let dir = temp_dir("move_ok");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    fs::write(&a, "hello").unwrap();

    let res = mv(&rel(&a), &rel(&b)).unwrap();
    assert_eq!(res["old_path"], json!(rel(&a)));
    assert_eq!(res["new_path"], json!(rel(&b)));
    assert_eq!(res["moved"], json!(true));
    assert!(!a.exists());
    assert_eq!(fs::read_to_string(&b).unwrap(), "hello");

    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let c = sub.join("c.txt");
    mv(&rel(&b), &rel(&c)).unwrap();
    assert!(!b.exists());
    assert_eq!(fs::read_to_string(&c).unwrap(), "hello");

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn move_file_rejects_existing_destination_and_same_path() {
    let dir = temp_dir("move_dst");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();

    let err = mv(&rel(&a), &rel(&b)).unwrap_err().to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");
    assert_eq!(fs::read_to_string(&a).unwrap(), "a");
    assert_eq!(fs::read_to_string(&b).unwrap(), "b");

    let err = mv(&rel(&a), &rel(&a)).unwrap_err().to_string();
    assert!(err.contains("same path"), "{err}");

    let same_normalized = format!("{}/./a.txt", rel(&dir));
    let err = mv(&rel(&a), &same_normalized).unwrap_err().to_string();
    assert!(err.contains("same path"), "{err}");

    let dst_dir = dir.join("dst_dir");
    fs::create_dir_all(&dst_dir).unwrap();
    let err = mv(&rel(&a), &rel(&dst_dir)).unwrap_err().to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");
    assert!(a.exists());

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn move_file_requires_an_existing_parent_directory() {
    let dir = temp_dir("move_parent");
    let a = dir.join("a.txt");
    fs::write(&a, "hello").unwrap();

    let missing_parent = dir.join("missing");
    let new_in_missing = missing_parent.join("b.txt");
    let err = mv(&rel(&a), &rel(&new_in_missing)).unwrap_err().to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");
    assert!(!missing_parent.exists());
    assert!(a.exists());

    let not_dir = dir.join("not_dir");
    fs::write(&not_dir, "x").unwrap();
    let err = mv(&rel(&a), &rel(&not_dir.join("b.txt")))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");
    assert!(a.exists());

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn move_file_rejects_non_regular_source_and_bad_arguments() {
    let dir = temp_dir("move_src");
    let a = dir.join("a.txt");
    fs::write(&a, "hello").unwrap();

    let err = execute_move_file(&json!({ "old_path": rel(&a) }))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[MISSING_PARAMETER]"), "{err}");
    let err = execute_move_file(&json!({ "old_path": rel(&a), "new_path": 2 }))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");

    let b = dir.join("b.txt");
    let err = mv(&rel(&a), &rel(&b)).unwrap();
    assert_eq!(err["moved"], json!(true));

    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let err = mv(&rel(&sub), &rel(&dir.join("moved_sub")))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a regular file"), "{err}");

    let err = mv(&rel(&dir.join("missing.txt")), &rel(&dir.join("x.txt")))
        .unwrap_err()
        .to_string();
    assert!(err.contains("[INVALID_ARGUMENTS]"), "{err}");

    fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn move_file_rejects_symlink_source_and_symlink_destination() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("move_symlink");
    let target = dir.join("target.txt");
    let link = dir.join("link");
    fs::write(&target, "keep").unwrap();
    symlink(&target, &link).unwrap();

    let err = mv(&rel(&link), &rel(&dir.join("moved")))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a regular file"), "{err}");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(target.exists());

    let src = dir.join("src.txt");
    fs::write(&src, "src").unwrap();
    let dst_link = dir.join("dst_link");
    symlink(dir.join("nowhere"), &dst_link).unwrap();
    let err = mv(&rel(&src), &rel(&dst_link)).unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    assert!(src.exists());

    fs::remove_file(&link).ok();
    fs::remove_file(&dst_link).ok();
    fs::remove_file(&src).ok();
    fs::remove_file(&target).ok();
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn move_file_rejects_git_and_escape_paths() {
    let dir = temp_dir("move_security");
    let gitdir = dir.join(".git");
    fs::create_dir_all(&gitdir).unwrap();
    let secret = gitdir.join("secret");
    fs::write(&secret, "x").unwrap();
    let src = dir.join("src.txt");
    fs::write(&src, "src").unwrap();

    let err = mv(&rel(&src), &rel(&secret)).unwrap_err().to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
    let err = mv(&rel(&secret), &rel(&src)).unwrap_err().to_string();
    assert!(err.contains("[SECURITY_VIOLATION]"), "{err}");
    assert!(src.exists());
    assert!(secret.exists());

    for (old, new) in [
        ("/etc/passwd".to_string(), rel(&dir.join("x"))),
        (rel(&src), "/etc/passwd".to_string()),
        ("../escape".to_string(), rel(&dir.join("x.txt"))),
        (rel(&src), "../escape.txt".to_string()),
    ] {
        let err = mv(&old, &new).unwrap_err().to_string();
        assert!(
            err.contains("[SECURITY_VIOLATION]"),
            "{old} -> {new}: {err}"
        );
    }
    assert!(src.exists());

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn delete_and_move_follow_their_own_grants() {
    let default = crate::runtime::Policy::default();
    assert!(!crate::tools::tool_allowed(&default, "delete_file"));
    assert!(crate::tools::tool_allowed(&default, "move_file"));

    // fs_delete only controls delete_file; file only controls move_file.
    let p = crate::runtime::Policy {
        file: mask("----"),
        fs_delete: mask("w"),
        ..Default::default()
    };
    assert!(crate::tools::tool_allowed(&p, "delete_file"));
    assert!(!crate::tools::tool_allowed(&p, "move_file"));

    let p = crate::runtime::Policy {
        file: mask("rwx-"),
        fs_delete: mask("----"),
        ..Default::default()
    };
    assert!(crate::tools::tool_allowed(&p, "move_file"));
    assert!(!crate::tools::tool_allowed(&p, "delete_file"));

    // r/x/n do not enable delete_file: it reads only w.
    let p = crate::runtime::Policy {
        fs_delete: mask("r-x-"),
        ..Default::default()
    };
    assert!(!crate::tools::tool_allowed(&p, "delete_file"));
}

#[test]
fn delete_file_is_hidden_until_fs_delete_is_granted() {
    let defs = crate::tools::get_tool_definitions(None, false, &Default::default(), |_| true);
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str())
        .collect();
    assert!(!names.contains(&"delete_file"));
    assert!(names.contains(&"move_file"));

    let p = crate::runtime::Policy {
        fs_delete: mask("w"),
        ..Default::default()
    };
    let defs = crate::tools::get_tool_definitions(None, false, &p, |_| true);
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"delete_file"));
}

#[tokio::test]
async fn delete_and_move_follow_their_grants_for_approval() {
    let p = crate::runtime::Policy {
        fs_delete: mask("-W--"),
        ..Default::default()
    };
    let decision =
        crate::tools::confirm_execute_tool("delete_file", &json!({ "path": "a.txt" }), &p, |_| {
            true
        })
        .await;
    assert!(decision.proceed);
    assert_eq!(
        decision.kind,
        crate::tools::ToolRunDecisionKind::AutoConfirm
    );
    assert!(decision.reason.unwrap().contains("fs_delete grant"));

    let p = crate::runtime::Policy {
        fs_delete: mask("----"),
        ..Default::default()
    };
    let decision =
        crate::tools::confirm_execute_tool("delete_file", &json!({ "path": "a.txt" }), &p, |_| {
            true
        })
        .await;
    assert!(!decision.proceed);
    assert_eq!(
        decision.kind,
        crate::tools::ToolRunDecisionKind::SystemError
    );

    let p = crate::runtime::Policy {
        file: mask("rWX-"),
        ..Default::default()
    };
    let decision = crate::tools::confirm_execute_tool(
        "move_file",
        &json!({ "old_path": "a.txt", "new_path": "b.txt" }),
        &p,
        |_| true,
    )
    .await;
    assert!(decision.proceed);
    assert_eq!(
        decision.kind,
        crate::tools::ToolRunDecisionKind::AutoConfirm
    );
    assert!(decision.reason.unwrap().contains("file grant"));

    let p = crate::runtime::Policy {
        file: mask("r-x-"),
        ..Default::default()
    };
    let decision = crate::tools::confirm_execute_tool(
        "move_file",
        &json!({ "old_path": "a.txt", "new_path": "b.txt" }),
        &p,
        |_| true,
    )
    .await;
    assert!(!decision.proceed);
    assert_eq!(
        decision.kind,
        crate::tools::ToolRunDecisionKind::SystemError
    );
}

#[tokio::test]
async fn delete_and_move_dispatch_through_execute_tool() {
    let dir = temp_dir("dispatch");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    fs::write(&a, "hello").unwrap();

    let context = crate::tools::ToolExecutionContext::new(None, None, None, |_: &str| true);
    let moved = crate::tools::execute_tool(
        "move_file",
        &json!({ "old_path": rel(&a), "new_path": rel(&b) }),
        &context,
        None,
    )
    .await
    .unwrap();
    assert_eq!(moved["moved"], json!(true));
    assert!(!a.exists());
    assert!(b.exists());

    let deleted =
        crate::tools::execute_tool("delete_file", &json!({ "path": rel(&b) }), &context, None)
            .await
            .unwrap();
    assert_eq!(deleted["deleted"], json!(true));
    assert!(!b.exists());

    fs::remove_dir_all(&dir).ok();
}
