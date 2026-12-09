//! Unsafe reflex bypass for tool execution.
//!
//! Automatically determines if a tool call can bypass manual confirmation
//! based on predefined execution policies.

use crate::reflex_literal::is_exact_matched_command;
use crate::reflex_literal::is_safe_grep_query;
use crate::reflex_literal::is_safe_subpath;
use crate::reflex_literal::is_safe_url;
use crate::reflex_literal::is_shallow_matched_command;

/// Automatically determines if a tool call can bypass manual confirmation.
///
/// Returns `true` if the tool is allowed and its path-based arguments pass
/// the subpath constraint checks. Returns `false` otherwise.
pub fn auto_confirm(name: &str, args: &serde_json::Value) -> (bool, Option<String>) {
    match name {
        "read_file" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };
            let path = match obj.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return (false, None),
            };

            if is_safe_subpath(&path) {
                (true, Some(format!("A reasonably peaceful path: {}", path)))
            } else {
                (false, None)
            }
        }
        "write_file" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };
            let path = match obj.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return (false, None),
            };

            if is_safe_subpath(&path) {
                (true, Some(format!("A reasonably peaceful path: {}", path)))
            } else {
                (false, None)
            }
        }
        "str_replace_editor" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };
            let path = match obj.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return (false, None),
            };

            if is_safe_subpath(&path) {
                (true, Some(format!("A reasonably peaceful path: {}", path)))
            } else {
                (false, None)
            }
        }
        "grep_search" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };

            let query = match obj.get("query").and_then(|v| v.as_str()) {
                Some(q) => q.to_string(),
                None => return (false, None),
            };

            // Literal queries are validated as text; only raw control
            // characters can make them unsafe.
            let fixed = obj
                .get("fixed_strings")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let query_ok = if fixed {
                crate::tools_search::validate_query(&query, true).is_ok()
            } else {
                is_safe_grep_query(&query)
            };

            if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                if query_ok && is_safe_subpath(path) {
                    (
                        true,
                        Some(format!(
                            "A reasonably quiet query along a peaceful path (path: '{}', query: '{}')",
                            query, path
                        )),
                    )
                } else {
                    (false, None)
                }
            } else {
                if query_ok {
                    (true, Some(format!("A reasonably quiet query: {}", query)))
                } else {
                    (false, None)
                }
            }
        }
        "list_directory" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };
            let path = match obj.get("path").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return (false, None),
            };

            // list-only: strip a single trailing slash before the shared subpath check.
            let dir = path.strip_suffix('/').unwrap_or(path.as_str());
            if is_safe_subpath(dir) {
                (true, Some(format!("A reasonably peaceful path: {}", path)))
            } else {
                (false, None)
            }
        }
        "execute_bash" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };
            let command = match obj.get("command").and_then(|v| v.as_str()) {
                Some(c) => c,
                None => return (false, None),
            };

            if is_exact_matched_command(command) {
                (
                    true,
                    Some(format!("A reasonably polite command: {}", command)),
                )
            } else if is_shallow_matched_command(command) {
                (
                    true,
                    Some(format!("A reasonably familiar pattern: {}", command)),
                )
            } else {
                (false, None)
            }
        }
        "fetch_web" => {
            let obj = match args.as_object() {
                Some(o) => o,
                None => return (false, None),
            };
            let url = match obj.get("url").and_then(|v| v.as_str()) {
                Some(p) => p.to_string(),
                None => return (false, None),
            };

            if is_safe_url(&url) {
                (true, Some(format!("A reasonably pleasant url: {}", url)))
            } else {
                (false, None)
            }
        }
        "data_search" | "data_schema" => {
            // Data tools are inherently read-only; queries are sanitized
            // (whitelist/blacklist) before reaching the database.
            (true, Some("Read-only database query".to_string()))
        }
        "calc" => {
            // calc has no file or network access and a bounded batch size.
            // Reached only when the caller's reflex gate is on (--unsafe-reflex).
            (
                true,
                Some("Side-effect-free deterministic expression evaluation".to_string()),
            )
        }
        _ => (false, None),
    }
}
