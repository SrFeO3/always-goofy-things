//! File and path access policy for all tools and job checks.
//!
//! Resolves workspace-relative and repository-relative paths with literal
//! checks, symlink-safe containment, and application-private or secret path
//! exclusion (`.ssh`, `.env`, `.env.*`, `.envrc`). `.git` is rejected on user
//! paths but read-only tools may inspect it; git write tools update only `.git`
//! internals through gix, never worktree files.

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, anyhow};

/// Resolved root and the application-private roots excluded from tool access.
pub(crate) struct PathPolicy {
    root: PathBuf,
    private_roots: Vec<PathBuf>,
}

impl PathPolicy {
    /// Build a policy for `root` (workspace root or repository worktree).
    pub(crate) fn for_root(root: &Path) -> Self {
        Self::with_private_roots(root, app_private_roots())
    }

    /// Build a policy with explicit private roots.
    pub(crate) fn with_private_roots(root: &Path, private_roots: Vec<PathBuf>) -> Self {
        Self {
            root: fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
            private_roots,
        }
    }

    /// Resolve a read-only workspace path; `.git` may be inspected.
    pub(crate) fn resolve_read(&self, path: &str) -> Result<PathBuf> {
        self.resolve_under_root(path, true, false)
    }

    /// Resolve a user workspace path; `.git` is always rejected.
    pub(crate) fn resolve_user(&self, path: &str) -> Result<PathBuf> {
        self.resolve_under_root(path, true, true)
    }

    /// Like [`resolve_user`](Self::resolve_user) but leaves a trailing symlink
    /// unresolved, so callers such as `repo_add` see the link itself.
    pub(crate) fn resolve_user_no_follow(&self, path: &str) -> Result<PathBuf> {
        self.resolve_under_root(path, false, true)
    }

    fn resolve_under_root(
        &self,
        path: &str,
        follow_final: bool,
        reject_git: bool,
    ) -> Result<PathBuf> {
        check_literal_relative_path(path)?;
        let resolved = resolve_in_root(&self.root, path, follow_final)?;
        if has_secret_component(Path::new(path))
            || has_secret_component(&resolved)
            || (!follow_final
                && fs::canonicalize(&resolved)
                    .ok()
                    .is_some_and(|target| has_secret_component(&target)))
        {
            return Err(anyhow!(
                "[SECURITY_VIOLATION] Path must not reference secret paths (.ssh, .env, .env.*, .envrc)."
            ));
        }
        if !self.private_roots.is_empty() && is_path_under_roots(&resolved, &self.private_roots) {
            return Err(anyhow!(
                "[SECURITY_VIOLATION] '{}' is in an application-private directory.",
                path
            ));
        }
        if reject_git && (has_git_component(Path::new(path)) || has_git_component(&resolved)) {
            return Err(anyhow!("[SECURITY_VIOLATION] Path must not be under .git."));
        }
        Ok(resolved)
    }

    /// Whether an absolute path is under an app-private root or secret path.
    pub(crate) fn excludes_abs(&self, path: &Path) -> bool {
        is_path_under_roots(path, &self.private_roots) || has_secret_component(path)
    }

    /// Whether a root-relative user file path is excluded: app-private root,
    /// secret, `.git`, or a non-normal component.
    pub(crate) fn excludes_user_relative(&self, relative: &Path) -> bool {
        if !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return true;
        }
        has_git_component(relative)
            || has_secret_component(relative)
            || self.excludes_abs(&self.root.join(relative))
    }
}

/// Resolve a read-only workspace path to an absolute path, enforcing the same
/// containment policy as the tools: relative only, no escaping `..`, and every
/// resolved step must stay under `root` (symlinks are resolved). `.git` may be
/// inspected. Missing files are allowed as long as their existing ancestor
/// resolves inside `root`.
pub(crate) fn resolve_read_path(root: &Path, path: &str) -> Result<PathBuf> {
    PathPolicy::for_root(root).resolve_read(path)
}

/// Resolve a user workspace path to an absolute path. `.git` is always
/// rejected.
pub(crate) fn resolve_user_path(root: &Path, path: &str) -> Result<PathBuf> {
    PathPolicy::for_root(root).resolve_user(path)
}

/// Like [`resolve_user_path`] but leaves the final component unresolved, so
/// callers that record or inspect a trailing symlink see the link itself.
pub(crate) fn resolve_user_path_no_follow(root: &Path, path: &str) -> Result<PathBuf> {
    PathPolicy::for_root(root).resolve_user_no_follow(path)
}

/// Validate a path for a read-only tool inside `root`; `.git` may be inspected.
pub(crate) fn validate_read_path(root: &Path, path: &str) -> Result<()> {
    resolve_read_path(root, path).map(|_| ())
}

/// Validate a path for a write tool inside `root`; `.git` is always rejected.
pub(crate) fn validate_write_path(root: &Path, path: &str) -> Result<()> {
    resolve_user_path(root, path).map(|_| ())
}

/// Whether `path` contains a `.git` component.
pub(crate) fn has_git_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == OsStr::new(".git")))
}

/// Secret file/directory name (`.ssh`, `.env`, `.env.*`, `.envrc`), matched
/// ASCII case-insensitively.
fn is_secret_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name.eq_ignore_ascii_case(".ssh")
        || name.eq_ignore_ascii_case(".env")
        || name.eq_ignore_ascii_case(".envrc")
        || (name.len() >= 5 && name.as_bytes()[..5].eq_ignore_ascii_case(b".env."))
}

/// Whether `path` contains a secret component.
fn has_secret_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if is_secret_name(name)))
}

/// Whether the workspace contains an application-private directory (for
/// Python mount confinement).
pub(crate) fn workspace_contains_app_private(workspace: &Path) -> bool {
    workspace_contains_roots(workspace, &app_private_roots())
}

fn canonicalize_with_missing(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = path;
    loop {
        let Some(name) = probe.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            return path.to_path_buf();
        };
        if let Ok(canonical) = fs::canonicalize(parent) {
            let mut out = canonical;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return out;
        }
        probe = parent;
    }
}

fn private_roots_from(paths: &crate::app_dirs::Paths) -> Vec<PathBuf> {
    [&paths.config_dir, &paths.data_dir, &paths.state_dir]
        .into_iter()
        .map(|dir| canonicalize_with_missing(dir))
        .collect()
}

/// Application-private roots (config, data, state, KB/logs/sessions).
fn app_private_roots() -> Vec<PathBuf> {
    match crate::app_dirs::get() {
        Ok(paths) => private_roots_from(&paths),
        Err(_) => Vec::new(),
    }
}

/// Whether `path` is under any of `roots` (both already absolute; entry paths
/// from tool walkers are built from resolved workspace paths).
fn is_path_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

fn workspace_contains_roots(workspace: &Path, roots: &[PathBuf]) -> bool {
    let workspace = canonicalize_with_missing(workspace);
    roots
        .iter()
        .any(|root| root.starts_with(&workspace) || workspace.starts_with(root))
}

fn check_literal_relative_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(anyhow!("[INVALID_ARGUMENTS] Path must not be empty."));
    }
    match crate::literal_check::check_relative_path(path) {
        Ok(()) => Ok(()),
        Err(crate::literal_check::PathViolation::Absolute) => Err(anyhow!(
            "[SECURITY_VIOLATION] Absolute paths are forbidden."
        )),
        Err(crate::literal_check::PathViolation::Traversal) => Err(anyhow!(
            "[SECURITY_VIOLATION] Directory traversal outside workspace is forbidden."
        )),
    }
}

/// Resolve `path` under `root` one component at a time. Every existing prefix
/// is canonicalized and checked against `root`, so a symlink anywhere in the
/// path (including above not-yet-existing components) cannot escape.
fn resolve_in_root(root_canon: &Path, path: &str, follow_final: bool) -> Result<PathBuf> {
    let components: Vec<Component<'_>> = Path::new(path).components().collect();
    let last = components.len().saturating_sub(1);
    let mut current = root_canon.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
                if !current.starts_with(root_canon) {
                    return Err(anyhow!(
                        "[SECURITY_VIOLATION] Directory traversal outside workspace is forbidden."
                    ));
                }
            }
            Component::Normal(name) => {
                current.push(name);
                if index == last && !follow_final {
                    continue;
                }
                if let Ok(canonical) = fs::canonicalize(&current) {
                    if !canonical.starts_with(root_canon) {
                        return Err(anyhow!(
                            "[SECURITY_VIOLATION] Path resolves outside the workspace: '{}'",
                            path
                        ));
                    }
                    current = canonical;
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(anyhow!(
                    "[SECURITY_VIOLATION] Absolute paths are forbidden."
                ));
            }
        }
    }
    if !current.starts_with(root_canon) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Path resolves outside the workspace: '{}'",
            path
        ));
    }
    Ok(current)
}

#[cfg(test)]
#[path = "tests/path_policy_test.rs"]
mod tests;
