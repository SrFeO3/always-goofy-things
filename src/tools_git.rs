//! Read-only git tools backed by `gix` (gitoxide).
//!
//! Exposes status, diff, log, show, and branch listing. The repository is
//! opened with isolated config/attributes/env permissions and with external
//! filter and diff drivers disabled, so worktree comparisons never spawn helper
//! programs (clean/smudge/process, textconv, external diff, fsmonitor).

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
];

pub(crate) fn is_git_tool(name: &str) -> bool {
    GIT_TOOL_NAMES.contains(&name)
}

pub(crate) struct RepoInfo {
    pub worktree: PathBuf,
    pub prefix: PathBuf,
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
        (staged_changes(repo)?, false)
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

fn staged_changes(repo: &Repo) -> Result<Vec<RawChange>> {
    use gix::diff::index::ChangeRef;

    let head_tree = repo.inner.head_tree_id_or_empty().map_err(internal)?;
    let index = repo.inner.index_or_empty().map_err(internal)?;
    let mut pathspec = repo
        .inner
        .pathspec(
            false,
            [BString::from(":(top)")],
            false,
            &index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
        )
        .map_err(internal)?;
    let mut out = Vec::new();
    repo.inner
        .tree_index_status(
            &head_tree,
            &index,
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

pub(crate) fn execute(name: &str, args: &Value, root: &Path, max_bytes: usize) -> Result<Value> {
    let repo = open(root)?;
    match name {
        "repo_status" => execute_status(&repo, args),
        "repo_diff" => execute_diff(&repo, args, max_bytes),
        "repo_log" => execute_log(&repo, args),
        "repo_show" => execute_show(&repo, args, max_bytes),
        "repo_list_branches" => execute_list_branches(&repo),
        _ => Err(anyhow!("[INVALID_TOOL] Unknown git tool: {name}")),
    }
}

#[cfg(test)]
#[path = "tests/tools_git_test.rs"]
mod tests;
