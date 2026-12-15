//! Predefined development commands (`execute_dev_command`).
//!
//! The argv is fixed by the user; the LLM only picks an `action` (and, for
//! actions declared with `{target}`, one argument). There is no shell, so no
//! option, glob, or injection can be added. Actions come from the built-in
//! presets or the `[dev_commands.<profile>]` tables in `config.toml`.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::grant::{Class, Level, Mask};
use crate::tools_process::{ChildEnv, ChildOutcome, ChildRun, Keep, run_child};

/// Built-in profile names; config tables with these names are ignored.
pub(crate) const BUILTIN_PROFILES: &[&str] = &["rust", "go", "c"];

/// Longest accepted `target` value.
const MAX_TARGET_BYTES: usize = 256;

/// Resolution hint added when command output was capped.
const TRUNCATED_HINT: &str =
    "Output was capped; raise --max-tool-result-bytes or narrow the command output.";

/// One fixed command inside a profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DevAction {
    pub(crate) name: String,
    pub(crate) argv: Vec<String>,
    pub(crate) has_target: bool,
}

impl DevAction {
    fn new(name: String, argv: Vec<String>) -> Self {
        let has_target = argv.iter().any(|arg| arg == "{target}");
        Self {
            name,
            argv,
            has_target,
        }
    }

    /// argv with `{target}` replaced by `target` (always a whole element).
    fn resolved(&self, target: Option<&str>) -> Vec<String> {
        self.argv
            .iter()
            .map(|arg| match (arg.as_str(), target) {
                ("{target}", Some(value)) => value.to_string(),
                _ => arg.clone(),
            })
            .collect()
    }
}

/// A selected profile: its mask and its actions.
#[derive(Clone, Debug)]
pub(crate) struct DevProfile {
    pub(crate) name: String,
    pub(crate) mask: Mask,
    pub(crate) actions: Vec<DevAction>,
}

static PROFILES: OnceLock<Vec<DevProfile>> = OnceLock::new();

/// Register the profiles selected at startup. Later calls are ignored.
pub(crate) fn set_profiles(profiles: Vec<DevProfile>) {
    let _ = PROFILES.set(profiles);
}

fn profiles() -> &'static [DevProfile] {
    PROFILES.get().map(Vec::as_slice).unwrap_or(&[])
}

/// Built-in action table for `name`, or `None` when it is not a preset.
fn preset(name: &str) -> Option<Vec<DevAction>> {
    let table: &[(&str, &[&str])] = match name {
        "rust" => &[
            ("format", &["cargo", "fmt"]),
            ("lint", &["cargo", "clippy"]),
            ("typecheck", &["cargo", "check"]),
            ("build", &["cargo", "build"]),
            ("test", &["cargo", "test"]),
            ("test_target", &["cargo", "test", "{target}"]),
            ("doc", &["cargo", "doc", "--no-deps"]),
            ("deps_tree", &["cargo", "tree"]),
            ("clean", &["cargo", "clean"]),
            ("version", &["cargo", "--version"]),
        ],
        "go" => &[
            ("format", &["go", "fmt", "./..."]),
            ("lint", &["go", "vet", "./..."]),
            ("build", &["go", "build", "./..."]),
            ("test", &["go", "test", "./..."]),
            ("test_target", &["go", "test", "-run", "{target}", "./..."]),
            ("deps_tree", &["go", "list", "-m", "all"]),
            ("clean", &["go", "clean", "./..."]),
            ("version", &["go", "version"]),
        ],
        "c" => &[
            ("build", &["make"]),
            ("test", &["make", "test"]),
            ("clean", &["make", "clean"]),
            ("format", &["make", "format"]),
            ("lint", &["make", "lint"]),
            ("version", &["cc", "--version"]),
        ],
        _ => return None,
    };
    Some(
        table
            .iter()
            .map(|(name, argv)| DevAction::new((*name).to_string(), strs(argv)))
            .collect(),
    )
}

fn strs(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|arg| (*arg).to_string()).collect()
}

/// Resolve the selected profiles from the built-in presets and `config.toml`.
/// Profiles are validated earlier (`config::validate_dev_profile`); this only
/// assembles them and rejects action names shared by two profiles.
pub(crate) fn resolve(
    store: &crate::config::Store,
    grants: &[crate::startup::DevGrant],
) -> Result<()> {
    let mut profiles: Vec<DevProfile> = Vec::new();
    for grant in grants {
        let actions = match preset(&grant.profile) {
            Some(actions) => actions,
            None => crate::config::dev_profile_actions(store, &grant.profile)
                .ok_or_else(|| {
                    anyhow!(
                        "[DEV_CONFIG_ERROR] profile '{}' is not defined",
                        grant.profile
                    )
                })?
                .into_iter()
                .map(|(name, argv)| DevAction::new(name, argv))
                .collect(),
        };
        let profile = DevProfile {
            name: grant.profile.clone(),
            mask: grant.mask,
            actions,
        };
        // A repeated profile keeps the last grant (and its mask).
        match profiles
            .iter_mut()
            .find(|existing| existing.name == profile.name)
        {
            Some(existing) => *existing = profile,
            None => profiles.push(profile),
        }
    }

    for (index, profile) in profiles.iter().enumerate() {
        for other in &profiles[..index] {
            if let Some(action) = profile
                .actions
                .iter()
                .find(|action| other.actions.iter().any(|known| known.name == action.name))
            {
                bail!(
                    "[DEV_CONFIG_ERROR] action '{}' is defined in both '{}' and '{}'; grant one profile",
                    action.name,
                    other.name,
                    profile.name
                );
            }
        }
    }

    set_profiles(profiles);
    Ok(())
}

/// Whether the tool exists: at least one profile was granted with `x`.
pub(crate) fn enabled() -> bool {
    profiles()
        .iter()
        .any(|profile| profile.mask.allows(Class::Exec))
}

/// Approval for `action` under its profile's mask: the mask and its level.
pub(crate) fn decision(action: &str) -> Option<(Mask, Level)> {
    profiles()
        .iter()
        .find(|profile| profile.actions.iter().any(|known| known.name == action))
        .map(|profile| {
            (
                profile.mask,
                crate::grant::decide(profile.mask, &[Class::Exec]),
            )
        })
}

/// `(profile, mask, action count)` for startup and `/config` display.
pub(crate) fn summary() -> Vec<(String, Mask, usize)> {
    profiles()
        .iter()
        .map(|profile| (profile.name.clone(), profile.mask, profile.actions.len()))
        .collect()
}

/// Rendering of [`summary`] for one line: `rust:--x- (10 actions)`.
pub(crate) fn summary_text() -> String {
    let entries: Vec<String> = summary()
        .into_iter()
        .map(|(name, mask, count)| format!("{name}:{mask} ({count} actions)"))
        .collect();
    if entries.is_empty() {
        "(none)".to_string()
    } else {
        entries.join(", ")
    }
}

/// Tool definition, or `None` when no profile was granted.
pub(crate) fn tool_definition() -> Option<Value> {
    let selected = profiles();
    if selected.is_empty() {
        return None;
    }
    let mut labeled = Vec::new();
    let mut names = Vec::new();
    for profile in selected {
        for action in &profile.actions {
            names.push(action.name.as_str());
            labeled.push(if action.has_target {
                format!("{}(target)", action.name)
            } else {
                action.name.clone()
            });
        }
    }
    let description = format!(
        "Run a predefined development command for this workspace. Each action runs a fixed \
         argv configured by the user; there is no shell and no extra options. Available: {}. \
         Optionally set `post_process` to filter the output with text_inspect, search_text, \
         or json_query.",
        labeled.join(", ")
    );
    Some(json!({
        "type": "function",
        "function": {
            "name": "execute_dev_command",
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": names,
                        "description": "One of the configured actions."
                    },
                    "target": {
                        "type": "string",
                        "description": "Value for an action marked (target). Required only for those actions."
                    },
                    "post_process": {
                        "type": "object",
                        "description": "Filter one output stream with a read-only tool.",
                        "properties": {
                            "tool": {
                                "type": "string",
                                "enum": ["text_inspect", "search_text", "json_query"]
                            },
                            "stream": {
                                "type": "string",
                                "enum": ["stdout", "stderr"],
                                "default": "stdout"
                            },
                            "args": {
                                "type": "object",
                                "description": "Arguments for the tool; the command output is its input."
                            }
                        },
                        "required": ["tool"]
                    }
                },
                "required": ["action"]
            }
        }
    }))
}

/// Which tool filters the output, and which stream it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostTool {
    TextInspect,
    SearchText,
    JsonQuery,
}

impl PostTool {
    fn as_str(self) -> &'static str {
        match self {
            PostTool::TextInspect => "text_inspect",
            PostTool::SearchText => "search_text",
            PostTool::JsonQuery => "json_query",
        }
    }

    /// Arguments that would override the injected input.
    fn forbidden(self) -> &'static [&'static str] {
        match self {
            PostTool::TextInspect => &["path", "input", "input_from", "pipe_id", "null_input"],
            PostTool::JsonQuery => &["path", "input", "input_from", "pipe_id", "null_input"],
            PostTool::SearchText => &[
                "path",
                "input",
                "input_from",
                "pipe_id",
                "null_input",
                "include",
                "exclude",
                "include_hidden",
                "files_with_matches",
            ],
        }
    }

    fn required(self) -> &'static str {
        match self {
            PostTool::TextInspect => "mode",
            PostTool::SearchText => "pattern",
            PostTool::JsonQuery => "query",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

struct PostProcess {
    tool: PostTool,
    stream: Stream,
    args: serde_json::Map<String, Value>,
}

impl PostProcess {
    fn parse(value: &Value) -> Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| anyhow!("[INVALID_ARGUMENTS] 'post_process' must be an object."))?;
        let tool = match object.get("tool").and_then(Value::as_str) {
            Some("text_inspect") => PostTool::TextInspect,
            Some("search_text") => PostTool::SearchText,
            Some("json_query") => PostTool::JsonQuery,
            Some(other) => {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] Unknown post_process tool '{}'.",
                    other
                ));
            }
            None => {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] 'post_process.tool' is required."
                ));
            }
        };
        let stream = match object.get("stream").and_then(Value::as_str) {
            None | Some("stdout") => Stream::Stdout,
            Some("stderr") => Stream::Stderr,
            Some(other) => {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] 'post_process.stream' must be stdout or stderr, got '{}'.",
                    other
                ));
            }
        };
        let args = match object.get("args") {
            None | Some(Value::Null) => serde_json::Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return Err(anyhow!(
                    "[INVALID_ARGUMENTS] 'post_process.args' must be an object."
                ));
            }
        };
        if let Some(key) = tool
            .forbidden()
            .iter()
            .find(|key| args.get(**key).is_some_and(|value| !value.is_null()))
        {
            return Err(anyhow!(
                "[INVALID_ARGUMENTS] 'post_process.args.{key}' is not allowed; the command output is the input."
            ));
        }
        if args.get(tool.required()).is_none_or(Value::is_null) {
            return Err(anyhow!(
                "[INVALID_ARGUMENTS] 'post_process.args.{}' is required for {}.",
                tool.required(),
                tool.as_str()
            ));
        }
        Ok(Self { tool, stream, args })
    }
}

/// Validate one `target` value: a single argv element with no option or path
/// escape. This is a lexical check; it does not resolve symlinks.
fn validate_target(target: &str) -> Result<()> {
    let invalid = || {
        anyhow!(
            "[INVALID_ARGUMENTS] 'target' must be 1-{MAX_TARGET_BYTES} bytes of \
             [A-Za-z0-9_:.@/-], must not start with '-' or '/', and must not contain a '..' segment."
        )
    };
    if target.is_empty() || target.len() > MAX_TARGET_BYTES {
        return Err(invalid());
    }
    if target.starts_with('-') || target.starts_with('/') {
        return Err(invalid());
    }
    let allowed = |byte: u8| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':' | b'.' | b'@' | b'/' | b'-')
    };
    if !target.bytes().all(allowed) {
        return Err(invalid());
    }
    if target.split('/').any(|segment| segment == "..") {
        return Err(invalid());
    }
    Ok(())
}

/// Execute using the profiles registered at startup.
pub(crate) async fn execute(args: &Value) -> Result<Value> {
    let actions: Vec<DevAction> = profiles()
        .iter()
        .flat_map(|profile| profile.actions.iter().cloned())
        .collect();
    execute_with(&actions, args).await
}

/// Execute one call against an explicit action list (tests and [`execute`]).
pub(crate) async fn execute_with(actions: &[DevAction], args: &Value) -> Result<Value> {
    let action_name = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("[INVALID_ARGUMENTS] 'action' is required."))?;
    let action = actions
        .iter()
        .find(|action| action.name == action_name)
        .ok_or_else(|| anyhow!("[INVALID_ARGUMENTS] Unknown action '{}'.", action_name))?;

    let target = match args.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(anyhow!("[INVALID_ARGUMENTS] 'target' must be a string.")),
    };
    match (action.has_target, target) {
        (true, None) => {
            return Err(anyhow!(
                "[INVALID_ARGUMENTS] Action '{}' requires 'target'.",
                action.name
            ));
        }
        (false, Some(_)) => {
            return Err(anyhow!(
                "[INVALID_ARGUMENTS] Action '{}' takes no 'target'.",
                action.name
            ));
        }
        _ => {}
    }
    if let Some(value) = target {
        validate_target(value)?;
    }

    let post = match args.get("post_process") {
        Some(value) if !value.is_null() => Some(PostProcess::parse(value)?),
        _ => None,
    };

    let argv = action.resolved(target);
    let Some(program) = argv.first() else {
        return Err(anyhow!(
            "[INVALID_ARGUMENTS] Action '{}' has an empty argv.",
            action.name
        ));
    };
    let limits = crate::tools_process::tool_limits();
    let cwd = crate::tools::workspace_root_or_cwd();
    let child_args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    let output = match run_child(ChildRun {
        program: std::ffi::OsStr::new(program),
        args: &child_args,
        tool: "DEV",
        env: ChildEnv::Toolchain,
        stdin: None,
        timeout: (limits.tool_timeout_secs > 0)
            .then(|| Duration::from_secs(limits.tool_timeout_secs)),
        cap: limits.max_output_bytes,
        keep: Keep::Tail,
        cpu_secs: None,
        memory_bytes: None,
        cwd: Some(&cwd),
    })
    .await?
    {
        ChildOutcome::Exited(output) => output,
        ChildOutcome::TimedOut => bail!(
            "[DEV_TIMED_OUT] Command timed out after {} seconds; raise --tool-timeout-secs \
             or set it to 0 for no limit.",
            limits.tool_timeout_secs
        ),
    };

    let truncated = output.stdout_truncated || output.stderr_truncated;
    let mut map = serde_json::Map::new();
    map.insert("action".to_string(), json!(action.name));
    map.insert("argv".to_string(), json!(argv));
    map.insert("exit_code".to_string(), json!(output.exit_code));
    map.insert("signal".to_string(), json!(output.signal));

    let Some(post) = post else {
        map.insert("stdout".to_string(), json!(output.stdout));
        map.insert("stderr".to_string(), json!(output.stderr));
        map.insert("truncated".to_string(), json!(truncated));
        if output.stdout_omitted > 0 {
            map.insert(
                "stdout_bytes_omitted".to_string(),
                json!(output.stdout_omitted),
            );
        }
        if output.stderr_omitted > 0 {
            map.insert(
                "stderr_bytes_omitted".to_string(),
                json!(output.stderr_omitted),
            );
        }
        if truncated {
            map.insert("hint".to_string(), json!(TRUNCATED_HINT));
        }
        return Ok(Value::Object(map));
    };

    // Filter one stream and return the other raw.
    let (bytes, result) = match post.stream {
        Stream::Stdout => (
            output.stdout.len() as u64,
            run_post(&post, &output.stdout).await,
        ),
        Stream::Stderr => (
            output.stderr.len() as u64,
            run_post(&post, &output.stderr).await,
        ),
    };
    match post.stream {
        Stream::Stdout => {
            map.insert("stderr".to_string(), json!(output.stderr));
            map.insert("stdout_bytes".to_string(), json!(bytes));
            if output.stderr_omitted > 0 {
                map.insert(
                    "stderr_bytes_omitted".to_string(),
                    json!(output.stderr_omitted),
                );
            }
        }
        Stream::Stderr => {
            map.insert("stdout".to_string(), json!(output.stdout));
            map.insert("stderr_bytes".to_string(), json!(bytes));
            if output.stdout_omitted > 0 {
                map.insert(
                    "stdout_bytes_omitted".to_string(),
                    json!(output.stdout_omitted),
                );
            }
        }
    }
    map.insert("truncated".to_string(), json!(truncated));
    let mut processed = serde_json::Map::new();
    processed.insert("tool".to_string(), json!(post.tool.as_str()));
    processed.insert("stream".to_string(), json!(stream_name(post.stream)));
    match result {
        Ok(value) => {
            processed.insert("result".to_string(), value);
        }
        Err(error) => {
            processed.insert("error".to_string(), json!(format!("{error:#}")));
        }
    }
    map.insert("post_process".to_string(), Value::Object(processed));
    if truncated {
        map.insert("hint".to_string(), json!(TRUNCATED_HINT));
    }
    Ok(Value::Object(map))
}

fn stream_name(stream: Stream) -> &'static str {
    match stream {
        Stream::Stdout => "stdout",
        Stream::Stderr => "stderr",
    }
}

/// Run the selected read-only tool with the command output as its `input`.
async fn run_post(post: &PostProcess, input: &str) -> Result<Value> {
    let mut args = post.args.clone();
    args.insert("input".to_string(), Value::String(input.to_string()));
    let args = Value::Object(args);
    match post.tool {
        PostTool::TextInspect => crate::tools_inspect::execute_text_inspect(&args).await,
        PostTool::SearchText => crate::tools_search::execute_search_text(&args).await,
        PostTool::JsonQuery => crate::tools_json::execute_json_query(&args).await,
    }
}

#[cfg(test)]
#[path = "tests/tools_dev_test.rs"]
mod tests;
