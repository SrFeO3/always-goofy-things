//! Git tools backed by `gix` (gitoxide).
//!
//! Read tools expose status, diff, log, show, and branch listing. Write tools
//! update only objects, the index, and refs (branch creation, staging,
//! resetting, unstaging, and committing); the worktree is never modified. The
//! repository is opened with isolated config/attributes/env permissions and
//! with external filter and diff drivers disabled, so no helper programs
//! (clean/smudge/process, textconv, external diff, fsmonitor) are spawned.

use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use gix::bstr::{BStr, BString, ByteSlice};
use serde::Serialize;
use serde_json::{Value, json};

use crate::tools::resolve_workspace_path;

pub(crate) const GIT_TOOL_NAMES: &[&str] = &[
    "repo_status",
    "repo_diff",
    "repo_log",
    "repo_show",
    "repo_list_branches",
    "repo_create_branch",
    "repo_add",
    "repo_reset",
    "repo_restore",
    "repo_commit",
];

/// Local update tools; they need `Class::Write` on the `git` grant.
pub(crate) const GIT_WRITE_TOOL_NAMES: &[&str] = &[
    "repo_create_branch",
    "repo_add",
    "repo_reset",
    "repo_restore",
    "repo_commit",
];

pub(crate) fn is_git_tool(name: &str) -> bool {
    GIT_TOOL_NAMES.contains(&name)
}

pub(crate) struct RepoInfo {
    pub worktree: PathBuf,
    pub prefix: PathBuf,
    /// Whether this repository's local config has `user.name` and `user.email`.
    pub has_identity: bool,
}

struct Repo {
    inner: gix::Repository,
    workspace: PathBuf,
    worktree: PathBuf,
    prefix: PathBuf,
}

/// Return repository information when `root` is inside a supported worktree.
pub(crate) fn probe(root: &Path) -> Option<RepoInfo> {
    open(root).ok().map(|repo| RepoInfo {
        has_identity: local_identity(&repo.inner).is_some(),
        worktree: repo.worktree,
        prefix: repo.prefix,
    })
}

fn filtered_open_options() -> gix::open::Options {
    let mut options = gix::open::Options::default();
    options.permissions.config = gix::open::permissions::Config::isolated();
    options.permissions.attributes = gix::open::permissions::Attributes::isolated();
    options.permissions.env = gix::open::permissions::Environment::isolated();
    // No local/global filter, diff, or fsmonitor drivers can be extracted.
    options.filter_config_section(|_| false)
}

fn meta_open_options() -> gix::open::Options {
    let mut options = gix::open::Options::default();
    options.permissions.config = gix::open::permissions::Config::isolated();
    options.permissions.env = gix::open::permissions::Environment::isolated();
    options
}

fn map_open_error(err: gix::Error) -> anyhow::Error {
    if err.is_unsupported() {
        anyhow!("[GIT_UNSUPPORTED_REPO] {err}")
    } else if err.classify().is_not_found() {
        anyhow!("[GIT_NOT_A_REPO] {err}")
    } else {
        anyhow!("[GIT_INTERNAL_ERROR] {err}")
    }
}

fn open(root: &Path) -> Result<Repo> {
    let workspace = fs::canonicalize(root)
        .map_err(|e| anyhow!("[GIT_NOT_A_REPO] cannot resolve workspace root: {e}"))?;
    let inner = gix::discover_opts(
        &workspace,
        gix::discover::upwards::Options::default(),
        filtered_open_options(),
    )
    .map_err(map_open_error)?;

    let worktree = inner
        .workdir()
        .ok_or_else(|| anyhow!("[GIT_UNSUPPORTED_REPO] bare repositories are not supported"))?;
    let worktree = fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    if !workspace.starts_with(&worktree) {
        return Err(anyhow!(
            "[GIT_WORKTREE_MISMATCH] workspace '{}' is outside worktree '{}'",
            workspace.display(),
            worktree.display()
        ));
    }
    if inner.object_hash() != gix::hash::Kind::Sha1 {
        return Err(anyhow!(
            "[GIT_UNSUPPORTED_REPO] only SHA-1 repositories are supported"
        ));
    }

    let prefix = workspace
        .strip_prefix(&worktree)
        .unwrap_or(Path::new(""))
        .to_path_buf();
    if prefix
        .components()
        .any(|component| component.as_os_str() == ".git")
    {
        return Err(anyhow!(
            "[GIT_WORKTREE_MISMATCH] workspace root must not be inside .git"
        ));
    }

    Ok(Repo {
        inner,
        workspace,
        worktree,
        prefix,
    })
}

fn open_meta(root: &Path) -> Result<gix::Repository> {
    gix::discover_opts(
        root,
        gix::discover::upwards::Options::default(),
        meta_open_options(),
    )
    .map_err(map_open_error)
}

fn internal(err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("[GIT_INTERNAL_ERROR] {err}")
}

fn invalid_args(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("[GIT_INVALID_ARGS] {message}")
}

fn invalid_rev(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("[GIT_INVALID_REV] {message}")
}

fn no_head() -> anyhow::Error {
    anyhow!("[GIT_NO_HEAD] repository has no HEAD commit")
}

fn path_outside(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("[GIT_PATH_OUTSIDE] {message}")
}

fn unsupported_operation(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("[GIT_UNSUPPORTED_OPERATION] {message}")
}

fn sparse_index_error() -> anyhow::Error {
    anyhow!(
        "[GIT_UNSUPPORTED_REPO] sparse-checkout is enabled, so write operations are unavailable. \
         Do not retry: run 'git sparse-checkout disable' or use read-only tools instead."
    )
}

fn identity_missing() -> anyhow::Error {
    anyhow!(
        "[GIT_IDENTITY] user.name and user.email are not set in this repository's local config. \
         Set them with 'git config user.name <name>' and 'git config user.email <email>'."
    )
}

fn nothing_to_commit() -> anyhow::Error {
    anyhow!("[GIT_NOTHING_TO_COMMIT] the index has no staged changes")
}

fn out_of_scope_staged(paths: &[String]) -> anyhow::Error {
    anyhow!(
        "[GIT_OUT_OF_SCOPE_STAGED] the index has staged changes outside the workspace: {}. \
         Commit or unstage them first.",
        paths.join(", ")
    )
}

/// Identity from the repository's local config only. `config_snapshot().string()`
/// bypasses the trust filter, which is what hides filter/diff drivers from us.
fn local_identity(repo: &gix::Repository) -> Option<(String, String)> {
    let snapshot = repo.config_snapshot();
    let name = snapshot.string("user.name")?;
    let email = snapshot.string("user.email")?;
    let name = name.as_bstr().to_str_lossy().trim().to_string();
    let email = email.as_bstr().to_str_lossy().trim().to_string();
    (!name.is_empty() && !email.is_empty()).then_some((name, email))
}

/// Raw `<seconds> <offset>` timestamp for a signature.
fn signature_time() -> String {
    gix::date::Time::now_local_or_utc().format_or_unix(gix::date::time::Format::Raw)
}

fn signature<'a>(name: &'a str, email: &'a str, time: &'a str) -> gix::actor::SignatureRef<'a> {
    gix::actor::SignatureRef {
        name: gix::bstr::BStr::new(name),
        email: gix::bstr::BStr::new(email),
        time,
    }
}

/// Identity used for reflog entries of ref-only operations. Commits require a
/// configured identity; a reset must keep working like `git reset` does.
fn reflog_identity(repo: &gix::Repository) -> (String, String) {
    local_identity(repo).unwrap_or_else(|| {
        (
            "always-goofy-things".to_string(),
            "agent@localhost".to_string(),
        )
    })
}

fn path_to_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn bstr_to_string(value: &BStr) -> String {
    value.to_str_lossy().into_owned()
}

fn short_id(id: gix::hash::ObjectId) -> String {
    id.to_string().chars().take(7).collect()
}

fn mode_kind(mode: gix::index::entry::Mode) -> &'static str {
    if mode.contains(gix::index::entry::Mode::COMMIT) {
        "submodule"
    } else if mode.contains(gix::index::entry::Mode::SYMLINK) {
        "symlink"
    } else {
        "file"
    }
}

fn entry_kind(kind: gix::object::tree::EntryKind) -> &'static str {
    match kind {
        gix::object::tree::EntryKind::Commit => "submodule",
        gix::object::tree::EntryKind::Link => "symlink",
        _ => "file",
    }
}

fn to_entry_kind(mode: gix::index::entry::Mode) -> gix::object::tree::EntryKind {
    if mode.contains(gix::index::entry::Mode::COMMIT) {
        gix::object::tree::EntryKind::Commit
    } else if mode.contains(gix::index::entry::Mode::SYMLINK) {
        gix::object::tree::EntryKind::Link
    } else if mode.contains(gix::index::entry::Mode::FILE_EXECUTABLE) {
        gix::object::tree::EntryKind::BlobExecutable
    } else {
        gix::object::tree::EntryKind::Blob
    }
}

fn mode_octal(kind: gix::object::tree::EntryKind) -> &'static str {
    match kind {
        gix::object::tree::EntryKind::Blob => "100644",
        gix::object::tree::EntryKind::BlobExecutable => "100755",
        gix::object::tree::EntryKind::Link => "120000",
        gix::object::tree::EntryKind::Commit => "160000",
        gix::object::tree::EntryKind::Tree => "040000",
    }
}

fn timestamp_string(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds)
        .map(|timestamp| timestamp.to_string())
        .unwrap_or_default()
}

fn signature_string(signature: &gix::actor::SignatureRef<'_>) -> String {
    format!(
        "{} <{}>",
        signature.name.to_str_lossy().trim(),
        signature.email.to_str_lossy().trim()
    )
}

/// Workspace-relative paths converted to repository-relative literals,
/// plus output conversion and filtering.
struct PathFilter {
    prefix: String,
    requested: Vec<BString>,
}

impl PathFilter {
    fn new(repo: &Repo, paths: &[String]) -> Result<Self> {
        let mut requested = Vec::with_capacity(paths.len());
        for path in paths {
            if path.is_empty() {
                return Err(invalid_args("paths must not contain an empty string"));
            }
            let requested_path = repo_relative_input(repo, path)?;
            if !requested_path.is_empty() {
                requested.push(requested_path);
            }
        }
        Ok(Self {
            prefix: path_to_slash(&repo.prefix),
            requested,
        })
    }

    fn patterns(&self) -> Vec<BString> {
        let mut out = Vec::new();
        if self.requested.is_empty() {
            if self.prefix.is_empty() {
                out.push(BString::from(":(top)"));
            } else {
                out.push(literal_pattern(&self.prefix));
            }
        } else {
            out.extend(
                self.requested
                    .iter()
                    .map(|path| BString::from(format!(":(top,literal){}", path.to_str_lossy()))),
            );
        }
        out
    }

    fn output(&self, repo_path: &BStr) -> Option<String> {
        let value = repo_path.to_str_lossy();
        if self.prefix.is_empty() {
            return (!value.is_empty()).then(|| value.into_owned());
        }
        if value == self.prefix {
            return None;
        }
        let rest = value.strip_prefix(&self.prefix)?;
        let rest = rest.strip_prefix('/')?;
        (!rest.is_empty()).then(|| rest.to_string())
    }

    fn matches(&self, repo_path: &BStr) -> bool {
        if self.output(repo_path).is_none() {
            return false;
        }
        if self.requested.is_empty() {
            return true;
        }
        self.requested.iter().any(|requested| {
            repo_path == requested.as_bstr()
                || repo_path.starts_with(requested.as_bstr())
                    && repo_path
                        .get(requested.len())
                        .is_some_and(|byte| *byte == b'/')
        })
    }
}

fn literal_pattern(path: &str) -> BString {
    BString::from(format!(":(top,literal){}", path))
}

fn repo_relative_input(repo: &Repo, path: &str) -> Result<BString> {
    let absolute = resolve_workspace_path(&repo.workspace, path)
        .map_err(|err| path_outside(format!("'{path}': {err}")))?;
    let relative = absolute
        .strip_prefix(&repo.workspace)
        .map_err(|_| path_outside(format!("'{path}' does not resolve inside the workspace")))?;
    if relative
        .components()
        .any(|component| component.as_os_str() == ".git")
    {
        return Err(path_outside(format!("'{path}' is under .git")));
    }
    let relative = path_to_slash(relative);
    if relative.chars().any(char::is_control) {
        return Err(invalid_args("paths must not contain control characters"));
    }
    let prefix = path_to_slash(&repo.prefix);
    let full = match (prefix.is_empty(), relative.is_empty()) {
        (true, _) => relative,
        (false, true) => prefix,
        (false, false) => format!("{prefix}/{relative}"),
    };
    Ok(BString::from(full))
}

fn parse_optional_string(args: &Value, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid_args(format!("'{key}' must be a string"))),
    }
}

fn parse_required_string(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] {key} is required"))
}

fn parse_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid_args(format!("'{key}' must be a boolean"))),
    }
}

fn parse_paths(args: &Value) -> Result<Vec<String>> {
    match args.get("paths") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            if items.len() > 64 {
                return Err(invalid_args("paths accepts at most 64 entries"));
            }
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| invalid_args("paths entries must be strings"))
                })
                .collect()
        }
        Some(_) => Err(invalid_args("'paths' must be an array of strings")),
    }
}

fn parse_mode(args: &Value, allowed: &[&str], default: &str) -> Result<String> {
    let mode = match args.get("mode") {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err(invalid_args("'mode' must be a string")),
    };
    if !allowed.contains(&mode.as_str()) {
        return Err(invalid_args(format!(
            "mode must be one of: {}",
            allowed.join(", ")
        )));
    }
    Ok(mode)
}

fn parse_limit(args: &Value, default: usize) -> Result<usize> {
    let limit = match args.get("limit") {
        None | Some(Value::Null) => default,
        Some(Value::Number(value)) => value
            .as_u64()
            .map(|value| value as usize)
            .ok_or_else(|| invalid_args("limit must be an integer"))?,
        Some(_) => return Err(invalid_args("limit must be an integer")),
    };
    if !(1..=100).contains(&limit) {
        return Err(invalid_args("limit must be between 1 and 100"));
    }
    Ok(limit)
}

/// Validate a revision spec before handing it to gix.
fn validate_rev(rev: &str, allow_range: bool) -> Result<()> {
    if rev.is_empty() || rev.len() > 256 {
        return Err(invalid_rev("revision must be 1-256 bytes"));
    }
    if rev.starts_with('-') {
        return Err(invalid_rev("revision must not start with '-'"));
    }
    if !rev.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'~' | b'^' | b'-')
    }) {
        return Err(invalid_rev(
            "revision contains unsupported characters (allowed: A-Z a-z 0-9 . _ / ~ ^ -)",
        ));
    }
    let range_count = rev.match_indices("..").count();
    if rev.contains("...") || range_count > 1 {
        return Err(invalid_rev("only A or A..B is supported"));
    }
    if range_count == 1 {
        if !allow_range {
            return Err(invalid_args("revision ranges are not accepted here"));
        }
        let (left, right) = rev.split_once("..").expect("checked above");
        if left.is_empty() || right.is_empty() {
            return Err(invalid_rev("both sides of A..B are required"));
        }
    }
    Ok(())
}

fn split_range(rev: &str) -> Option<(&str, &str)> {
    rev.split_once("..")
}

fn resolve_single<'repo>(repo: &'repo Repo, rev: &str) -> Result<gix::Id<'repo>> {
    validate_rev(rev, false)?;
    repo.inner
        .rev_parse_single(rev)
        .map_err(|err| invalid_rev(format!("'{rev}': {err}")))
}

fn resolve_commit<'repo>(repo: &'repo Repo, rev: &str) -> Result<gix::Commit<'repo>> {
    let id = resolve_single(repo, rev)?;
    id.object()
        .and_then(|object| object.peel_to_commit())
        .map_err(|err| invalid_rev(format!("'{rev}' is not a commit: {err}")))
}

fn resolve_tree<'repo>(repo: &'repo Repo, rev: &str) -> Result<gix::Tree<'repo>> {
    let id = resolve_single(repo, rev)?;
    id.object()
        .and_then(|object| object.peel_to_tree())
        .map_err(|err| invalid_rev(format!("'{rev}' is not a tree-ish: {err}")))
}

fn head_commit_or_error<'repo>(repo: &'repo Repo) -> Result<gix::Commit<'repo>> {
    repo.inner.head_commit().map_err(|_| no_head())
}

#[derive(Serialize)]
struct StatusEntry {
    path: String,
    status: String,
    kind: &'static str,
}

fn push_capped<T>(list: &mut Vec<T>, item: T, truncated: &mut bool) {
    if list.len() < 1000 {
        list.push(item);
    } else {
        *truncated = true;
    }
}

fn conflict_status(conflict: gix::status::plumbing::index_as_worktree::Conflict) -> &'static str {
    use gix::status::plumbing::index_as_worktree::Conflict;
    match conflict {
        Conflict::BothDeleted => "DD",
        Conflict::AddedByUs => "AU",
        Conflict::DeletedByThem => "UD",
        Conflict::AddedByThem => "UA",
        Conflict::DeletedByUs => "DU",
        Conflict::BothAdded => "AA",
        Conflict::BothModified => "UU",
    }
}

fn execute_status(repo: &Repo, args: &Value) -> Result<Value> {
    let paths = parse_paths(args)?;
    let filter = PathFilter::new(repo, &paths)?;

    let head_name = repo.inner.head_name().ok().flatten();
    let head_id = repo.inner.head_id().ok();
    let branch = head_name
        .as_ref()
        .map(|name| bstr_to_string(name.shorten()));
    let detached = head_name.is_none() && head_id.is_some();
    let head = head_id.map(|id| id.detach().to_string());

    let (upstream, ahead, behind) = if !detached {
        upstream_info(&repo.workspace)
    } else {
        (None, None, None)
    };

    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut conflicted = Vec::new();
    let mut untracked = Vec::new();
    let mut truncated = false;

    let iter = repo
        .inner
        .status(gix::progress::Discard)
        .map_err(internal)?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .index_worktree_rewrites(None)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .into_iter(filter.patterns())
        .map_err(internal)?;

    for item in iter {
        let item = item.map_err(internal)?;
        match item {
            gix::status::Item::TreeIndex(change) => {
                if let Some(entry) = staged_entry(change, &filter) {
                    push_capped(&mut staged, entry, &mut truncated);
                }
            }
            gix::status::Item::IndexWorktree(item) => match item {
                gix::status::index_worktree::Item::Modification {
                    entry,
                    rela_path,
                    status,
                    ..
                } => {
                    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
                    match status {
                        EntryStatus::Conflict { summary, .. } => {
                            if filter.matches(rela_path.as_bstr())
                                && let Some(path) = filter.output(rela_path.as_bstr())
                            {
                                push_capped(
                                    &mut conflicted,
                                    StatusEntry {
                                        path,
                                        status: conflict_status(summary).to_string(),
                                        kind: mode_kind(entry.mode),
                                    },
                                    &mut truncated,
                                );
                            }
                        }
                        EntryStatus::Change(Change::Removed) => {
                            push_unstaged(
                                &mut unstaged,
                                &filter,
                                rela_path.as_bstr(),
                                "D",
                                mode_kind(entry.mode),
                                &mut truncated,
                            );
                        }
                        EntryStatus::Change(Change::Type { worktree_mode }) => {
                            push_unstaged(
                                &mut unstaged,
                                &filter,
                                rela_path.as_bstr(),
                                "T",
                                mode_kind(worktree_mode),
                                &mut truncated,
                            );
                        }
                        EntryStatus::Change(Change::Modification { .. }) => {
                            push_unstaged(
                                &mut unstaged,
                                &filter,
                                rela_path.as_bstr(),
                                "M",
                                mode_kind(entry.mode),
                                &mut truncated,
                            );
                        }
                        EntryStatus::Change(Change::SubmoduleModification(_)) => {
                            push_unstaged(
                                &mut unstaged,
                                &filter,
                                rela_path.as_bstr(),
                                "M",
                                "submodule",
                                &mut truncated,
                            );
                        }
                        EntryStatus::IntentToAdd => {
                            push_unstaged(
                                &mut unstaged,
                                &filter,
                                rela_path.as_bstr(),
                                "A",
                                mode_kind(entry.mode),
                                &mut truncated,
                            );
                        }
                        EntryStatus::NeedsUpdate(_) => {}
                    }
                }
                gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                    if entry.status != gix::dir::entry::Status::Untracked {
                        continue;
                    }
                    if matches!(
                        entry.disk_kind,
                        Some(gix::dir::entry::Kind::Directory)
                            | Some(gix::dir::entry::Kind::Repository)
                    ) {
                        continue;
                    }
                    let kind = match entry.disk_kind {
                        Some(gix::dir::entry::Kind::Symlink) => "symlink",
                        _ => "file",
                    };
                    if filter.matches(entry.rela_path.as_bstr())
                        && let Some(path) = filter.output(entry.rela_path.as_bstr())
                    {
                        push_capped(
                            &mut untracked,
                            StatusEntry {
                                path,
                                status: "?".to_string(),
                                kind,
                            },
                            &mut truncated,
                        );
                    }
                }
                gix::status::index_worktree::Item::Rewrite { .. } => {}
            },
        }
    }

    for list in [&mut staged, &mut unstaged, &mut conflicted, &mut untracked] {
        list.sort_by(|a, b| a.path.cmp(&b.path));
    }

    Ok(json!({
        "branch": branch,
        "detached": detached,
        "head": head,
        "upstream": upstream,
        "ahead": ahead,
        "behind": behind,
        "staged": staged,
        "unstaged": unstaged,
        "conflicted": conflicted,
        "untracked": untracked,
        "truncated": truncated,
    }))
}

fn push_unstaged(
    list: &mut Vec<StatusEntry>,
    filter: &PathFilter,
    rela_path: &BStr,
    status: &str,
    kind: &'static str,
    truncated: &mut bool,
) {
    if !filter.matches(rela_path) {
        return;
    }
    if let Some(path) = filter.output(rela_path) {
        push_capped(
            list,
            StatusEntry {
                path,
                status: status.to_string(),
                kind,
            },
            truncated,
        );
    }
}

fn staged_entry(change: gix::diff::index::Change, filter: &PathFilter) -> Option<StatusEntry> {
    use gix::diff::index::Change;
    let (location, status, kind) = match change {
        Change::Addition {
            location,
            entry_mode,
            ..
        } => (location, "A", mode_kind(entry_mode)),
        Change::Deletion {
            location,
            entry_mode,
            ..
        } => (location, "D", mode_kind(entry_mode)),
        Change::Modification {
            location,
            entry_mode,
            ..
        } => (location, "M", mode_kind(entry_mode)),
        Change::Rewrite { location, copy, .. } => (location, if copy { "C" } else { "R" }, "file"),
    };
    if !filter.matches(location.as_bstr()) {
        return None;
    }
    Some(StatusEntry {
        path: filter.output(location.as_bstr())?,
        status: status.to_string(),
        kind,
    })
}

fn upstream_info(root: &Path) -> (Option<String>, Option<u32>, Option<u32>) {
    let Ok(meta) = open_meta(root) else {
        return (None, None, None);
    };
    let Ok(Some(head_name)) = meta.head_name() else {
        return (None, None, None);
    };
    let Some(Ok(tracking)) =
        meta.branch_remote_tracking_ref_name(head_name.as_ref(), gix::remote::Direction::Fetch)
    else {
        return (None, None, None);
    };
    let name = bstr_to_string(tracking.shorten());
    let Ok(head_id) = meta.head_id() else {
        return (Some(name), None, None);
    };
    let Ok(reference) = meta.find_reference(tracking.as_bstr()) else {
        return (Some(name), None, None);
    };
    let Some(upstream_id) = reference.try_id() else {
        return (Some(name), None, None);
    };
    match meta.ahead_behind_counts(head_id.detach(), upstream_id.detach()) {
        Ok(counts) => (
            Some(name),
            Some(counts.ahead as u32),
            Some(counts.behind as u32),
        ),
        Err(_) => (Some(name), None, None),
    }
}

#[derive(Clone)]
struct RawChange {
    path: BString,
    status: &'static str,
    kind: &'static str,
    old: Option<(gix::hash::ObjectId, gix::object::tree::EntryKind)>,
    new: Option<(Option<gix::hash::ObjectId>, gix::object::tree::EntryKind)>,
    patchable: bool,
}

fn execute_diff(repo: &Repo, args: &Value, max_bytes: usize) -> Result<Value> {
    let paths = parse_paths(args)?;
    let staged = parse_bool(args, "staged", false)?;
    let rev = parse_optional_string(args, "rev")?;
    let mode = parse_mode(args, &["patch", "stat", "name"], "patch")?;
    if staged && rev.is_some() {
        return Err(invalid_args("'staged' and 'rev' cannot be combined"));
    }
    let filter = PathFilter::new(repo, &paths)?;

    let (changes, worktree) = if let Some(rev) = rev {
        validate_rev(&rev, true)?;
        if rev == "HEAD" && repo.inner.head_id().is_err() {
            return Err(no_head());
        }
        if let Some((left, right)) = split_range(&rev) {
            let old_tree = resolve_tree(repo, left)?;
            let new_tree = resolve_tree(repo, right)?;
            (tree_changes(repo, Some(&old_tree), &new_tree)?, false)
        } else {
            let tree = resolve_tree(repo, &rev)?;
            let index = repo.inner.index_from_tree(&tree.id).map_err(internal)?;
            let current_index = repo.inner.index_or_empty().map_err(internal)?;
            (
                worktree_changes(
                    repo,
                    Some(&filter),
                    Some(index.into()),
                    Some(&current_index),
                )?,
                true,
            )
        }
    } else if staged {
        let index = repo.inner.index_or_empty().map_err(internal)?;
        (staged_changes(repo, &index)?, false)
    } else {
        (worktree_changes(repo, Some(&filter), None, None)?, true)
    };

    render_diff(repo, changes, &filter, &mode, worktree, max_bytes)
}

fn render_diff(
    repo: &Repo,
    changes: Vec<RawChange>,
    filter: &PathFilter,
    mode: &str,
    worktree: bool,
    max_bytes: usize,
) -> Result<Value> {
    let mut changes = changes;
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    let roots = if worktree {
        gix::diff::blob::pipeline::WorktreeRoots {
            old_root: None,
            new_root: Some(repo.worktree.clone()),
        }
    } else {
        gix::diff::blob::pipeline::WorktreeRoots::default()
    };
    let mut platform = repo
        .inner
        .diff_resource_cache(gix::diff::blob::pipeline::Mode::ToGit, roots)
        .map_err(internal)?;

    let mut files = Vec::new();
    let mut patch = String::new();
    let mut truncated = false;
    let mut patch_full = false;

    for change in changes {
        if files.len() >= 1000 {
            truncated = true;
            break;
        }
        if !filter.matches(change.path.as_bstr()) {
            continue;
        }
        let Some(path) = filter.output(change.path.as_bstr()) else {
            continue;
        };
        if !change.patchable {
            files.push(json!({
                "path": path,
                "status": change.status,
                "kind": change.kind,
            }));
            continue;
        }
        if mode == "name" {
            files.push(json!({
                "path": path,
                "status": change.status,
                "kind": change.kind,
            }));
            continue;
        }

        let rendered = render_file_patch(repo, &mut platform, &change, max_bytes)?;
        let mut file = json!({
            "path": path,
            "status": change.status,
            "kind": change.kind,
        });
        if mode == "stat" {
            if rendered.binary {
                file["binary"] = json!(true);
            } else {
                file["additions"] = json!(rendered.additions);
                file["deletions"] = json!(rendered.deletions);
            }
        } else if rendered.binary {
            file["binary"] = json!(true);
        }
        files.push(file);

        if mode == "patch" && !patch_full && !rendered.binary && !rendered.text.is_empty() {
            let remaining = max_bytes.saturating_sub(patch.len());
            if max_bytes > 0 && remaining == 0 {
                truncated = true;
                patch_full = true;
                continue;
            }
            let (piece, cut) = truncate_lines(&rendered.text, remaining, max_bytes > 0);
            patch.push_str(&rendered.text[..piece]);
            if cut {
                truncated = true;
                patch_full = true;
            }
        }
    }

    let mut result = json!({
        "mode": mode,
        "files": files,
        "truncated": truncated,
    });
    if mode == "patch" {
        result["patch"] = json!(patch);
    }
    Ok(result)
}

struct RenderedPatch {
    text: String,
    additions: u32,
    deletions: u32,
    binary: bool,
}

fn change_blob_too_large(repo: &Repo, change: &RawChange, max_bytes: usize) -> bool {
    use gix::odb::Header;

    let old = change.old.and_then(|(id, _)| {
        repo.inner
            .objects
            .try_header(&id)
            .ok()
            .flatten()
            .map(|header| header.size())
    });
    let new = match change.new {
        Some((Some(id), _)) => repo
            .inner
            .objects
            .try_header(&id)
            .ok()
            .flatten()
            .map(|header| header.size()),
        Some((None, _)) => {
            let path = change.path.to_str_lossy();
            fs::symlink_metadata(repo.worktree.join(path.as_ref()))
                .ok()
                .map(|metadata| metadata.len())
        }
        None => None,
    };
    old.is_some_and(|size| size > max_bytes as u64)
        || new.is_some_and(|size| size > max_bytes as u64)
}

fn render_file_patch(
    repo: &Repo,
    platform: &mut gix::diff::blob::Platform,
    change: &RawChange,
    max_bytes: usize,
) -> Result<RenderedPatch> {
    use gix::diff::blob::platform::prepare_diff::Operation;

    let mut rendered = RenderedPatch {
        text: String::new(),
        additions: 0,
        deletions: 0,
        binary: false,
    };
    if max_bytes > 0 && change_blob_too_large(repo, change, max_bytes) {
        rendered.binary = true;
        return Ok(rendered);
    }

    platform.clear_resource_cache_keep_allocation();
    let fallback = change
        .new
        .as_ref()
        .map(|(_, kind)| *kind)
        .or_else(|| change.old.as_ref().map(|(_, kind)| *kind))
        .unwrap_or(gix::object::tree::EntryKind::Blob);

    let old_mode = change
        .old
        .as_ref()
        .map(|(_, kind)| *kind)
        .unwrap_or(fallback);
    match change.old {
        Some((id, kind)) => platform.set_resource(
            Some(id),
            kind,
            change.path.as_bstr(),
            gix::diff::blob::ResourceKind::OldOrSource,
            &repo.inner.objects,
        ),
        None => platform.set_resource(
            None,
            old_mode,
            change.path.as_bstr(),
            gix::diff::blob::ResourceKind::OldOrSource,
            &repo.inner.objects,
        ),
    }
    .map_err(internal)?;

    let new_mode = change
        .new
        .as_ref()
        .map(|(_, kind)| *kind)
        .unwrap_or(fallback);
    match change.new {
        Some((Some(id), kind)) => platform.set_resource(
            Some(id),
            kind,
            change.path.as_bstr(),
            gix::diff::blob::ResourceKind::NewOrDestination,
            &repo.inner.objects,
        ),
        Some((None, kind)) => platform.set_resource(
            None,
            kind,
            change.path.as_bstr(),
            gix::diff::blob::ResourceKind::NewOrDestination,
            &repo.inner.objects,
        ),
        None => platform.set_resource(
            None,
            new_mode,
            change.path.as_bstr(),
            gix::diff::blob::ResourceKind::NewOrDestination,
            &repo.inner.objects,
        ),
    }
    .map_err(internal)?;

    let outcome = platform.prepare_diff().map_err(internal)?;
    let (algorithm, text_change) = match outcome.operation {
        Operation::InternalDiff { algorithm, change } => (algorithm, change),
        Operation::SourceOrDestinationIsBinary | Operation::ExternalCommand { .. } => {
            rendered.binary = true;
            return Ok(rendered);
        }
        Operation::NeitherExists => return Ok(rendered),
    };

    let input = text_change.patch_input();
    let diff = gix::diff::blob::diff_with_slider_heuristics(algorithm, &input);
    rendered.additions = diff.count_additions();
    rendered.deletions = diff.count_removals();
    let consumer = gix::diff::blob::unified_diff::ConsumeBinaryHunk::new(String::new(), "\n");
    match gix::diff::blob::UnifiedDiff::new(
        &diff,
        &input,
        consumer,
        gix::diff::blob::unified_diff::ContextSize::symmetrical(3),
    )
    .consume()
    {
        Ok(hunks) => {
            rendered.text = patch_header(change, &hunks);
        }
        Err(_) => rendered.binary = true,
    }
    Ok(rendered)
}

fn patch_header(change: &RawChange, hunks: &str) -> String {
    let path = change.path.to_str_lossy();
    let mut out = format!("diff --git a/{path} b/{path}\n");
    match change.status {
        "A" => {
            if let Some((_, kind)) = change.new {
                out.push_str(&format!("new file mode {}\n", mode_octal(kind)));
            }
            out.push_str("--- /dev/null\n");
            out.push_str(&format!("+++ b/{path}\n"));
        }
        "D" => {
            if let Some((_, kind)) = change.old {
                out.push_str(&format!("deleted file mode {}\n", mode_octal(kind)));
            }
            out.push_str(&format!("--- a/{path}\n"));
            out.push_str("+++ /dev/null\n");
        }
        _ => {
            if let (Some((_, old_kind)), Some((_, new_kind))) = (change.old, change.new)
                && old_kind != new_kind
            {
                out.push_str(&format!("old mode {}\n", mode_octal(old_kind)));
                out.push_str(&format!("new mode {}\n", mode_octal(new_kind)));
            }
            out.push_str(&format!("--- a/{path}\n"));
            out.push_str(&format!("+++ b/{path}\n"));
        }
    }
    if !hunks.is_empty() {
        out.push_str(hunks);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn truncate_lines(text: &str, max_bytes: usize, capped: bool) -> (usize, bool) {
    if !capped || text.len() <= max_bytes {
        return (text.len(), false);
    }
    let end = text
        .as_bytes()
        .get(..max_bytes)
        .map(|bytes| {
            bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map(|index| index + 1)
                .unwrap_or(0)
        })
        .unwrap_or(0);
    (end, true)
}

fn worktree_changes(
    repo: &Repo,
    filter: Option<&PathFilter>,
    index: Option<gix::worktree::IndexPersistedOrInMemory>,
    staged_inventory: Option<&gix::index::State>,
) -> Result<Vec<RawChange>> {
    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};

    let mut platform = repo
        .inner
        .status(gix::progress::Discard)
        .map_err(internal)?
        .index_worktree_rewrites(None)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled);
    if let Some(index) = index {
        platform = platform.index(index);
    }
    let iter = platform
        .into_index_worktree_iter(filter.map(PathFilter::patterns).unwrap_or_default())
        .map_err(internal)?;

    let mut out = Vec::new();
    for item in iter {
        let item = item.map_err(internal)?;
        match item {
            gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                // `rev=A` compares A to the worktree. Files the user staged
                // after A are tracked by the current index and must appear as
                // additions; genuinely untracked files stay out of diff.
                let Some(inventory) = staged_inventory else {
                    continue;
                };
                if entry.status != gix::dir::entry::Status::Untracked
                    || matches!(
                        entry.disk_kind,
                        Some(gix::dir::entry::Kind::Directory)
                            | Some(gix::dir::entry::Kind::Repository)
                    )
                    || !filter.is_none_or(|filter| filter.matches(entry.rela_path.as_bstr()))
                {
                    continue;
                }
                let Some(index_entry) = inventory.entry_by_path(entry.rela_path.as_bstr()) else {
                    continue;
                };
                out.push(RawChange {
                    path: entry.rela_path,
                    status: "A",
                    kind: mode_kind(index_entry.mode),
                    old: None,
                    new: Some((None, to_entry_kind(index_entry.mode))),
                    patchable: !index_entry.mode.contains(gix::index::entry::Mode::COMMIT),
                });
            }
            gix::status::index_worktree::Item::Modification {
                entry,
                rela_path,
                status,
                ..
            } => {
                if let Some(filter) = filter
                    && !filter.matches(rela_path.as_bstr())
                {
                    continue;
                }
                let (status, old, new, kind, patchable) = match status {
                    EntryStatus::Conflict { .. } => ("U", None, None, "file", false),
                    EntryStatus::Change(Change::Removed) => (
                        "D",
                        Some((entry.id, to_entry_kind(entry.mode))),
                        None,
                        mode_kind(entry.mode),
                        !entry.mode.contains(gix::index::entry::Mode::COMMIT),
                    ),
                    EntryStatus::Change(Change::Type { worktree_mode }) => (
                        "T",
                        Some((entry.id, to_entry_kind(entry.mode))),
                        Some((None, to_entry_kind(worktree_mode))),
                        mode_kind(worktree_mode),
                        !entry.mode.contains(gix::index::entry::Mode::COMMIT)
                            && !worktree_mode.contains(gix::index::entry::Mode::COMMIT),
                    ),
                    EntryStatus::Change(Change::Modification { .. }) => (
                        "M",
                        Some((entry.id, to_entry_kind(entry.mode))),
                        Some((None, to_entry_kind(entry.mode))),
                        mode_kind(entry.mode),
                        !entry.mode.contains(gix::index::entry::Mode::COMMIT),
                    ),
                    EntryStatus::Change(Change::SubmoduleModification(_)) => {
                        ("M", None, None, "submodule", false)
                    }
                    EntryStatus::IntentToAdd => (
                        "A",
                        None,
                        Some((None, to_entry_kind(entry.mode))),
                        mode_kind(entry.mode),
                        !entry.mode.contains(gix::index::entry::Mode::COMMIT),
                    ),
                    EntryStatus::NeedsUpdate(_) => continue,
                };
                out.push(RawChange {
                    path: rela_path,
                    status,
                    kind,
                    old,
                    new,
                    patchable,
                });
            }
            gix::status::index_worktree::Item::Rewrite { .. } => {}
        }
    }
    Ok(out)
}

fn staged_changes(repo: &Repo, index: &gix::index::File) -> Result<Vec<RawChange>> {
    use gix::diff::index::ChangeRef;

    let head_tree = repo.inner.head_tree_id_or_empty().map_err(internal)?;
    let mut pathspec = repo
        .inner
        .pathspec(
            false,
            [BString::from(":(top)")],
            false,
            index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
        )
        .map_err(internal)?;
    let mut out = Vec::new();
    repo.inner
        .tree_index_status(
            &head_tree,
            index,
            Some(&mut pathspec),
            gix::status::tree_index::TrackRenames::Disabled,
            |change, _, _| {
                let raw = match change {
                    ChangeRef::Addition {
                        location,
                        entry_mode,
                        id,
                        ..
                    } => RawChange {
                        path: BString::from(location.as_ref()),
                        status: "A",
                        kind: mode_kind(entry_mode),
                        old: None,
                        new: Some((
                            Some(gix::hash::ObjectId::from(id.as_ref())),
                            to_entry_kind(entry_mode),
                        )),
                        patchable: !entry_mode.contains(gix::index::entry::Mode::COMMIT),
                    },
                    ChangeRef::Deletion {
                        location,
                        entry_mode,
                        id,
                        ..
                    } => RawChange {
                        path: BString::from(location.as_ref()),
                        status: "D",
                        kind: mode_kind(entry_mode),
                        old: Some((
                            gix::hash::ObjectId::from(id.as_ref()),
                            to_entry_kind(entry_mode),
                        )),
                        new: None,
                        patchable: !entry_mode.contains(gix::index::entry::Mode::COMMIT),
                    },
                    ChangeRef::Modification {
                        location,
                        previous_entry_mode,
                        previous_id,
                        entry_mode,
                        id,
                        ..
                    } => RawChange {
                        path: BString::from(location.as_ref()),
                        status: "M",
                        kind: mode_kind(entry_mode),
                        old: Some((
                            gix::hash::ObjectId::from(previous_id.as_ref()),
                            to_entry_kind(previous_entry_mode),
                        )),
                        new: Some((
                            Some(gix::hash::ObjectId::from(id.as_ref())),
                            to_entry_kind(entry_mode),
                        )),
                        patchable: !entry_mode.contains(gix::index::entry::Mode::COMMIT)
                            && !previous_entry_mode.contains(gix::index::entry::Mode::COMMIT),
                    },
                    ChangeRef::Rewrite {
                        location,
                        entry_mode,
                        id,
                        ..
                    } => RawChange {
                        path: BString::from(location.as_ref()),
                        status: "R",
                        kind: mode_kind(entry_mode),
                        old: Some((
                            gix::hash::ObjectId::from(id.as_ref()),
                            to_entry_kind(entry_mode),
                        )),
                        new: Some((
                            Some(gix::hash::ObjectId::from(id.as_ref())),
                            to_entry_kind(entry_mode),
                        )),
                        patchable: false,
                    },
                };
                out.push(raw);
                Ok(ControlFlow::Continue(()))
            },
        )
        .map_err(internal)?;
    Ok(out)
}

fn tree_changes(
    repo: &Repo,
    old_tree: Option<&gix::Tree<'_>>,
    new_tree: &gix::Tree<'_>,
) -> Result<Vec<RawChange>> {
    use gix::object::tree::diff::ChangeDetached;

    let changes = repo
        .inner
        .diff_tree_to_tree(
            old_tree,
            Some(new_tree),
            Some(gix::diff::Options::default()),
        )
        .map_err(internal)?;
    let mut out = Vec::new();
    for change in changes {
        match change {
            ChangeDetached::Addition {
                entry_mode,
                id,
                location,
                ..
            } => out.push(RawChange {
                path: location,
                status: "A",
                kind: entry_kind(gix::object::tree::EntryKind::from(entry_mode)),
                old: None,
                new: Some((Some(id), gix::object::tree::EntryKind::from(entry_mode))),
                patchable: gix::object::tree::EntryKind::from(entry_mode)
                    != gix::object::tree::EntryKind::Commit,
            }),
            ChangeDetached::Deletion {
                entry_mode,
                id,
                location,
                ..
            } => out.push(RawChange {
                path: location,
                status: "D",
                kind: entry_kind(gix::object::tree::EntryKind::from(entry_mode)),
                old: Some((id, gix::object::tree::EntryKind::from(entry_mode))),
                new: None,
                patchable: gix::object::tree::EntryKind::from(entry_mode)
                    != gix::object::tree::EntryKind::Commit,
            }),
            ChangeDetached::Modification {
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
                location,
            } => out.push(RawChange {
                path: location,
                status: "M",
                kind: entry_kind(gix::object::tree::EntryKind::from(entry_mode)),
                old: Some((
                    previous_id,
                    gix::object::tree::EntryKind::from(previous_entry_mode),
                )),
                new: Some((Some(id), gix::object::tree::EntryKind::from(entry_mode))),
                patchable: gix::object::tree::EntryKind::from(entry_mode)
                    != gix::object::tree::EntryKind::Commit
                    && gix::object::tree::EntryKind::from(previous_entry_mode)
                        != gix::object::tree::EntryKind::Commit,
            }),
            ChangeDetached::Rewrite {
                source_location,
                source_entry_mode,
                source_id,
                entry_mode,
                id,
                location,
                copy,
                ..
            } => {
                out.push(RawChange {
                    path: source_location,
                    status: "D",
                    kind: entry_kind(gix::object::tree::EntryKind::from(source_entry_mode)),
                    old: Some((
                        source_id,
                        gix::object::tree::EntryKind::from(source_entry_mode),
                    )),
                    new: None,
                    patchable: gix::object::tree::EntryKind::from(source_entry_mode)
                        != gix::object::tree::EntryKind::Commit,
                });
                out.push(RawChange {
                    path: location,
                    status: if copy { "C" } else { "A" },
                    kind: entry_kind(gix::object::tree::EntryKind::from(entry_mode)),
                    old: None,
                    new: Some((Some(id), gix::object::tree::EntryKind::from(entry_mode))),
                    patchable: gix::object::tree::EntryKind::from(entry_mode)
                        != gix::object::tree::EntryKind::Commit,
                });
            }
        }
    }
    Ok(out)
}

fn execute_log(repo: &Repo, args: &Value) -> Result<Value> {
    let rev = parse_optional_string(args, "rev")?;
    let path = parse_optional_string(args, "path")?;
    let grep = parse_optional_string(args, "grep")?;
    let all = parse_bool(args, "all", false)?;
    let limit = parse_limit(args, 20)?;
    if all && rev.is_some() {
        return Err(invalid_args("'all' and 'rev' cannot be combined"));
    }
    if let Some(grep) = &grep
        && (grep.is_empty() || grep.len() > 128)
    {
        return Err(invalid_args("grep must be 1-128 bytes"));
    }
    let repo_path = match path.as_deref() {
        Some(path) => {
            let path = repo_relative_input(repo, path)?;
            (!path.is_empty()).then_some(path)
        }
        None => None,
    };

    let (tips, hidden) = if all {
        (local_branch_tips(repo)?, Vec::new())
    } else if let Some(rev) = rev {
        validate_rev(&rev, true)?;
        if let Some((left, right)) = split_range(&rev) {
            let left = resolve_commit(repo, left)?;
            let right = resolve_commit(repo, right)?;
            (vec![right.id().detach()], vec![left.id().detach()])
        } else {
            (vec![resolve_commit(repo, &rev)?.id().detach()], Vec::new())
        }
    } else {
        (vec![head_commit_or_error(repo)?.id().detach()], Vec::new())
    };

    let mut walk = repo
        .inner
        .rev_walk(tips)
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::revision::walk::CommitTimeOrder::NewestFirst,
        ));
    if !hidden.is_empty() {
        walk = walk.with_hidden(hidden);
    }
    let walk = walk.all().map_err(internal)?;

    let mut commits = Vec::new();
    let mut truncated = false;
    for info in walk {
        let info = info.map_err(internal)?;
        let commit = info.object().map_err(internal)?;
        if let Some(grep) = &grep {
            let message = commit.message_raw_sloppy().to_str_lossy();
            if !message.contains(grep) {
                continue;
            }
        }
        if let Some(path) = &repo_path
            && !commit_changes_path(&commit, path.as_bstr())?
        {
            continue;
        }
        if commits.len() >= limit {
            truncated = true;
            break;
        }
        let author = commit.author().map_err(internal)?;
        let seconds = author.time().map(|time| time.seconds).unwrap_or(0);
        let message = commit.message_raw_sloppy().to_str_lossy();
        let subject = message.lines().next().unwrap_or("").to_string();
        commits.push(json!({
            "sha": commit.id.to_string(),
            "short": short_id(commit.id),
            "author": signature_string(&author),
            "date": timestamp_string(seconds),
            "subject": subject,
        }));
    }

    Ok(json!({
        "commits": commits,
        "truncated": truncated,
    }))
}

fn local_branch_tips(repo: &Repo) -> Result<Vec<gix::hash::ObjectId>> {
    let mut out = Vec::new();
    for reference in repo
        .inner
        .references()
        .map_err(internal)?
        .local_branches()
        .map_err(internal)?
    {
        let reference = reference.map_err(internal)?;
        if let Some(id) = reference.try_id() {
            out.push(id.detach());
        }
    }
    Ok(out)
}

fn commit_changes_path(commit: &gix::Commit<'_>, path: &BStr) -> Result<bool> {
    let path_string = path.to_str_lossy().into_owned();
    let path = Path::new(&path_string);
    let current = commit
        .tree()
        .map_err(internal)?
        .lookup_entry_by_path(path)
        .map_err(internal)?
        .map(|entry| (entry.id(), entry.mode()));
    let parent = match commit.parent_ids().next() {
        Some(parent) => {
            let parent = parent.object().map_err(internal)?.into_commit();
            let tree = parent.tree().map_err(internal)?;
            tree.lookup_entry_by_path(path)
                .map_err(internal)?
                .map(|entry| (entry.id(), entry.mode()))
        }
        None => None,
    };
    Ok(current != parent)
}

fn execute_show(repo: &Repo, args: &Value, max_bytes: usize) -> Result<Value> {
    let rev = parse_required_string(args, "rev")?;
    let path = parse_optional_string(args, "path")?;
    let mode = parse_mode(args, &["full", "stat"], "full")?;
    validate_rev(&rev, false)?;

    let id = match repo.inner.rev_parse_single(rev.as_str()) {
        Ok(id) => id,
        Err(err) => {
            if rev == "HEAD" && repo.inner.head_id().is_err() {
                return Err(no_head());
            }
            return Err(invalid_rev(format!("'{rev}': {err}")));
        }
    };
    let commit = id
        .object()
        .and_then(|object| object.peel_to_commit())
        .map_err(|err| invalid_rev(format!("'{rev}' is not a commit: {err}")))?;

    let author = commit.author().map_err(internal)?;
    let committer = commit.committer().map_err(internal)?;
    let seconds = author.time().map(|time| time.seconds).unwrap_or(0);
    let message = commit.message_raw_sloppy().to_str_lossy();
    let (subject, body) = split_message(&message);

    let parent_count = commit.parent_ids().count();
    let mut files = Vec::new();
    let mut patch = String::new();
    let mut truncated = false;
    let mut patch_full = false;

    if parent_count <= 1 {
        let new_tree = commit.tree().map_err(internal)?;
        let parent_tree = if parent_count == 1 {
            let parent = commit
                .parent_ids()
                .next()
                .expect("checked above")
                .object()
                .map_err(internal)?
                .into_commit();
            Some(parent.tree().map_err(internal)?)
        } else {
            None
        };
        let mut changes = tree_changes(repo, parent_tree.as_ref(), &new_tree)?;
        if let Some(path) = path.as_deref() {
            let requested = repo_relative_input(repo, path)?;
            if !requested.is_empty() {
                changes.retain(|change| {
                    change.path == requested
                        || (change.path.starts_with(&requested)
                            && change
                                .path
                                .get(requested.len())
                                .is_some_and(|byte| *byte == b'/'))
                });
            }
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        let filter = PathFilter::new(repo, &[])?;
        let roots = gix::diff::blob::pipeline::WorktreeRoots::default();
        let mut platform = repo
            .inner
            .diff_resource_cache(gix::diff::blob::pipeline::Mode::ToGit, roots)
            .map_err(internal)?;
        for change in changes {
            if files.len() >= 1000 {
                truncated = true;
                break;
            }
            if !filter.matches(change.path.as_bstr()) {
                continue;
            }
            let Some(output_path) = filter.output(change.path.as_bstr()) else {
                continue;
            };
            if !change.patchable {
                files.push(json!({
                    "path": output_path,
                    "status": change.status,
                    "kind": change.kind,
                }));
                continue;
            }
            let rendered = render_file_patch(repo, &mut platform, &change, max_bytes)?;
            let mut file = json!({
                "path": output_path,
                "status": change.status,
                "kind": change.kind,
            });
            if rendered.binary {
                file["binary"] = json!(true);
            } else {
                file["additions"] = json!(rendered.additions);
                file["deletions"] = json!(rendered.deletions);
            }
            files.push(file);
            if mode == "full" && !patch_full && !rendered.binary && !rendered.text.is_empty() {
                let remaining = max_bytes.saturating_sub(patch.len());
                if max_bytes > 0 && remaining == 0 {
                    truncated = true;
                    patch_full = true;
                    continue;
                }
                let (piece, cut) = truncate_lines(&rendered.text, remaining, max_bytes > 0);
                patch.push_str(&rendered.text[..piece]);
                if cut {
                    truncated = true;
                    patch_full = true;
                }
            }
        }
    }

    let (body, body_cut) = truncate_text(&body, max_bytes);
    truncated |= body_cut;

    let mut result = json!({
        "sha": commit.id.to_string(),
        "short": short_id(commit.id),
        "author": signature_string(&author),
        "committer": signature_string(&committer),
        "date": timestamp_string(seconds),
        "subject": subject,
        "body": body,
        "files": files,
        "truncated": truncated,
    });
    if mode == "full" && parent_count <= 1 {
        result["patch"] = json!(patch);
    }
    Ok(result)
}

fn split_message(message: &str) -> (String, String) {
    let mut lines = message.lines();
    let subject = lines.next().unwrap_or("").to_string();
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    (subject, body)
}

fn truncate_text(text: &str, max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 || text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn execute_list_branches(repo: &Repo) -> Result<Value> {
    let current = repo
        .inner
        .head_name()
        .ok()
        .flatten()
        .map(|name| bstr_to_string(name.shorten()));
    let mut branches = Vec::new();
    let mut truncated = false;
    for reference in repo
        .inner
        .references()
        .map_err(internal)?
        .local_branches()
        .map_err(internal)?
    {
        let reference = reference.map_err(internal)?;
        if branches.len() >= 1000 {
            truncated = true;
            break;
        }
        let name = bstr_to_string(reference.name().shorten());
        let Some(id) = reference.try_id() else {
            continue;
        };
        let is_current = current.as_deref() == Some(name.as_str());
        branches.push(json!({
            "name": name,
            "sha": id.detach().to_string(),
            "current": is_current,
        }));
    }
    branches.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });
    Ok(json!({
        "current": current,
        "branches": branches,
        "truncated": truncated,
    }))
}

/// A staged entry collected before the index is mutated.
struct StagedFile {
    path: BString,
    stat: gix::index::entry::Stat,
    id: gix::hash::ObjectId,
    mode: gix::index::entry::Mode,
}

/// Whether `path` is `prefix` itself or below it (`prefix` is repo-relative).
fn under(path: &BStr, prefix: &BStr) -> bool {
    if prefix.is_empty() {
        return !path.is_empty();
    }
    path == prefix || (path.starts_with(prefix) && path.get(prefix.len()) == Some(&b'/'))
}

/// Repository-relative path rendered workspace-relative, or `None` when the
/// path is the workspace root itself.
fn output_path(repo: &Repo, repo_path: &BStr) -> Option<String> {
    let prefix = path_to_slash(&repo.prefix);
    if prefix.is_empty() {
        return (!repo_path.is_empty()).then(|| repo_path.to_str_lossy().into_owned());
    }
    let value = repo_path.to_str_lossy();
    let rest = value.strip_prefix(prefix.as_str())?.strip_prefix('/')?;
    (!rest.is_empty()).then(|| rest.to_string())
}

fn parse_required_paths(args: &Value) -> Result<Vec<String>> {
    let items = match args.get("paths") {
        None | Some(Value::Null) => return Err(anyhow!("[MISSING_PARAMETER] paths is required")),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(invalid_args("'paths' must be an array of strings")),
    };
    if items.is_empty() {
        return Err(invalid_args("paths must not be empty"));
    }
    if items.len() > 64 {
        return Err(invalid_args("paths accepts at most 64 entries"));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let path = item
            .as_str()
            .ok_or_else(|| invalid_args("paths entries must be strings"))?;
        if path.is_empty() {
            return Err(invalid_args("paths must not contain an empty string"));
        }
        if path.chars().any(char::is_control) {
            return Err(invalid_args("paths must not contain control characters"));
        }
        out.push(path.to_string());
    }
    Ok(out)
}

/// Resolve a workspace-relative path without following a trailing symlink, so
/// staging a link records the link itself even if it points outside.
fn resolve_add_path(workspace: &Path, path: &str) -> Result<PathBuf> {
    let mut depth: i32 = 0;
    for component in Path::new(path).components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                return Err(path_outside(format!("'{path}' is absolute")));
            }
            std::path::Component::ParentDir => depth -= 1,
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => {}
        }
        if depth < 0 {
            return Err(path_outside(format!("'{path}' escapes the workspace")));
        }
    }

    let absolute = workspace.join(path);
    let resolved = match absolute
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
    {
        Some(parent) => parent.join(absolute.file_name().unwrap_or_default()),
        None => absolute,
    };
    if !resolved.starts_with(workspace) {
        return Err(path_outside(format!(
            "'{path}' resolves outside the workspace"
        )));
    }
    Ok(resolved)
}

/// Convert a resolved workspace path to the repository-relative form used by
/// the index, validating `.git` access.
fn repo_path_for(repo: &Repo, absolute: &Path, label: &str) -> Result<BString> {
    let relative = absolute
        .strip_prefix(&repo.workspace)
        .map_err(|_| path_outside(format!("'{label}' resolves outside the workspace")))?;
    if relative
        .components()
        .any(|component| component.as_os_str() == ".git")
    {
        return Err(path_outside(format!("'{label}' is under .git")));
    }
    let relative = path_to_slash(relative);
    let prefix = path_to_slash(&repo.prefix);
    let full = match (prefix.is_empty(), relative.is_empty()) {
        (true, _) => relative,
        (false, true) => prefix,
        (false, false) => format!("{prefix}/{relative}"),
    };
    if full.is_empty() {
        return Err(invalid_args(format!("'{label}' is the workspace root")));
    }
    Ok(BString::from(full))
}

/// Resolve a repo-relative path against the worktree without following its
/// final component. Intermediate symlinks are resolved and must stay inside.
fn checked_worktree_path(repo: &Repo, repo_path: &str) -> Result<PathBuf> {
    let absolute = repo.worktree.join(Path::new(repo_path));
    let resolved = match absolute
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
    {
        Some(parent) => parent.join(absolute.file_name().unwrap_or_default()),
        None => absolute.clone(),
    };
    if !resolved.starts_with(&repo.worktree) {
        return Err(path_outside(format!(
            "'{repo_path}' resolves outside the worktree"
        )));
    }
    Ok(absolute)
}

fn write_index(index: &mut gix::index::File) -> Result<()> {
    index
        .write(
            gix::index::write::Options::default(),
            gix_fs::SharedPermissions::Umask,
        )
        .map_err(internal)
}

/// Worktree bytes for an index entry: the link target for symlinks.
fn read_worktree_entry(path: &Path, mode: gix::index::entry::Mode) -> Result<Vec<u8>> {
    if mode.contains(gix::index::entry::Mode::SYMLINK) {
        let target = fs::read_link(path).map_err(internal)?;
        Ok(path_bytes(&target))
    } else {
        read_regular_file(path)
    }
}

/// Read a regular file without following a symlink that replaced it after the
/// `lstat`. On Unix the opened inode must match the verified one.
fn read_regular_file(path: &Path) -> Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        let expected = fs::symlink_metadata(path).map_err(internal)?;
        let mut file = fs::File::open(path).map_err(internal)?;
        let opened = file.metadata().map_err(internal)?;
        if expected.dev() != opened.dev() || expected.ino() != opened.ino() {
            return Err(path_outside(format!(
                "'{}' changed while reading",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(internal)?;
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        if fs::symlink_metadata(path)
            .map_err(internal)?
            .file_type()
            .is_symlink()
        {
            return Err(path_outside(format!(
                "'{}' is a symlink; it is not followed",
                path.display()
            )));
        }
        fs::read(path).map_err(internal)
    }
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().replace('\\', "/").into_bytes()
}

fn entry_mode(metadata: &gix::index::fs::Metadata) -> gix::index::entry::Mode {
    if metadata.is_symlink() {
        gix::index::entry::Mode::SYMLINK
    } else if cfg!(unix) && metadata.is_executable() {
        gix::index::entry::Mode::FILE_EXECUTABLE
    } else {
        gix::index::entry::Mode::FILE
    }
}

fn conflict_paths(index: &gix::index::File, repo: &Repo) -> Vec<String> {
    let backing = index.path_backing();
    let mut out: Vec<String> = index
        .entries()
        .iter()
        .filter(|entry| entry.stage() != gix::index::entry::Stage::Unconflicted)
        .filter_map(|entry| output_path(repo, entry.path_in(backing)))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Build a tree object from the given index, without touching the worktree.
fn build_tree(repo: &Repo, index: &gix::index::File) -> Result<gix::hash::ObjectId> {
    let empty = repo.inner.empty_tree();
    let mut editor = repo.inner.edit_tree(empty.id).map_err(internal)?;
    let backing = index.path_backing();
    for entry in index.entries() {
        if entry.mode.is_sparse() {
            return Err(sparse_index_error());
        }
        let path = entry.path_in(backing).to_str_lossy().into_owned();
        editor
            .upsert(path.as_str(), to_entry_kind(entry.mode), entry.id)
            .map_err(internal)?;
    }
    let id = editor.write().map_err(internal)?;
    Ok(id.detach())
}

/// Stage tracked modifications, type changes, mode changes, and deletions
/// under `prefix` (the `git commit -a` subset). Returns whether anything
/// changed.
fn stage_tracked_changes(repo: &Repo, index: &mut gix::index::File, prefix: &BStr) -> Result<bool> {
    let entries: Vec<(BString, gix::hash::ObjectId, gix::index::entry::Mode)> = {
        let backing = index.path_backing();
        index
            .entries()
            .iter()
            .filter(|entry| entry.stage() == gix::index::entry::Stage::Unconflicted)
            // Submodule (gitlink) entries point at a directory on disk; they are
            // neither modifications nor deletions for `commit -a`.
            .filter(|entry| !entry.mode.contains(gix::index::entry::Mode::COMMIT))
            .filter(|entry| under(entry.path_in(backing), prefix))
            .map(|entry| (BString::from(entry.path_in(backing)), entry.id, entry.mode))
            .collect()
    };

    let mut changed = false;
    let mut removals = Vec::new();
    for (path, old_id, old_mode) in entries {
        // Index paths come from the repository, not from this call: re-check
        // containment because a parent directory may have become a symlink.
        let worktree_path = checked_worktree_path(repo, &path.to_str_lossy())?;
        let metadata = match gix::index::fs::Metadata::from_path_no_follow(&worktree_path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                removals.push(path);
                changed = true;
                continue;
            }
            Err(err) => return Err(internal(format!("'{}': {err}", path.to_str_lossy()))),
        };
        if !metadata.is_file() && !metadata.is_symlink() {
            removals.push(path);
            changed = true;
            continue;
        }
        let mode = entry_mode(&metadata);
        let bytes = read_worktree_entry(&worktree_path, mode)?;
        let id = repo.inner.write_blob(&bytes).map_err(internal)?.detach();
        if id == old_id && mode == old_mode {
            continue;
        }
        let stat = gix::index::entry::Stat::from_fs(&metadata).map_err(internal)?;
        if let Some(entry) = index
            .entry_mut_by_path_and_stage(path.as_bstr(), gix::index::entry::Stage::Unconflicted)
        {
            entry.id = id;
            entry.mode = mode;
            entry.stat = stat;
            changed = true;
        }
    }
    for path in removals {
        index.remove_entries(|_, candidate, _| candidate == path.as_bstr());
    }
    Ok(changed)
}

fn execute_add(repo: &Repo, args: &Value) -> Result<Value> {
    let paths = parse_required_paths(args)?;
    let mut index = repo
        .inner
        .index_or_load_from_head_or_empty()
        .map_err(internal)?
        .into_owned();
    if index.is_sparse() {
        return Err(sparse_index_error());
    }

    let known: std::collections::BTreeSet<BString> = {
        let backing = index.path_backing();
        index
            .entries()
            .iter()
            .map(|entry| BString::from(entry.path_in(backing)))
            .collect()
    };
    let mut excludes = repo
        .inner
        .excludes(
            &index,
            None,
            gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        )
        .map_err(internal)?;

    let mut staged: Vec<StagedFile> = Vec::new();
    let mut removed: Vec<BString> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for path in &paths {
        let absolute = resolve_add_path(&repo.workspace, path)?;
        let repo_path = repo_path_for(repo, &absolute, path)?;
        if !seen.insert(repo_path.clone()) {
            continue;
        }
        let tracked = known.contains(&repo_path);
        let worktree_path = repo
            .worktree
            .join(Path::new(repo_path.to_str_lossy().as_ref()));
        let metadata = match gix::index::fs::Metadata::from_path_no_follow(&worktree_path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if tracked {
                    removed.push(repo_path);
                    continue;
                }
                return Err(invalid_args(format!(
                    "'{path}' does not exist and is not tracked"
                )));
            }
            Err(err) => return Err(internal(format!("'{path}': {err}"))),
        };
        if metadata.is_dir() {
            return Err(invalid_args(format!(
                "'{path}' is a directory; list files with list_directory first"
            )));
        }
        if !metadata.is_file() && !metadata.is_symlink() {
            return Err(invalid_args(format!(
                "'{path}' is not a regular file or symlink"
            )));
        }
        if !tracked {
            let excluded = excludes
                .at_path(Path::new(repo_path.to_str_lossy().as_ref()), None)
                .map_err(internal)?
                .is_excluded();
            if excluded {
                return Err(invalid_args(format!("'{path}' is ignored by .gitignore")));
            }
        }
        let mode = entry_mode(&metadata);
        let bytes = read_worktree_entry(&worktree_path, mode)?;
        let id = repo.inner.write_blob(&bytes).map_err(internal)?.detach();
        let stat = gix::index::entry::Stat::from_fs(&metadata).map_err(internal)?;
        staged.push(StagedFile {
            path: repo_path,
            stat,
            id,
            mode,
        });
    }
    drop(excludes);

    for item in &staged {
        index.remove_entries(|_, candidate, _| candidate == item.path.as_bstr());
        index.dangerously_push_entry(
            item.stat,
            item.id,
            gix::index::entry::Flags::from_stage(gix::index::entry::Stage::Unconflicted),
            item.mode,
            item.path.as_bstr(),
        );
    }
    for path in &removed {
        index.remove_entries(|_, candidate, _| candidate == path.as_bstr());
    }
    index.sort_entries();
    write_index(&mut index)?;

    let mut staged_out: Vec<String> = staged
        .iter()
        .filter_map(|item| output_path(repo, item.path.as_bstr()))
        .collect();
    staged_out.sort();
    let mut removed_out: Vec<String> = removed
        .iter()
        .filter_map(|path| output_path(repo, path.as_bstr()))
        .collect();
    removed_out.sort();
    Ok(json!({
        "staged": staged_out,
        "removed": removed_out,
        "truncated": false,
    }))
}

fn execute_restore(repo: &Repo, args: &Value) -> Result<Value> {
    let paths = parse_required_paths(args)?;
    if !parse_bool(args, "staged", false)? {
        return Err(unsupported_operation(
            "restoring the worktree is not supported yet; pass staged=true to unstage",
        ));
    }
    let source = parse_optional_string(args, "source")?.unwrap_or_else(|| "HEAD".to_string());
    let commit = match resolve_commit(repo, &source) {
        Ok(commit) => commit,
        Err(err) => {
            if source == "HEAD" && repo.inner.head_id().is_err() {
                return Err(no_head());
            }
            return Err(err);
        }
    };
    let tree_id = commit.tree_id().map_err(internal)?;

    let mut index = repo
        .inner
        .index_or_load_from_head_or_empty()
        .map_err(internal)?
        .into_owned();
    if index.is_sparse() {
        return Err(sparse_index_error());
    }
    let source_index = repo.inner.index_from_tree(&tree_id).map_err(internal)?;

    let mut requested = Vec::new();
    for path in &paths {
        let absolute = resolve_add_path(&repo.workspace, path)?;
        requested.push(repo_path_for(repo, &absolute, path)?);
    }

    let source_entries: Vec<StagedFile> = {
        let backing = source_index.path_backing();
        // Overlapping requested paths (a directory and a file inside it) must
        // not push the same entry twice.
        let mut entries = std::collections::BTreeMap::new();
        for entry in source_index.entries() {
            let path = entry.path_in(backing);
            if requested.iter().any(|req| under(path, req.as_bstr())) {
                entries.insert(
                    BString::from(path),
                    StagedFile {
                        path: BString::from(path),
                        stat: entry.stat,
                        id: entry.id,
                        mode: entry.mode,
                    },
                );
            }
        }
        entries.into_values().collect()
    };
    let current_paths: Vec<BString> = {
        let backing = index.path_backing();
        index
            .entries()
            .iter()
            .map(|entry| BString::from(entry.path_in(backing)))
            .filter(|path| {
                requested
                    .iter()
                    .any(|req| under(path.as_bstr(), req.as_bstr()))
            })
            .collect()
    };
    if source_entries.is_empty() && current_paths.is_empty() {
        return Err(invalid_args(
            "nothing to restore for the given paths; check them with repo_status or repo_diff",
        ));
    }

    for path in &current_paths {
        index.remove_entries(|_, candidate, _| candidate == path.as_bstr());
    }
    for entry in &source_entries {
        index.dangerously_push_entry(
            entry.stat,
            entry.id,
            gix::index::entry::Flags::from_stage(gix::index::entry::Stage::Unconflicted),
            entry.mode,
            entry.path.as_bstr(),
        );
    }
    index.sort_entries();
    write_index(&mut index)?;

    let mut restored: Vec<String> = current_paths
        .iter()
        .chain(source_entries.iter().map(|entry| &entry.path))
        .filter_map(|path| output_path(repo, path.as_bstr()))
        .collect();
    restored.sort();
    restored.dedup();
    Ok(json!({
        "source": commit.id.to_string(),
        "staged": true,
        "restored": restored,
        "truncated": false,
    }))
}

fn execute_commit(repo: &Repo, args: &Value) -> Result<Value> {
    const TYPES: &[&str] = &[
        "feat", "fix", "refactor", "docs", "test", "chore", "perf", "build", "ci", "style",
    ];
    let kind = parse_required_string(args, "type")?;
    if !TYPES.contains(&kind.as_str()) {
        return Err(invalid_args(format!(
            "type must be one of: {}",
            TYPES.join(", ")
        )));
    }
    let message = parse_required_string(args, "message")?;
    let message = message.trim();
    if message.is_empty()
        || message.contains('\n')
        || message.len() > 200
        || message.chars().any(char::is_control)
    {
        return Err(invalid_args(
            "message must be a single line of 1-200 bytes without control characters",
        ));
    }
    let stage_all = parse_bool(args, "stage_all", false)?;

    let mut index = repo
        .inner
        .index_or_load_from_head_or_empty()
        .map_err(internal)?
        .into_owned();
    if index.is_sparse() {
        return Err(sparse_index_error());
    }
    let conflicts = conflict_paths(&index, repo);
    if !conflicts.is_empty() {
        return Err(unsupported_operation(format!(
            "unmerged paths: {}. Resolve them, stage the result with repo_add, then retry.",
            conflicts.join(", ")
        )));
    }

    let prefix = BString::from(path_to_slash(&repo.prefix));
    let staged_before = staged_changes(repo, &index)?;
    if let Some(change) = staged_before
        .iter()
        .find(|change| !under(change.path.as_bstr(), prefix.as_bstr()))
    {
        let path = output_path(repo, change.path.as_bstr())
            .unwrap_or_else(|| change.path.to_str_lossy().into_owned());
        return Err(out_of_scope_staged(&[path]));
    }

    let mut changed = !staged_before.is_empty();
    let mut staged_now = false;
    if stage_all {
        staged_now = stage_tracked_changes(repo, &mut index, prefix.as_bstr())?;
        changed |= staged_now;
    }
    if !changed {
        return Err(nothing_to_commit());
    }

    // Validation failures must not leave staged changes behind.
    let (name, email) = local_identity(&repo.inner).ok_or_else(identity_missing)?;
    if staged_now {
        write_index(&mut index)?;
    }

    let parent_id = repo.inner.head_id().ok().map(|id| id.detach());
    let parent_tree = match parent_id {
        Some(id) => Some(
            repo.inner
                .find_object(id)
                .map_err(internal)?
                .into_commit()
                .tree()
                .map_err(internal)?,
        ),
        None => None,
    };
    let tree_id = build_tree(repo, &index)?;

    let time = signature_time();
    let actor = signature(&name, &email, &time);
    let head = gix::refs::FullName::try_from("HEAD").map_err(internal)?;
    let subject = format!("[AI] {kind}: {message}");
    // Git stores commit messages newline-terminated.
    let body = format!("{subject}\n");
    let parents: Vec<gix::hash::ObjectId> = parent_id.into_iter().collect();
    let commit_id = repo
        .inner
        .commit_as(actor, actor, head, body, tree_id, parents)
        .map_err(internal)?
        .detach();

    let new_tree = repo.inner.find_tree(tree_id).map_err(internal)?;
    let mut changes = tree_changes(repo, parent_tree.as_ref(), &new_tree)?;
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    let mut files = Vec::new();
    let mut truncated = false;
    for change in changes {
        if !under(change.path.as_bstr(), prefix.as_bstr()) {
            continue;
        }
        let Some(path) = output_path(repo, change.path.as_bstr()) else {
            continue;
        };
        if files.len() >= 1000 {
            truncated = true;
            break;
        }
        files.push(json!({
            "path": path,
            "status": change.status,
            "kind": change.kind,
        }));
    }

    let branch = repo
        .inner
        .head_name()
        .ok()
        .flatten()
        .map(|name| bstr_to_string(name.shorten()));
    Ok(json!({
        "sha": commit_id.to_string(),
        "short": short_id(commit_id),
        "type": kind,
        "subject": subject,
        "branch": branch,
        "files": files,
        "truncated": truncated,
    }))
}

fn execute_reset(repo: &Repo, args: &Value) -> Result<Value> {
    if args.get("paths").is_some_and(|value| !value.is_null()) {
        return Err(unsupported_operation(
            "'paths' is not supported; reset works on the whole index",
        ));
    }
    let mode = match args.get("mode") {
        None | Some(Value::Null) => "mixed",
        Some(Value::String(value)) => match value.as_str() {
            "soft" | "mixed" => value.as_str(),
            "hard" => return Err(unsupported_operation("reset --hard is not supported")),
            _ => return Err(invalid_args("mode must be \"soft\" or \"mixed\"")),
        },
        Some(_) => return Err(invalid_args("'mode' must be a string")),
    };
    let rev = parse_optional_string(args, "rev")?.unwrap_or_else(|| "HEAD".to_string());
    let commit = match resolve_commit(repo, &rev) {
        Ok(commit) => commit,
        Err(err) => {
            if rev == "HEAD" && repo.inner.head_id().is_err() {
                return Err(no_head());
            }
            return Err(err);
        }
    };
    let target = commit.id;
    let previous = repo.inner.head_id().ok().map(|id| id.detach());

    let index = repo
        .inner
        .index_or_load_from_head_or_empty()
        .map_err(internal)?
        .into_owned();
    if index.is_sparse() {
        return Err(sparse_index_error());
    }
    if mode == "mixed" {
        let prefix = BString::from(path_to_slash(&repo.prefix));
        let staged = staged_changes(repo, &index)?;
        if let Some(change) = staged
            .iter()
            .find(|change| !under(change.path.as_bstr(), prefix.as_bstr()))
        {
            let path = output_path(repo, change.path.as_bstr())
                .unwrap_or_else(|| change.path.to_str_lossy().into_owned());
            return Err(out_of_scope_staged(&[path]));
        }
        let tree_id = commit.tree_id().map_err(internal)?;
        let mut new_index = repo.inner.index_from_tree(&tree_id).map_err(internal)?;
        write_index(&mut new_index)?;
    }

    let (name, email) = reflog_identity(&repo.inner);
    let time = signature_time();
    let actor = signature(&name, &email, &time);
    let head = gix::refs::FullName::try_from("HEAD").map_err(internal)?;
    let symbolic = repo.inner.head_name().ok().flatten().is_some();
    let expected = match previous {
        Some(id) => {
            gix::refs::transaction::PreviousValue::MustExistAndMatch(gix::refs::Target::Object(id))
        }
        None => gix::refs::transaction::PreviousValue::MustNotExist,
    };
    let edit = gix::refs::transaction::RefEdit::update(
        head,
        gix::refs::Target::Object(target),
        expected,
        format!("reset: moving to {rev}"),
    )
    .with_deref(symbolic);
    repo.inner
        .edit_references_as(Some(edit), Some(actor))
        .map_err(internal)?;

    Ok(json!({
        "mode": mode,
        "rev": target.to_string(),
        "previous_head": previous.map(|id| id.to_string()),
        "head": target.to_string(),
    }))
}

fn validate_branch_name(name: &str) -> Result<gix::refs::FullName> {
    let invalid = name.is_empty()
        || name == "HEAD"
        || name == "@"
        || name.starts_with("refs/heads/")
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with(".lock")
        || name.contains("//")
        || name.contains("..")
        || name.chars().any(|character| {
            character.is_control() || matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        });
    if invalid {
        return Err(invalid_args(format!("'{name}' is not a valid branch name")));
    }
    let full = format!("refs/heads/{name}");
    gix::refs::FullName::try_from(full.as_str())
        .map_err(|_| invalid_args(format!("'{name}' is not a valid branch name")))
}

fn execute_create_branch(repo: &Repo, args: &Value) -> Result<Value> {
    let name = parse_required_string(args, "name")?;
    let start_point =
        parse_optional_string(args, "start_point")?.unwrap_or_else(|| "HEAD".to_string());
    let switch = parse_bool(args, "switch", false)?;
    let full = validate_branch_name(&name)?;

    let commit = match resolve_commit(repo, &start_point) {
        Ok(commit) => commit,
        Err(err) => {
            if start_point == "HEAD" && repo.inner.head_id().is_err() {
                return Err(no_head());
            }
            return Err(err);
        }
    };
    let target = commit.id;
    if repo.inner.find_reference(full.as_bstr()).is_ok() {
        return Err(invalid_args(format!("branch '{name}' already exists")));
    }

    let mut edits = vec![gix::refs::transaction::RefEdit::update(
        full.clone(),
        gix::refs::Target::Object(target),
        gix::refs::transaction::PreviousValue::MustNotExist,
        format!("branch: Created from {start_point}"),
    )];

    let mut switched = false;
    if switch {
        let head_id = repo.inner.head_id().ok().map(|id| id.detach());
        if head_id != Some(target) {
            return Err(unsupported_operation(
                "switch=true requires start_point to resolve to the current HEAD",
            ));
        }
        let head_name = repo.inner.head_name().ok().flatten();
        let expected = match &head_name {
            Some(head) => gix::refs::Target::Symbolic(head.clone()),
            None => gix::refs::Target::Object(target),
        };
        edits.push(gix::refs::transaction::RefEdit::update(
            gix::refs::FullName::try_from("HEAD").map_err(internal)?,
            gix::refs::Target::Symbolic(full),
            gix::refs::transaction::PreviousValue::MustExistAndMatch(expected),
            format!("checkout: moving to {name}"),
        ));
        switched = true;
    }

    let (user, email) = reflog_identity(&repo.inner);
    let time = signature_time();
    let actor = signature(&user, &email, &time);
    repo.inner
        .edit_references_as(edits, Some(actor))
        .map_err(internal)?;

    Ok(json!({
        "name": name,
        "sha": target.to_string(),
        "switched": switched,
    }))
}

pub(crate) fn execute(name: &str, args: &Value, root: &Path, max_bytes: usize) -> Result<Value> {
    let repo = open(root)?;
    match name {
        "repo_status" => execute_status(&repo, args),
        "repo_diff" => execute_diff(&repo, args, max_bytes),
        "repo_log" => execute_log(&repo, args),
        "repo_show" => execute_show(&repo, args, max_bytes),
        "repo_list_branches" => execute_list_branches(&repo),
        "repo_create_branch" => execute_create_branch(&repo, args),
        "repo_add" => execute_add(&repo, args),
        "repo_reset" => execute_reset(&repo, args),
        "repo_restore" => execute_restore(&repo, args),
        "repo_commit" => execute_commit(&repo, args),
        _ => Err(anyhow!("[INVALID_TOOL] Unknown git tool: {name}")),
    }
}

#[cfg(test)]
#[path = "tests/tools_git_test.rs"]
mod tests;
