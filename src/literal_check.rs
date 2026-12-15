//! Literal checks for untrusted tool input: shell commands and paths.
//!
//! Every check is a plain character or path-component scan: no regular
//! expressions and no guessing. Input is accepted only when a literal rule
//! says so, so each decision stays readable and testable on its own.

use std::path::{Component, Path};

/// Rejected shell metacharacters (including `|`, so pipelines are disallowed).
const DENY_SHELL_METACHAR_LIST: &[char] = &[
    ';', '&', '|', '<', '>', '$', '`', '(', ')', '{', '}', '~', '\'', '"', '\\', '\n', '\r',
];

/// Programs that must never run (interactive / session-taking).
const INTERACTIVE_COMMAND_LIST: &[&str] = &[
    "nano", "vim", "vi", "emacs", "less", "more", "top", "htop", "ssh", "tmux", "screen",
];

/// Whether a command contains any denied shell metacharacter.
pub(crate) fn has_shell_metachar(command: &str) -> bool {
    command
        .chars()
        .any(|c| DENY_SHELL_METACHAR_LIST.contains(&c))
}

/// A leading `NAME=value` can hijack `PATH` (or another lookup) for the command.
pub(crate) fn has_env_assignment(command: &str) -> bool {
    let head = command.split_whitespace().next().unwrap_or("");
    match head.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// Whether the command's program is an interactive tool.
pub(crate) fn is_interactive_command(command: &str) -> bool {
    command
        .split_whitespace()
        .next()
        .is_some_and(|program| INTERACTIVE_COMMAND_LIST.contains(&program))
}

/// Whether `command` matches one allowlist pattern.
///
/// Matching is always anchored at the start of the command (a leading `^` is
/// accepted for readability). A pattern ending with `$` must cover the whole
/// command, allowing trailing whitespace; any other pattern must end at a word
/// boundary (end of command or whitespace), so `ls` does not match `lsof`.
pub(crate) fn command_matches(command: &str, pattern: &str) -> bool {
    let pattern = pattern.strip_prefix('^').unwrap_or(pattern);
    match pattern.strip_suffix('$') {
        Some(stem) => command
            .strip_prefix(stem)
            .is_some_and(|rest| rest.chars().all(char::is_whitespace)),
        None => command.strip_prefix(pattern).is_some_and(|rest| {
            rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace)
        }),
    }
}

/// Whether `command` matches any pattern of `allowlist`.
pub(crate) fn is_allowed_command(command: &str, allowlist: &[&str]) -> bool {
    allowlist
        .iter()
        .any(|pattern| command_matches(command, pattern))
}

/// Whether a token start (start of text, whitespace, or `=`) precedes `c`.
fn starts_token(prev: Option<char>) -> bool {
    prev.is_none_or(|c| c.is_whitespace() || c == '=')
}

/// Whether the command has a `/` at a token start (an absolute path).
pub(crate) fn has_absolute_path_token(command: &str) -> bool {
    let mut prev = None;
    for c in command.chars() {
        if c == '/' && starts_token(prev) {
            return true;
        }
        prev = Some(c);
    }
    false
}

/// Whether the command has a `..` path token (at a token start or after `/`).
pub(crate) fn has_traversal_token(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    for i in 0..chars.len().saturating_sub(1) {
        if chars[i] != '.' || chars[i + 1] != '.' {
            continue;
        }
        let before = i.checked_sub(1).map(|index| chars[index]);
        let after = chars.get(i + 2).copied();
        let before_token = starts_token(before) || before == Some('/');
        let after_token = after.is_none_or(|c| c.is_whitespace() || c == '/');
        if before_token && after_token {
            return true;
        }
    }
    false
}

/// What a workspace-relative path violates at the literal (lexical) level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathViolation {
    /// A root or prefix component (absolute path).
    Absolute,
    /// `..` takes the path above its starting directory.
    Traversal,
}

/// Lexical check of a workspace-relative path: reject absolute paths and any
/// `..` that would escape the starting directory. Symlinks are not resolved
/// here; callers canonicalize when they reach the filesystem.
pub(crate) fn check_relative_path(path: &str) -> Result<(), PathViolation> {
    let mut depth: i32 = 0;
    for component in Path::new(path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return Err(PathViolation::Absolute),
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
        }
        if depth < 0 {
            return Err(PathViolation::Traversal);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/literal_check_test.rs"]
mod tests;
