//! Tools: `execute_bash`.
//!
//! Runs an allowed command in non-interactive bash and returns capped stdout
//! and stderr. Interactive commands, shell syntax, environment assignments,
//! absolute paths, and directory traversal are rejected.

use anyhow::{Result, anyhow};
use serde_json::json;

use crate::tools::ALLOW_COMMAND_LIST;

/// Cap one `execute_bash` stream for display, keeping the tail. `cap` = 0
/// means unlimited; the marker is still added when the capture layer already
/// truncated the stream. Returns `(text, bytes dropped from raw, marker_added)`.
pub(crate) fn cap_bash_stream(
    raw: String,
    cap: usize,
    marker: &str,
    force_marker: bool,
) -> (String, usize, bool) {
    let over = cap > 0 && raw.len() > cap;
    if !over && !force_marker {
        return (raw, 0, false);
    }
    if cap == 0 {
        return (format!("{marker}\n{raw}"), 0, true);
    }
    let marker_len = marker.len() + 1; // marker + newline
    let keep = cap.saturating_sub(marker_len).min(raw.len());
    let mut start = raw.len() - keep;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    let omitted = start;
    (format!("{marker}\n{}", &raw[start..]), omitted, true)
}

pub(crate) async fn execute_bash(args: &serde_json::Value) -> Result<serde_json::Value> {
    let command = args["command"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] command is required"))?;
    let cmd_trim = command.trim();

    if crate::literal_check::is_interactive_command(cmd_trim) {
        return Err(anyhow!(
            "[BASH_INTERACTIVE] Interactive commands are not allowed."
        ));
    }

    let allowed = !crate::literal_check::has_shell_metachar(cmd_trim)
        && !crate::literal_check::has_env_assignment(cmd_trim)
        && crate::literal_check::is_allowed_command(cmd_trim, ALLOW_COMMAND_LIST);

    if !allowed {
        return Err(anyhow!("[BASH_NOT_WHITELISTED] Command not in whitelist."));
    }

    // Robust check for absolute paths and directory traversal
    if crate::literal_check::has_absolute_path_token(cmd_trim)
        || crate::literal_check::has_traversal_token(cmd_trim)
    {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Absolute paths or directory traversal detected in bash command."
        ));
    }

    // `-f` disables globbing so a filename cannot become an option.
    let output =
        crate::tools_process::run_captured("bash", &["-f", "-c", cmd_trim], "BASH").await?;
    let crate::tools_process::CapturedOutput {
        stdout: stdout_raw,
        stderr: stderr_raw,
        exit_code,
        signal,
        stdout_truncated,
        stderr_truncated,
        stdout_omitted,
        stderr_omitted,
    } = output;

    // The capture layer keeps the tail; apply the smaller bash display cap so
    // a short visible tail is not mistaken for a clean EOF.
    let limits = crate::tools_process::tool_limits();
    let (stdout, stdout_display_omitted, stdout_marked) = cap_bash_stream(
        stdout_raw,
        limits.bash_visible_bytes,
        "[... Output truncated ...]",
        stdout_truncated,
    );
    let (stderr, stderr_display_omitted, stderr_marked) = cap_bash_stream(
        stderr_raw,
        limits.bash_visible_bytes,
        "[... stderr truncated ...]",
        stderr_truncated,
    );

    let capture_truncated = stdout_truncated || stderr_truncated;
    let display_truncated = stdout_display_omitted > 0 || stderr_display_omitted > 0;
    let truncated = stdout_marked || stderr_marked;
    let mut result = json!({
        "stdout": stdout,
        "stderr": stderr,
        "exit_code": exit_code,
        "signal": signal,
        "truncated": truncated,
    });
    if stdout_truncated || stdout_display_omitted > 0 {
        result["stdout_bytes_omitted"] = json!(stdout_omitted + stdout_display_omitted as u64);
    }
    if stderr_truncated || stderr_display_omitted > 0 {
        result["stderr_bytes_omitted"] = json!(stderr_omitted + stderr_display_omitted as u64);
    }
    if truncated {
        let mut parts: Vec<String> = Vec::new();
        if capture_truncated {
            parts.push(format!(
                "capture limit {} bytes (--max-tool-result-bytes)",
                limits.max_output_bytes
            ));
        }
        if display_truncated {
            parts.push(format!(
                "display limit {} bytes (--max-bash-output-bytes)",
                limits.bash_visible_bytes
            ));
        }
        result["hint"] = json!(format!(
            "Output was truncated by the {}. Narrow the command or raise the relevant --max option.",
            parts.join(" and ")
        ));
    }
    Ok(result)
}
