//! Best-effort classification of a shell command as read / write / execute.
//!
//! This is an approval heuristic, not a sandbox: wrappers, scripts, and
//! pipelines can defeat it. Denial is enforced by not granting `x`, never by
//! trusting this classification.

use crate::grant::Class;

/// Shared byte cap for grep patterns.
pub(crate) const MAX_GREP_PATTERN_BYTES: usize = 1024;

/// Commands whose primary effect is reading.
const READ_COMMANDS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "pwd",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "find",
    "file",
    "stat",
    "du",
    "df",
    "tree",
    "echo",
    "printf",
    "printenv",
    "env",
    "uname",
    "whoami",
    "id",
    "date",
    "which",
    "type",
    "jq",
    "sort",
    "uniq",
    "cut",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "diff",
    "cmp",
    "sha256sum",
    "md5sum",
];

/// Commands whose primary effect is writing.
const WRITE_COMMANDS: &[&str] = &[
    "rm", "rmdir", "mv", "cp", "mkdir", "touch", "chmod", "chown", "chgrp", "ln", "tee",
    "truncate", "dd", "install", "patch", "unzip", "tar", "rsync",
];

/// Git subcommands that only read.
const GIT_READ_SUBCOMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "branch",
    "remote",
    "rev-parse",
    "describe",
    "ls-files",
    "blame",
    "cat-file",
    "show-ref",
    "for-each-ref",
];

/// Classify `command` from its first word, redirections, and known subcommands.
pub(crate) fn classify_command(command: &str) -> Class {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Class::Exec;
    }

    // A file redirection writes, unless it targets /dev/null.
    if redirects_to_file(trimmed) {
        return Class::Write;
    }

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    // Skip leading `NAME=value` assignments.
    let Some(first) = words.iter().find(|word| !word.contains('=')) else {
        return Class::Read;
    };
    let base = first.rsplit('/').next().unwrap_or(first);

    match base {
        "git" => match words.get(1) {
            Some(sub) if GIT_READ_SUBCOMMANDS.contains(sub) => Class::Read,
            _ => Class::Write,
        },
        "cargo" => match words.get(1) {
            Some(sub) if matches!(*sub, "metadata" | "tree") => Class::Read,
            Some(sub) if matches!(*sub, "--version" | "-V") => Class::Read,
            None => Class::Read,
            _ => Class::Exec,
        },
        "sed" => {
            if words
                .iter()
                .any(|word| word.starts_with("-i") || *word == "--in-place")
            {
                Class::Write
            } else {
                Class::Read
            }
        }
        _ if WRITE_COMMANDS.contains(&base) => Class::Write,
        _ if READ_COMMANDS.contains(&base) => Class::Read,
        _ => Class::Exec,
    }
}

/// Whether the command redirects output to a real file.
fn redirects_to_file(command: &str) -> bool {
    let mut rest = command;
    while let Some(index) = rest.find('>') {
        let after = &rest[index + 1..];
        // `>>` is still a write; `2>&1` duplicates a descriptor, skip it.
        let after = after.trim_start_matches('>').trim_start();
        if after.starts_with('&') {
            rest = after;
            continue;
        }
        let target = after.split_whitespace().next().unwrap_or("");
        let target = target.trim_start_matches('>');
        if target.is_empty() || target == "/dev/null" {
            rest = after;
            continue;
        }
        return true;
    }
    false
}

#[cfg(test)]
#[path = "tests/reflex_literal_test.rs"]
mod tests;
