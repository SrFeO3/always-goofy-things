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
        "agt_file_{}_{}",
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

fn stat(paths: &[String], max: usize) -> Value {
    execute_stat_file(&json!({ "paths": paths }), max).unwrap()
}

fn first_entry(path: &Path) -> Value {
    let res = stat(&[rel(path)], 0);
    res["entries"][0].clone()
}

fn whole_err(args: Value) -> String {
    execute_stat_file(&args, 0).unwrap_err().to_string()
}

#[test]
fn stat_reports_text_file_metadata() {
    let dir = temp_dir("text");
    let file = dir.join("a.txt");
    fs::write(&file, "hello\n").unwrap();

    let entry = first_entry(&file);
    assert_eq!(entry["kind"], "file");
    assert_eq!(entry["content"], "text");
    assert_eq!(entry["size"], 6);
    assert!(entry.get("format").is_none());
    assert!(entry.get("error").is_none());
    assert!(entry["modified"].as_str().unwrap().ends_with('Z'));
}

#[test]
fn stat_reports_empty_and_binary() {
    let dir = temp_dir("empty_binary");
    let empty = dir.join("empty");
    fs::write(&empty, b"").unwrap();
    assert_eq!(first_entry(&empty)["content"], "empty");

    let binary = dir.join("blob");
    fs::write(&binary, [0u8, 1, 2, 3]).unwrap();
    assert_eq!(first_entry(&binary)["content"], "binary");

    let latin1 = dir.join("latin1");
    fs::write(&latin1, [0xFF, 0xFE, 0x41]).unwrap();
    assert_eq!(first_entry(&latin1)["content"], "binary");
}

#[test]
fn stat_detects_format() {
    let dir = temp_dir("format");
    let png = dir.join("x.png");
    fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
    let entry = first_entry(&png);
    assert_eq!(entry["content"], "binary");
    assert_eq!(entry["format"], "png");

    let docx = dir.join("doc.docx");
    let mut zip = b"PK\x03\x04".to_vec();
    zip.extend_from_slice(b"anything");
    fs::write(&docx, zip).unwrap();
    assert_eq!(first_entry(&docx)["format"], "docx");
}

#[test]
fn stat_treats_multibyte_cut_at_cap_as_text() {
    let dir = temp_dir("multibyte");
    let file = dir.join("cut.txt");
    let mut content = "a".repeat(8191).into_bytes();
    content.extend_from_slice("é".as_bytes()); // 2 bytes, split at 8192
    fs::write(&file, content).unwrap();
    assert_eq!(first_entry(&file)["content"], "text");
}

#[test]
fn stat_reports_directory_without_size() {
    let dir = temp_dir("dir");
    let entry = first_entry(&dir);
    assert_eq!(entry["kind"], "directory");
    assert!(entry.get("size").is_none());
    assert!(entry.get("content").is_none());
}

#[test]
fn stat_rejects_bad_paths_per_entry() {
    let dir = temp_dir("paths");
    let res = stat(
        &[
            "does/not/exist.txt".to_string(),
            "/etc/passwd".to_string(),
            "../escape".to_string(),
        ],
        0,
    );
    let entries = res["entries"].as_array().unwrap();
    assert!(
        entries[0]["error"]
            .as_str()
            .unwrap()
            .contains("INVALID_ARGUMENTS")
    );
    assert!(
        entries[1]["error"]
            .as_str()
            .unwrap()
            .contains("SECURITY_VIOLATION")
    );
    assert!(
        entries[2]["error"]
            .as_str()
            .unwrap()
            .contains("SECURITY_VIOLATION")
    );
    let _ = dir;
}

#[test]
fn stat_rejects_bad_argument_shapes() {
    assert!(whole_err(json!({})).contains("MISSING_PARAMETER"));
    assert!(whole_err(json!({ "paths": "a" })).contains("INVALID_ARGUMENTS"));
    assert!(whole_err(json!({ "paths": [] })).contains("INVALID_ARGUMENTS"));
    assert!(whole_err(json!({ "paths": [1] })).contains("INVALID_ARGUMENTS"));

    let too_many: Vec<String> = (0..65).map(|i| format!("p{i}")).collect();
    let args = json!({ "paths": too_many });
    assert!(whole_err(args).contains("INVALID_ARGUMENTS"));
}

#[test]
fn stat_truncates_but_keeps_one_entry() {
    let dir = temp_dir("truncate");
    let mut paths = Vec::new();
    for i in 0..5 {
        let file = dir.join(format!("f{i}.txt"));
        fs::write(&file, "x").unwrap();
        paths.push(rel(&file));
    }
    let res = execute_stat_file(&json!({ "paths": paths }), 1).unwrap();
    assert_eq!(res["truncated"], true);
    let entries = res["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "must keep at least one entry");
    assert!(res["hint"].as_str().unwrap().contains("truncated"));
}

#[cfg(unix)]
#[test]
fn stat_mode_is_octal_on_unix() {
    let dir = temp_dir("mode");
    let file = dir.join("m.txt");
    fs::write(&file, "x").unwrap();
    let mode = first_entry(&file)["mode"].as_str().unwrap().to_string();
    assert_eq!(mode.len(), 4);
    assert!(mode.chars().all(|c| ('0'..='7').contains(&c)));
}

#[cfg(unix)]
#[test]
fn stat_reports_symlinks_without_following() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("symlink");
    let target = dir.join("target.txt");
    fs::write(&target, "data").unwrap();
    let link = dir.join("link");
    symlink("target.txt", &link).unwrap();

    let entry = first_entry(&link);
    assert_eq!(entry["kind"], "symlink");
    assert_eq!(entry["target"], "target.txt");
    assert_eq!(entry["size"], "target.txt".len());

    // Broken symlink: still a symlink, target is reported, no error.
    let broken = dir.join("broken");
    symlink("missing", &broken).unwrap();
    let entry = first_entry(&broken);
    assert_eq!(entry["kind"], "symlink");
    assert_eq!(entry["target"], "missing");
    assert!(entry.get("error").is_none());
}

#[cfg(unix)]
#[test]
fn stat_rejects_symlink_escaping_workspace() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("escape");
    let link = dir.join("out");
    symlink("/etc", &link).unwrap();
    let entry = first_entry(&link);
    assert!(
        entry["error"]
            .as_str()
            .unwrap()
            .contains("SECURITY_VIOLATION")
    );
}

#[cfg(unix)]
#[test]
fn stat_does_not_open_fifo() {
    use std::ffi::CString;

    let dir = temp_dir("fifo");
    let fifo = dir.join("pipe");
    let c = CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);

    // Must return immediately as `other`, never blocking on open.
    let entry = first_entry(&fifo);
    assert_eq!(entry["kind"], "other");
    assert!(entry.get("content").is_none());
    assert!(entry.get("size").is_none());
}

fn diff(old: &Path, new: &Path) -> Value {
    execute_diff_files(&json!({ "old_path": rel(old), "new_path": rel(new) }), 0).unwrap()
}

fn diff_err(old: &Path, new: &Path) -> String {
    execute_diff_files(&json!({ "old_path": rel(old), "new_path": rel(new) }), 0)
        .unwrap_err()
        .to_string()
}

#[test]
fn diff_identical_and_same_path() {
    let dir = temp_dir("diff_identical");
    let file = dir.join("a.txt");
    fs::write(&file, "same\n").unwrap();

    let res = diff(&file, &file);
    assert_eq!(res["identical"], true);
    assert_eq!(res["binary"], false);
    assert_eq!(res["additions"], 0);
    assert_eq!(res["deletions"], 0);
    assert_eq!(res["patch"], "");
    assert_eq!(res["truncated"], false);
}

#[test]
fn diff_reports_changes() {
    let dir = temp_dir("diff_changes");
    let old = dir.join("old.txt");
    let new = dir.join("new.txt");
    fs::write(&old, "a\nb\nc\n").unwrap();
    fs::write(&new, "a\nB\nc\nd\n").unwrap();

    let res = diff(&old, &new);
    assert_eq!(res["identical"], false);
    assert_eq!(res["binary"], false);
    assert_eq!(res["additions"], 2);
    assert_eq!(res["deletions"], 1);
    let patch = res["patch"].as_str().unwrap();
    assert!(patch.starts_with("--- "));
    assert!(patch.contains("+++ "));
    assert!(patch.contains("@@ "));
    assert!(patch.contains("+B"));
    assert!(patch.contains("+d"));
    assert!(!patch.contains("diff --git"));
}

#[test]
fn diff_empty_vs_text() {
    let dir = temp_dir("diff_empty");
    let empty = dir.join("empty");
    let text = dir.join("text");
    fs::write(&empty, "").unwrap();
    fs::write(&text, "hello\n").unwrap();

    let res = diff(&empty, &text);
    assert_eq!(res["identical"], false);
    assert_eq!(res["additions"], 1);
    assert_eq!(res["deletions"], 0);
}

#[test]
fn diff_context_is_honored_and_validated() {
    let dir = temp_dir("diff_context");
    let old = dir.join("old.txt");
    let new = dir.join("new.txt");
    let mut lines: Vec<String> = (0..20).map(|i| format!("line{i}")).collect();
    fs::write(&old, lines.join("\n") + "\n").unwrap();
    lines[10] = "changed".to_string();
    fs::write(&new, lines.join("\n") + "\n").unwrap();

    let zero = execute_diff_files(
        &json!({ "old_path": rel(&old), "new_path": rel(&new), "context": 0 }),
        0,
    )
    .unwrap();
    assert!(!zero["patch"].as_str().unwrap().contains("line9"));

    let wide = execute_diff_files(
        &json!({ "old_path": rel(&old), "new_path": rel(&new), "context": 10 }),
        0,
    )
    .unwrap();
    assert!(wide["patch"].as_str().unwrap().contains("line1"));

    let err = execute_diff_files(
        &json!({ "old_path": rel(&old), "new_path": rel(&new), "context": 11 }),
        0,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("INVALID_ARGUMENTS"));
}

#[test]
fn diff_binary_omits_patch() {
    let dir = temp_dir("diff_binary");
    let old = dir.join("a.bin");
    let new = dir.join("b.bin");
    fs::write(&old, [0u8, 1, 2]).unwrap();
    fs::write(&new, [0u8, 3, 4]).unwrap();

    let res = diff(&old, &new);
    assert_eq!(res["binary"], true);
    assert_eq!(res["identical"], false);
    assert!(res.get("patch").is_none());
    assert!(res.get("additions").is_none());
}

#[test]
fn diff_rejects_missing_and_directory() {
    let dir = temp_dir("diff_reject");
    let file = dir.join("a.txt");
    fs::write(&file, "x").unwrap();

    assert!(diff_err(&dir.join("missing"), &file).contains("INVALID_ARGUMENTS"));
    assert!(diff_err(&dir, &file).contains("INVALID_ARGUMENTS"));
}

#[cfg(unix)]
#[test]
fn diff_rejects_symlink() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("diff_symlink");
    let target = dir.join("target.txt");
    fs::write(&target, "x").unwrap();
    let link = dir.join("link");
    symlink("target.txt", &link).unwrap();

    assert!(diff_err(&link, &target).contains("INVALID_ARGUMENTS"));
}

#[test]
fn diff_enforces_size_limit() {
    let dir = temp_dir("diff_large");
    let small = dir.join("small.txt");
    let big = dir.join("big.txt");
    fs::write(&small, "x").unwrap();
    fs::write(
        &big,
        vec![b'a'; (crate::tools::MAX_FILE_SIZE + 10) as usize],
    )
    .unwrap();

    assert!(diff_err(&small, &big).contains("FILE_TOO_LARGE"));
}

#[test]
fn diff_truncates_patch_but_keeps_full_counts() {
    let dir = temp_dir("diff_truncate");
    let old = dir.join("old.txt");
    let new = dir.join("new.txt");
    let old_body: String = (0..500).map(|i| format!("old{i}\n")).collect();
    let new_body: String = (0..500).map(|i| format!("new{i}\n")).collect();
    fs::write(&old, &old_body).unwrap();
    fs::write(&new, &new_body).unwrap();

    let res = execute_diff_files(
        &json!({ "old_path": rel(&old), "new_path": rel(&new) }),
        200,
    )
    .unwrap();
    assert_eq!(res["truncated"], true);
    assert_eq!(res["additions"], 500);
    assert_eq!(res["deletions"], 500);
    assert!(res["hint"].as_str().unwrap().contains("read_file"));
    let patch = res["patch"].as_str().unwrap();
    // The kept patch must fit the budget and end on a line boundary.
    assert!(patch.len() < 200);
    assert!(patch.is_empty() || patch.ends_with('\n'));
}

#[test]
fn diff_detects_crlf_and_final_newline() {
    let dir = temp_dir("diff_eol");
    let lf = dir.join("lf.txt");
    let crlf = dir.join("crlf.txt");
    fs::write(&lf, "a\nb\n").unwrap();
    fs::write(&crlf, "a\r\nb\r\n").unwrap();
    let res = diff(&lf, &crlf);
    assert_eq!(res["identical"], false);
    assert!(res["additions"].as_u64().unwrap() >= 1);

    let no_final = dir.join("no_final.txt");
    fs::write(&no_final, "a\nb").unwrap();
    let res = diff(&lf, &no_final);
    assert_eq!(res["identical"], false);
    assert!(
        !res["patch"]
            .as_str()
            .unwrap()
            .contains("No newline at end of file"),
        "gix's ConsumeBinaryHunk must not emit a no-newline marker"
    );
}
