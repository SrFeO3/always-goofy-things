//! Secret acquisition and masking.
//!
//! Registered secrets (LLM API key and DB auth key, 32+ bytes) are masked by
//! exact value. `mask_registered` is the base rule for LLM/outbound data;
//! `mask_registered_with_url` adds URL credentials for display/logs/persistence.
//! Masking is best-effort, not a security boundary.

use std::borrow::Cow;
use std::io::IsTerminal;
use std::io::Read;
use std::sync::LazyLock;
use std::sync::RwLock;

use anyhow::{Result, bail};
use clap::parser::ValueSource;
use rustyline::Editor;
use rustyline::completion::Completer;
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;

/// Minimum total byte length for a registered secret; shorter values are not masked.
const MIN_SECRET_BYTES: usize = 32;

/// Registered secret values (values only; the env name is not stored).
static SECRETS: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// `scheme://userinfo@` - userinfo is masked by `mask_registered_with_url`
/// regardless of length.
static URL_USERINFO: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(\b[a-z][a-z0-9+.\-]*://)[^/\s@]+@").expect("valid regex")
});

/// Suspicious query parameters are masked by `mask_registered_with_url`
/// regardless of length.
static URL_QUERY: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)([?&](?:api[_-]?key|apikey|token|access[_-]?token|auth|password|passwd|secret|sig|signature|key)=)[^&\s"'<>]+"#,
    )
    .expect("valid regex")
});

/// Whether the value meets the minimum registration length; entropy is not measured.
pub(crate) fn is_maskable(value: &str) -> bool {
    value.len() >= MIN_SECRET_BYTES
}

/// Register a secret for masking; returns false if it is too short.
pub(crate) fn register(value: &str) -> bool {
    if !is_maskable(value) {
        return false;
    }
    let mut secrets = SECRETS.write().expect("secret registry poisoned");
    if !secrets.iter().any(|s| s == value) {
        secrets.push(value.to_string());
    }
    true
}

/// Whether `text` contains any registered secret value.
pub(crate) fn contains_registered_secret(text: &str) -> bool {
    let secrets = SECRETS.read().expect("secret registry poisoned");
    secrets.iter().any(|secret| text.contains(secret.as_str()))
}

/// Whether any string value in a JSON value contains a registered secret.
pub(crate) fn contains_registered_secret_json(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => contains_registered_secret(s),
        serde_json::Value::Array(items) => items.iter().any(contains_registered_secret_json),
        serde_json::Value::Object(map) => map.values().any(contains_registered_secret_json),
        _ => false,
    }
}

fn register_with_warning(value: &str, label: &str) {
    if !register(value) {
        eprintln!(
            "[Warning] {label} is too short to register for masking (minimum {MIN_SECRET_BYTES} bytes); it will not be masked."
        );
    }
}

/// Redact registered secret values only from `text`; URL parameters are untouched.
pub(crate) fn mask_registered(text: &str) -> String {
    let mut out = text.to_string();
    let secrets = SECRETS.read().expect("secret registry poisoned");
    let mut ordered: Vec<&String> = secrets.iter().collect();
    // Replace longer secrets first; a shorter substring must not partially mask a longer one.
    ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in ordered {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

fn mask_json_with(value: &mut serde_json::Value, mask_fn: fn(&str) -> String) {
    match value {
        serde_json::Value::String(s) => {
            let masked = mask_fn(s);
            if masked != *s {
                *s = masked;
            }
        }
        serde_json::Value::Array(items) => {
            items
                .iter_mut()
                .for_each(|item| mask_json_with(item, mask_fn));
        }
        serde_json::Value::Object(map) => {
            let entries = std::mem::take(map);
            for (key, mut item) in entries {
                mask_json_with(&mut item, mask_fn);
                map.insert(mask_fn(&key), item);
            }
        }
        _ => {}
    }
}

/// Redact registered secrets in every string value and object key, in place.
pub(crate) fn mask_registered_json(value: &mut serde_json::Value) {
    mask_json_with(value, mask_registered);
}

/// Redact registered secrets plus URL credentials and suspicious query
/// parameters for user-facing display, logs, and persisted sessions. This is
/// `mask_registered` plus the URL redaction layer.
pub(crate) fn mask_registered_with_url(text: &str) -> String {
    let out = mask_registered(text);
    let out = URL_USERINFO.replace_all(&out, "${1}***@").into_owned();
    URL_QUERY.replace_all(&out, "${1}***").into_owned()
}

/// Mask registered secrets and URL credentials in every string value and
/// object key, in place.
pub(crate) fn mask_registered_with_url_json(value: &mut serde_json::Value) {
    mask_json_with(value, mask_registered_with_url);
}

/// Resolve a secret-valued CLI option: an env value is used as-is, `-` reads
/// stdin, no value prompts, and a literal argument is rejected.
pub(crate) fn resolve(
    value: Option<String>,
    source: Option<ValueSource>,
    label: &str,
) -> Result<Option<String>> {
    let value = match (value, source) {
        (None, _) => return Ok(None),
        (Some(v), Some(ValueSource::EnvVariable)) => {
            if v.is_empty() {
                return Ok(None);
            }
            register_with_warning(&v, label);
            return Ok(Some(v));
        }
        (Some(v), _) => v,
    };

    let secret = match value.as_str() {
        "-" => read_stdin_line(label)?,
        "" => prompt(label)?,
        _ => bail!(
            "[SECRET_ERROR] Do not pass {label} as a literal argument: it is visible in the process \
             list and shell history. Use the environment variable, or pass - to read stdin, or \
             omit the value to be prompted."
        ),
    };
    register_with_warning(&secret, label);
    Ok(Some(secret))
}

fn prompt(label: &str) -> Result<String> {
    if !tty_available() {
        bail!(
            "[SECRET_ERROR] No TTY available to prompt for {label}. Set the environment variable \
             instead (non-interactive runs must not take secrets on the command line)."
        );
    }

    // Secrets are ASCII, so one `*` per character keeps the same display
    // width (rustyline lays out the cursor from the real line).
    struct MaskingHelper;
    impl Completer for MaskingHelper {
        type Candidate = rustyline::completion::Pair;
    }
    impl Hinter for MaskingHelper {
        type Hint = String;
    }
    impl Validator for MaskingHelper {}
    impl rustyline::Helper for MaskingHelper {}
    impl Highlighter for MaskingHelper {
        fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
            Cow::Owned("*".repeat(line.chars().count()))
        }
        fn highlight_char(&self, _line: &str, _pos: usize, _kind: CmdKind) -> bool {
            true
        }
    }

    let mut editor = Editor::<MaskingHelper, DefaultHistory>::with_config(Default::default())
        .map_err(|e| anyhow::anyhow!("[SECRET_ERROR] Failed to start the prompt: {e}"))?;
    editor.set_helper(Some(MaskingHelper));
    let value = match editor.readline(&format!("{label} (input hidden): ")) {
        Ok(value) => value,
        Err(rustyline::error::ReadlineError::Interrupted) => {
            bail!("[SECRET_ERROR] Cancelled.")
        }
        Err(rustyline::error::ReadlineError::Eof) => {
            bail!("[SECRET_ERROR] No {label} provided.")
        }
        Err(e) => bail!("[SECRET_ERROR] Failed to read {label}: {e}"),
    };

    if value.is_empty() {
        bail!("[SECRET_ERROR] Empty {label}.");
    }
    Ok(value)
}

/// Whether an interactive terminal is available for the prompt.
///
/// On Unix the line editor opens `/dev/tty`, so a piped stdin is fine when a
/// controlling terminal exists; Windows uses the console attached to stdin.
fn tty_available() -> bool {
    if std::io::stdin().is_terminal() {
        return true;
    }
    #[cfg(unix)]
    {
        if std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .is_ok()
        {
            return true;
        }
    }
    false
}

fn read_stdin_line(label: &str) -> Result<String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| anyhow::anyhow!("[SECRET_ERROR] Failed to read {label} from stdin: {e}"))?;
    let line = buf.lines().next().unwrap_or("").trim().to_string();
    if line.is_empty() {
        bail!("[SECRET_ERROR] Empty {label} on stdin.");
    }
    Ok(line)
}

/// Whether `url` carries credentials in the userinfo component.
pub(crate) fn url_has_userinfo(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(parsed) => !parsed.username().is_empty() || parsed.password().is_some(),
        Err(_) => false,
    }
}

#[cfg(test)]
#[path = "tests/secret_test.rs"]
mod tests;
